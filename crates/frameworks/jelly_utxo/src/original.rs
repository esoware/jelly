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
    /// Leaves out any input whose script Jelly can't spend.
    inputs: Vec<Utxo>,
    fee: Amount,
    weight: Weight,
    rate: FeeRate,
}

impl Original {
    /// Inputs get no height, since BIP-125 rule 2 only constrains inputs a replacement
    /// adds, and `Origin::Ordinary`, since the mempool already accepted `tx` spending them.
    pub(crate) fn new(tx: Transaction, funding: &[Transaction]) -> Result<Self, UtxoError> {
        let known = PrevoutMap::index(funding);
        let mut inputs = Vec::with_capacity(tx.input.len());
        let mut spent = Amount::ZERO;
        for (index, txin) in tx.input.iter().enumerate() {
            let txout =
                known.get(txin.previous_output).ok_or(UtxoError::MissingPrevout { index })?;
            let value = value_of(txout);
            spent = sum([spent, value]);
            if let Ok(script) = SpendableScript::new(txout.script_pubkey.clone()) {
                let outpoint = txin.previous_output;
                inputs.push(Utxo::new(outpoint, value, script, None, Origin::Ordinary));
            }
        }

        let txid = tx.compute_txid();
        let paid = sum(tx.output.iter().map(value_of));
        let fee = spent.checked_sub(paid).ok_or(UtxoError::OriginalOverspends { txid })?;
        let weight = tx.weight();
        Ok(Self { txid, tx, inputs, fee, weight, rate: fee::rate_for(fee, weight) })
    }

    pub(crate) const fn txid(&self) -> Txid {
        self.txid
    }

    pub(crate) const fn tx(&self) -> &Transaction {
        &self.tx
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
    use crate::fee::rate_for;
    use crate::fixtures::{ONE_PER_VB, bitcoin_scene, sent_original};
    use crate::test_util::units;

    const FUNDED_SAT: u64 = 500_000;
    const PAID_SAT: u64 = 100_000;

    #[test]
    fn an_original_carries_the_fee_and_rate_it_actually_paid() {
        let scene = bitcoin_scene();
        let (original, _) = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        assert_eq!(original.inputs().len(), 1);
        assert_eq!(original.inputs()[0].value(), units(FUNDED_SAT));
        assert!(original.is_replaceable());
        assert_eq!(original.rate(), rate_for(original.fee(), original.weight()));
        assert!(original.fee() > Amount::ZERO);
        assert_eq!(original.txid(), original.tx().compute_txid());
    }

    #[test]
    fn an_original_whose_funding_is_missing_is_refused() {
        let scene = bitcoin_scene();
        let (original, _) = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        assert!(matches!(
            Original::new(original.tx().clone(), &[]),
            Err(UtxoError::MissingPrevout { index: 0 })
        ));
    }
}
