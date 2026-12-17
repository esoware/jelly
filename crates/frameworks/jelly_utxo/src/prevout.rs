use std::collections::HashMap;

use bitcoin::{OutPoint, Transaction, TxOut};

#[derive(Debug, Default, Clone)]
pub(crate) struct PrevoutMap {
    known: HashMap<OutPoint, TxOut>,
}

impl PrevoutMap {
    pub(crate) fn index<'a>(txs: impl IntoIterator<Item = &'a Transaction>) -> Self {
        let mut index = Self::default();
        for tx in txs {
            index.add(tx);
        }
        index
    }

    pub(crate) fn add(&mut self, tx: &Transaction) {
        let txid = tx.compute_txid();
        for (vout, txout) in (0..).zip(&tx.output) {
            self.known.insert(OutPoint { txid, vout }, txout.clone());
        }
    }

    pub(crate) fn get(&self, outpoint: OutPoint) -> Option<&TxOut> {
        self.known.get(&outpoint)
    }
}
