use std::collections::HashMap;

use bitcoin::{OutPoint, Transaction, TxOut};

#[derive(Debug, Default, Clone)]
pub(crate) struct PrevoutMap {
    known: HashMap<OutPoint, TxOut>,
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
}
