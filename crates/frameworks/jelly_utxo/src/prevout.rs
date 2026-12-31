use std::collections::HashMap;

use bitcoin::{OutPoint, Transaction, TxOut};
use jelly_core::Amount;

use crate::utxo::{sum, value_of};

#[derive(Debug, Default, Clone)]
pub(crate) struct PrevoutMap {
    pub(crate) known: HashMap<OutPoint, TxOut>,
}

impl PrevoutMap {
    pub(crate) fn index<'a>(txs: impl IntoIterator<Item = &'a Transaction>) -> Self {
        let known = txs
            .into_iter()
            .flat_map(|tx| {
                let txid = tx.compute_txid();
                (0..)
                    .zip(&tx.output)
                    .map(move |(vout, txout)| (OutPoint { txid, vout }, txout.clone()))
            })
            .collect();
        Self { known }
    }

    pub(crate) fn get(&self, outpoint: OutPoint) -> Option<&TxOut> {
        self.known.get(&outpoint)
    }

    pub(crate) fn fee_of(&self, tx: &Transaction) -> Option<Amount> {
        let mut spent = Amount::ZERO;
        for txin in &tx.input {
            spent = sum([spent, value_of(self.get(txin.previous_output)?)]);
        }
        spent.checked_sub(sum(tx.output.iter().map(value_of)))
    }
}
