use std::collections::HashMap;

use bitcoin::{OutPoint, Transaction, TxOut};
use jelly_core::Amount;

use crate::utxo::{sum, value_of};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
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

    pub(crate) fn extend(&mut self, other: &Self) {
        self.known.extend(other.known.iter().map(|(outpoint, txout)| (*outpoint, txout.clone())));
    }

    pub(crate) fn spent_by(&self, tx: &Transaction) -> Self {
        let spent = tx.input.iter().map(|txin| txin.previous_output);
        let known = spent.filter_map(|outpoint| Some((outpoint, self.get(outpoint)?.clone())));
        Self { known: known.collect() }
    }

    #[cfg(test)]
    pub(crate) fn of(spent: impl IntoIterator<Item = (OutPoint, TxOut)>) -> Self {
        Self { known: spent.into_iter().collect() }
    }

    pub(crate) fn get(&self, outpoint: OutPoint) -> Option<&TxOut> {
        self.known.get(&outpoint)
    }

    pub(crate) fn fee_of(&self, tx: &Transaction) -> Option<Amount> {
        let spent: Vec<Amount> = tx
            .input
            .iter()
            .map(|txin| self.get(txin.previous_output).map(value_of))
            .collect::<Option<_>>()?;
        sum(spent).checked_sub(sum(tx.output.iter().map(value_of)))
    }
}
