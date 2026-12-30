use std::collections::{BTreeMap, BTreeSet};

use bitcoin::{OutPoint, Txid};
use jelly_core::{Amount, TxDirection};

use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::utxo::sum;

/// The wallet's pending and lately mined transactions, whichever servers list them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Unsettled {
    txs: BTreeMap<Txid, CursorPending>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Eviction {
    /// Includes the original.
    pub(crate) txids: BTreeSet<Txid>,
    pub(crate) descendant_fee: Amount,
}

impl Unsettled {
    pub(crate) fn extend<'a>(&mut self, txs: impl IntoIterator<Item = &'a CursorPending>) {
        for tx in txs {
            let known = self.txs.entry(tx.txid).or_insert_with(|| tx.clone());
            known.fee = known.fee.or(tx.fee);
            known.is_checked |= tx.is_checked;
            // An address that only gets the change records a send as incoming.
            if known.direction == TxDirection::Incoming {
                known.direction = tx.direction;
            }
        }
    }

    pub(crate) fn contains(&self, txid: &Txid) -> bool {
        self.txs.contains_key(txid)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &CursorPending> {
        self.txs.values()
    }

    pub(crate) fn spenders(&self, spends: &[OutPoint]) -> BTreeSet<Txid> {
        self.txs
            .values()
            .filter(|tx| tx.spends.iter().any(|outpoint| spends.contains(outpoint)))
            .map(|tx| tx.txid)
            .collect()
    }

    pub(crate) fn rivals(&self) -> BTreeSet<Txid> {
        let mut spenders: BTreeMap<OutPoint, Vec<Txid>> = BTreeMap::new();
        for tx in self.txs.values() {
            for outpoint in &tx.spends {
                spenders.entry(*outpoint).or_default().push(tx.txid);
            }
        }
        spenders.into_values().filter(|txids| txids.len() > 1).flatten().collect()
    }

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

    /// `owner` can be a payment built again. What spends that one's outputs stays valid.
    pub(crate) fn conflicts(&self, owner: Txid, spends: &[OutPoint]) -> BTreeSet<Txid> {
        let mut spenders = self.spenders(spends);
        let known = spenders.take(&owner);
        let mut conflicts = self.with_descendants(spenders);
        conflicts.extend(known);
        conflicts
    }

    /// Leaves out an unchecked descendant, since a server can make one up that claims any fee.
    pub(crate) fn eviction(&self, original: Txid) -> Result<Eviction, UtxoError> {
        let mut checked = self.clone();
        checked.txs.retain(|_, tx| tx.is_checked);
        let txids = checked.with_descendants(BTreeSet::from([original]));
        let fees: Vec<Amount> = txids
            .iter()
            .filter(|txid| **txid != original)
            .map(|txid| self.txs[txid].fee.ok_or(UtxoError::UnpricedDescendant { txid: *txid }))
            .collect::<Result<_, _>>()?;
        Ok(Eviction { txids, descendant_fee: sum(fees) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::fixture_txid;

    #[test]
    fn a_send_that_one_address_only_got_change_from_is_no_incoming_payment() {
        let sent = CursorPending {
            txid: fixture_txid(1),
            direction: TxDirection::Outgoing,
            spends: vec![OutPoint { txid: fixture_txid(9), vout: 0 }],
            fee: None,
            height: None,
            unlisted_since: None,
            is_checked: true,
        };
        let change = CursorPending { direction: TxDirection::Incoming, ..sent.clone() };
        for order in [[&sent, &change], [&change, &sent]] {
            let mut unsettled = Unsettled::default();
            unsettled.extend(order);
            let known: Vec<TxDirection> = unsettled.iter().map(|tx| tx.direction).collect();
            assert_eq!(known, [TxDirection::Outgoing]);
        }
    }
}
