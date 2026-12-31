use std::collections::HashMap;

use bitcoin::{OutPoint, Transaction, TxOut, Txid};
use jelly_core::Amount;

use crate::utxo::{sum, value_of};

#[derive(Debug, Default, Clone)]
pub(crate) struct PrevoutMap<'a> {
    pub(crate) known: HashMap<OutPoint, &'a TxOut>,
}

impl<'a> PrevoutMap<'a> {
    pub(crate) fn index<'b>(txs: impl IntoIterator<Item = (&'b Txid, &'a Transaction)>) -> Self {
        let known = txs
            .into_iter()
            .flat_map(|(&txid, tx)| {
                (0..).zip(&tx.output).map(move |(vout, txout)| (OutPoint { txid, vout }, txout))
            })
            .collect();
        Self { known }
    }

    pub(crate) fn get(&self, outpoint: OutPoint) -> Option<&'a TxOut> {
        self.known.get(&outpoint).copied()
    }

    pub(crate) fn fee_of(&self, tx: &Transaction) -> Option<Amount> {
        let mut spent = Amount::ZERO;
        for txin in &tx.input {
            spent = sum([spent, value_of(self.get(txin.previous_output)?)]);
        }
        spent.checked_sub(sum(tx.output.iter().map(value_of)))
    }
}
