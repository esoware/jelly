use std::collections::BTreeSet;

use bitcoin::{OutPoint, Transaction, Txid, Weight};
use jelly_core::{Amount, FeeRate};

use crate::error::UtxoError;
use crate::fee;
use crate::prevout::PrevoutMap;
use crate::script::SpendableScript;
use crate::utxo::{Origin, Utxo, sum, value_of};

#[derive(Debug, Clone)]
pub(crate) struct Original {
    txid: Txid,
    tx: Transaction,
    prevouts: PrevoutMap,
    /// Leaves out any input whose script Jelly can't spend.
    inputs: Vec<Utxo>,
    fee: Amount,
    weight: Weight,
    rate: FeeRate,
}

impl Original {
    /// Doesn't check that anyone signed `tx`, which a server can make up.
    ///
    /// Inputs get no height and `Origin::Ordinary`, since a replacement keeps them all and
    /// BIP-125 rule 2 only constrains the ones it adds.
    pub(crate) fn new(tx: Transaction, prevouts: PrevoutMap) -> Result<Self, UtxoError> {
        let txid = tx.compute_txid();
        // No node takes one that names a coin twice, and its value would count twice here.
        let spent: BTreeSet<OutPoint> = tx.input.iter().map(|txin| txin.previous_output).collect();
        if spent.len() < tx.input.len() {
            return Err(UtxoError::OriginalOverspends { txid });
        }
        let mut inputs = Vec::with_capacity(tx.input.len());
        for (index, txin) in tx.input.iter().enumerate() {
            let txout =
                prevouts.get(txin.previous_output).ok_or(UtxoError::MissingPrevout { index })?;
            if let Ok(script) = SpendableScript::new(txout.script_pubkey.clone()) {
                let outpoint = txin.previous_output;
                inputs.push(Utxo::new(outpoint, value_of(txout), script, None, Origin::Ordinary));
            }
        }

        let fee = prevouts.fee_of(&tx).ok_or(UtxoError::OriginalOverspends { txid })?;
        let weight = tx.weight();
        let rate = fee::rate_for(fee, weight);
        Ok(Self { txid, tx, prevouts, inputs, fee, weight, rate })
    }

    pub(crate) const fn txid(&self) -> Txid {
        self.txid
    }

    pub(crate) const fn tx(&self) -> &Transaction {
        &self.tx
    }

    pub(crate) const fn prevouts(&self) -> &PrevoutMap {
        &self.prevouts
    }

    pub(crate) fn inputs(&self) -> &[Utxo] {
        &self.inputs
    }

    pub(crate) const fn fee(&self) -> Amount {
        self.fee
    }

    pub(crate) const fn weight(&self) -> Weight {
        self.weight
    }

    pub(crate) const fn rate(&self) -> FeeRate {
        self.rate
    }

    pub(crate) fn is_replaceable(&self) -> bool {
        self.tx.input.iter().any(|txin| txin.sequence.is_rbf())
    }

    pub(crate) fn spends(&self) -> Vec<OutPoint> {
        self.tx.input.iter().map(|txin| txin.previous_output).collect()
    }

    pub(crate) fn evicted_fee(&self, descendant_fee: Amount) -> Amount {
        sum([self.fee, descendant_fee])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{ONE_PER_VB, bitcoin_scene, sent_original};
    use crate::test_util::{tx_paying, tx_spending_each, units};

    const FUNDED_SAT: u64 = 500_000;
    const PAID_SAT: u64 = 100_000;

    #[test]
    fn an_original_carries_the_fee_and_rate_it_actually_paid() {
        let scene = bitcoin_scene();
        let original = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        assert_eq!(original.inputs().len(), 1);
        assert_eq!(original.inputs()[0].value(), units(FUNDED_SAT));
        assert!(original.is_replaceable());
        assert_eq!(original.fee(), units(141));
        assert_eq!(original.rate(), ONE_PER_VB);
    }

    #[test]
    fn an_original_whose_funding_is_missing_is_refused() {
        let scene = bitcoin_scene();
        let original = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        assert!(matches!(
            Original::new(original.tx().clone(), PrevoutMap::default()),
            Err(UtxoError::MissingPrevout { index: 0 })
        ));
    }

    #[test]
    fn bug_an_original_that_names_a_coin_twice_never_counts_it_twice() {
        let scene = bitcoin_scene();
        let funding = tx_paying(&[(scene.ours.script_pubkey(), FUNDED_SAT)]);
        let coin = OutPoint { txid: funding.compute_txid(), vout: 0 };
        let outputs = [(scene.theirs.script_pubkey(), PAID_SAT)];
        let spent = PrevoutMap::index([&funding]);
        let original = Original::new(tx_spending_each(&[coin, coin], &outputs), spent);
        assert!(
            matches!(original, Err(UtxoError::OriginalOverspends { .. })),
            "no node takes it, and it claims to pay {:?}",
            original.map(|original| original.fee())
        );
    }
}
