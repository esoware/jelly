use bitcoin::{OutPoint, Transaction, TxOut, Txid, Weight};
use jelly_core::{Amount, UnsignedTx};

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::script::SpendableScript;
use crate::utxo::{Utxo, sum, tx_out, value_of};
use crate::{fee, weight};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaymentReduction {
    pub(crate) from: Amount,
    pub(crate) to: Amount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Replaced {
    pub(crate) txid: Txid,
    pub(crate) reduced_payment: Option<PaymentReduction>,
    /// Nobody gets paid in its place.
    pub(crate) is_canceled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Intent {
    /// Change goes to the first.
    pub(crate) sources: Vec<String>,
    /// Lets the preview tell the payment from the change when both pay the same
    /// address.
    pub(crate) to: String,
    pub(crate) donated: Amount,
    pub(crate) replaces: Option<Replaced>,
    pub(crate) pays_for: Option<Txid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpentOutput {
    pub(crate) outpoint: OutPoint,
    pub(crate) value: Amount,
    pub(crate) script: SpendableScript,
}

impl SpentOutput {
    pub(crate) fn tx_out(&self) -> TxOut {
        tx_out(self.value, self.script.script_pubkey().to_owned())
            .expect("a spent output holds one output's value")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UtxoPayload {
    tx: Transaction,
    intent: Intent,
    inputs: Vec<SpentOutput>,
    fee: Amount,
    weight: Weight,
}

impl UtxoPayload {
    /// The only way from a plan to a payload, so no plan can skip the limits on weight and fee.
    ///
    /// `coins` must be the coins the transaction spends, in input order.
    pub(crate) fn assemble(
        params: &UtxoParams,
        tx: Transaction,
        coins: &[Utxo],
        intent: Intent,
    ) -> Result<Self, UtxoError> {
        let inputs = coins
            .iter()
            .map(|coin| SpentOutput {
                outpoint: coin.outpoint(),
                value: coin.value(),
                script: coin.script().clone(),
            })
            .collect();
        let payload = Self::over(tx, inputs, intent)?;
        weight::check_standard_weight(payload.weight, coins.len())?;
        fee::check_fee_ceiling(params, payload.fee)?;
        Ok(payload)
    }

    fn over(tx: Transaction, inputs: Vec<SpentOutput>, intent: Intent) -> Result<Self, UtxoError> {
        let outpoints = tx.input.iter().map(|txin| txin.previous_output);
        if !outpoints.eq(inputs.iter().map(|input| input.outpoint)) {
            return Err(UtxoError::payload("it spends other coins than it was planned with"));
        }
        let spent = sum(inputs.iter().map(|input| input.value));
        let paid = sum(tx.output.iter().map(value_of));
        let fee = spent
            .checked_sub(paid)
            .ok_or_else(|| UtxoError::payload("it spends more than its inputs hold"))?;
        let weight = weight::predict_weight(
            inputs.iter().map(|input| input.script.kind()),
            tx.output.iter().map(|txout| txout.script_pubkey.as_script()),
        );
        Ok(Self { tx, intent, inputs, fee, weight })
    }

    /// The one that a build made.
    pub(crate) fn of(tx: &UnsignedTx) -> Result<&Self, UtxoError> {
        tx.payload.read().ok_or_else(|| UtxoError::payload("another adapter built it"))
    }

    #[cfg(test)]
    pub(crate) fn altered(&self, change: impl FnOnce(&mut Transaction)) -> Result<Self, UtxoError> {
        let mut tx = self.tx.clone();
        change(&mut tx);
        Self::over(tx, self.inputs.clone(), self.intent.clone())
    }

    pub(crate) const fn intent(&self) -> &Intent {
        &self.intent
    }

    pub(crate) const fn unsigned_tx(&self) -> &Transaction {
        &self.tx
    }

    pub(crate) fn unsigned_txid(&self) -> Txid {
        self.tx.compute_txid()
    }

    pub(crate) fn inputs(&self) -> &[SpentOutput] {
        &self.inputs
    }

    pub(crate) fn prevouts(&self) -> Vec<TxOut> {
        self.inputs.iter().map(SpentOutput::tx_out).collect()
    }

    pub(crate) fn outpoints(&self) -> Vec<OutPoint> {
        self.inputs.iter().map(|input| input.outpoint).collect()
    }

    pub(crate) const fn fee(&self) -> Amount {
        self.fee
    }

    pub(crate) const fn predicted_weight(&self) -> Weight {
        self.weight
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{ONE_PER_VB, bitcoin_scene};
    use crate::test_util::units;

    #[test]
    fn a_payload_states_the_fee_and_weight_of_its_transaction() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        assert_eq!(built.payload.intent().sources, [scene.ours.address()]);
        assert_eq!(built.payload.intent().to, scene.theirs.address());
        assert_eq!(built.payload.fee(), units(141));
        assert_eq!(built.payload.predicted_weight(), Weight::from_wu(561));
    }

    #[test]
    fn a_payload_that_spends_more_than_it_holds_or_other_coins_is_refused() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let inflated =
            built.payload.altered(|tx| tx.output[0].value = bitcoin::Amount::from_sat(1_000_000));
        assert!(matches!(inflated, Err(UtxoError::Payload { .. })), "{inflated:?}");
        let misplaced = built.payload.altered(|tx| tx.input[0].previous_output.vout += 1);
        assert!(matches!(misplaced, Err(UtxoError::Payload { .. })), "{misplaced:?}");
    }
}
