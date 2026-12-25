use std::collections::{BTreeMap, BTreeSet};

use bitcoin::{OutPoint, Txid};
use jelly_core::Amount;

use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::utxo::sum;

/// Every transaction of the wallet that could still confirm, whichever servers list it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Unsettled {
    txs: BTreeMap<Txid, CursorPending>,
}

/// What a replacement pushes out of the mempool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Eviction {
    /// The original and everything that spends its outputs.
    pub(crate) txids: BTreeSet<Txid>,
    pub(crate) descendant_fee: Amount,
}

impl Unsettled {
    pub(crate) fn extend<'a>(&mut self, txs: impl IntoIterator<Item = &'a CursorPending>) {
        for tx in txs {
            let known = self.txs.entry(tx.txid).or_insert_with(|| tx.clone());
            known.fee = known.fee.or(tx.fee);
        }
    }

    pub(crate) fn contains(&self, txid: &Txid) -> bool {
        self.txs.contains_key(txid)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &CursorPending> {
        self.txs.values()
    }

    pub(crate) fn spenders(&self, outpoint: OutPoint) -> impl Iterator<Item = Txid> {
        self.txs.values().filter(move |tx| tx.spends.contains(&outpoint)).map(|tx| tx.txid)
    }

    /// Those that share a coin with another, so only one of them can confirm.
    pub(crate) fn rivals(&self) -> BTreeSet<Txid> {
        let mut spenders: BTreeMap<OutPoint, Vec<Txid>> = BTreeMap::new();
        for tx in self.txs.values() {
            for outpoint in &tx.spends {
                spenders.entry(*outpoint).or_default().push(tx.txid);
            }
        }
        spenders.into_values().filter(|txids| txids.len() > 1).flatten().collect()
    }

    /// `txids` and everything that spends their outputs, so can't confirm without them.
    pub(crate) fn with_descendants(&self, mut txids: BTreeSet<Txid>) -> BTreeSet<Txid> {
        loop {
            let grown: Vec<Txid> = self
                .txs
                .values()
                .filter(|tx| !txids.contains(&tx.txid))
                .filter(|tx| tx.spends.iter().any(|outpoint| txids.contains(&outpoint.txid)))
                .map(|tx| tx.txid)
                .collect();
            if grown.is_empty() {
                return txids;
            }
            txids.extend(grown);
        }
    }

    /// Every transaction that can't confirm beside one that spends `spends`.
    pub(crate) fn conflicts(&self, spends: &[OutPoint]) -> BTreeSet<Txid> {
        let spenders = spends.iter().flat_map(|outpoint| self.spenders(*outpoint));
        self.with_descendants(spenders.collect())
    }

    pub(crate) fn eviction(&self, original: Txid) -> Result<Eviction, UtxoError> {
        let txids = self.with_descendants(BTreeSet::from([original]));
        let fees: Vec<Amount> = txids
            .iter()
            .filter(|txid| **txid != original)
            .map(|txid| self.txs[txid].fee.ok_or(UtxoError::UnpricedDescendant { txid: *txid }))
            .collect::<Result<_, _>>()?;
        Ok(Eviction { txids, descendant_fee: sum(fees) })
    }
}
