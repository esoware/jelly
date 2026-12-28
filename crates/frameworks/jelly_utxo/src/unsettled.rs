use std::collections::{BTreeMap, BTreeSet};

use bitcoin::{OutPoint, Txid};
use jelly_core::{Amount, TxDirection};

use crate::cursor::{CursorPending, Unlisted};
use crate::utxo::sum;

/// The wallet's pending and lately mined transactions, whichever servers list them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Unsettled {
    txs: BTreeMap<Txid, CursorPending>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Eviction {
    /// The original and all that a server ever listed on top of it.
    pub(crate) txids: BTreeSet<Txid>,
    /// Those of them that a node could have, the original included.
    pub(crate) signed: BTreeSet<Txid>,
    /// What the signed ones paid, the original left out.
    pub(crate) descendant_fee: Amount,
}

impl Unsettled {
    pub(crate) fn extend<'a>(&mut self, txs: impl IntoIterator<Item = &'a CursorPending>) {
        for tx in txs {
            let known = self.txs.entry(tx.txid).or_insert_with(|| tx.clone());
            known.fee = known.fee.or(tx.fee);
            let both = known.unlisted.zip(tx.unlisted);
            known.unlisted = both.map(|(a, b)| if a.blocks < b.blocks { a } else { b });
            known.is_checked |= tx.is_checked;
            known.is_given_up &= tx.is_given_up;
            // An address that only gets the change records a send as incoming.
            if known.direction == TxDirection::Incoming {
                known.direction = tx.direction;
            }
        }
    }

    /// What the wallet sent. A pass that has seen one knows more of it.
    pub(crate) fn extend_unseen(&mut self, sent: impl IntoIterator<Item = CursorPending>) {
        for tx in sent {
            self.txs.entry(tx.txid).or_insert(tx);
        }
    }

    pub(crate) fn contains(&self, txid: &Txid) -> bool {
        self.txs.contains_key(txid)
    }

    pub(crate) fn get(&self, txid: &Txid) -> Option<&CursorPending> {
        self.txs.get(txid)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &CursorPending> {
        self.txs.values()
    }

    /// Payments that no address of the wallet spent from, and that whoever sent them can still take
    /// back.
    pub(crate) fn strangers(&self) -> BTreeSet<Txid> {
        self.txs
            .values()
            .filter(|tx| tx.is_from_strangers() && tx.height.is_none())
            .map(|tx| tx.txid)
            .collect()
    }

    fn unlisted_for(&self, blocks: u32) -> impl Iterator<Item = &CursorPending> {
        let is_long = move |unlisted: Unlisted| unlisted.blocks >= blocks;
        self.txs.values().filter(move |tx| tx.unlisted.is_some_and(is_long))
    }

    pub(crate) fn strangers_unlisted_for(&self, blocks: u32) -> impl Iterator<Item = Txid> {
        let strangers = self.strangers();
        self.unlisted_for(blocks).map(|tx| tx.txid).filter(move |txid| strangers.contains(txid))
    }

    /// What spends the wallet's coins, though nothing says that the wallet signed it.
    pub(crate) fn unchecked_unlisted_for(&self, blocks: u32) -> impl Iterator<Item = Txid> {
        let unlisted = self.unlisted_for(blocks);
        let is_unknown =
            |tx: &&CursorPending| !(tx.is_checked || tx.is_given_up || tx.is_from_strangers());
        unlisted.filter(is_unknown).map(|tx| tx.txid)
    }

    /// Leaves out what strangers sent, even if checked. An address the user adds can turn out to
    /// have paid for one, and nobody looked for its signature.
    pub(crate) fn signed(&self) -> BTreeSet<Txid> {
        let signed = self.txs.values().filter(|tx| tx.is_checked && !tx.is_from_strangers());
        signed.map(|tx| tx.txid).collect()
    }

    pub(crate) fn spenders(&self, spends: &[OutPoint]) -> BTreeSet<Txid> {
        self.txs
            .values()
            .filter(|tx| tx.spends.iter().any(|outpoint| spends.contains(outpoint)))
            .map(|tx| tx.txid)
            .collect()
    }

    /// The coins that a payment takes only when no others do.
    pub(crate) fn held(&self) -> BTreeSet<OutPoint> {
        let holding = self.txs.values().filter(|tx| !tx.is_given_up);
        holding.flat_map(|tx| &tx.spends).copied().collect()
    }

    pub(crate) fn is_given_up(&self, txid: &Txid) -> bool {
        self.txs.get(txid).is_some_and(|tx| tx.is_given_up)
    }

    pub(crate) fn rivals(&self) -> BTreeSet<Txid> {
        let mut spenders: BTreeMap<OutPoint, Vec<Txid>> = BTreeMap::new();
        for tx in self.txs.values().filter(|tx| !tx.is_given_up) {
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

    /// The pending ones that `spends` builds on, however far back.
    pub(crate) fn ancestors(&self, spends: &[OutPoint]) -> Vec<&CursorPending> {
        let mut found: BTreeMap<Txid, &CursorPending> = BTreeMap::new();
        let mut waiting: Vec<Txid> = spends.iter().map(|outpoint| outpoint.txid).collect();
        while let Some(txid) = waiting.pop() {
            if let Some(tx) = self.txs.get(&txid).filter(|tx| tx.height.is_none())
                && found.insert(txid, tx).is_none()
            {
                waiting.extend(tx.spends.iter().map(|outpoint| outpoint.txid));
            }
        }
        found.into_values().collect()
    }

    /// `owner` can be a payment built again. What spends that one's outputs stays valid.
    pub(crate) fn conflicts(&self, owner: Txid, spends: &[OutPoint]) -> BTreeSet<Txid> {
        let mut spenders = self.spenders(spends);
        let known = spenders.take(&owner);
        let mut conflicts = self.with_descendants(spenders);
        conflicts.extend(known);
        conflicts
    }

    /// `is_signed` judges a descendant by the outputs it takes from those that passed before it, so
    /// what builds on one that fails is left out too.
    ///
    /// Leaving out a real one is safe. A node takes the replacement only if it outbids that too.
    pub(crate) fn eviction(
        &self,
        original: Txid,
        is_signed: impl Fn(&CursorPending, &[OutPoint]) -> bool,
    ) -> Eviction {
        let txids = self.with_descendants(BTreeSet::from([original]));
        let mut signed = BTreeSet::from([original]);
        let mut waiting: Vec<&CursorPending> = txids
            .iter()
            .filter(|txid| **txid != original)
            .filter_map(|txid| self.txs.get(txid))
            .collect();
        let mut fees = Vec::new();
        loop {
            let (ready, blocked): (Vec<&CursorPending>, Vec<&CursorPending>) =
                waiting.into_iter().partition(|tx| {
                    let parents = tx.spends.iter().map(|outpoint| outpoint.txid);
                    parents.filter(|txid| txids.contains(txid)).all(|txid| signed.contains(&txid))
                });
            if ready.is_empty() {
                return Eviction { txids, signed, descendant_fee: sum(fees) };
            }
            for tx in ready {
                let taken: Vec<OutPoint> = tx
                    .spends
                    .iter()
                    .filter(|outpoint| txids.contains(&outpoint.txid))
                    .copied()
                    .collect();
                if is_signed(tx, &taken) {
                    signed.insert(tx.txid);
                    fees.extend(tx.fee);
                }
            }
            waiting = blocked;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{fixture_txid, units};

    fn pending(seed: usize, parents: &[usize]) -> CursorPending {
        let spent = |parent: &usize| OutPoint { txid: fixture_txid(*parent), vout: 0 };
        CursorPending {
            txid: fixture_txid(seed),
            direction: TxDirection::Outgoing,
            spends: parents.iter().map(spent).collect(),
            fee: Some(units(10_u64.pow(u32::try_from(seed).unwrap()))),
            height: None,
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        }
    }

    #[test]
    fn what_builds_on_an_unsigned_descendant_is_left_out_even_beside_a_signed_one() {
        let mut unsettled = Unsettled::default();
        // The original spends 9, which nothing here is.
        unsettled.extend(&[
            pending(1, &[9]),
            pending(2, &[1]),
            pending(3, &[1]),
            pending(4, &[3]),
            pending(5, &[2, 3]),
            pending(6, &[8, 2]),
            CursorPending { fee: None, ..pending(7, &[6]) },
        ]);
        let judge = |tx: &CursorPending, taken: &[OutPoint]| {
            assert!(taken.iter().all(|outpoint| outpoint.txid != fixture_txid(8)), "not of these");
            tx.txid != fixture_txid(3)
        };
        let eviction = unsettled.eviction(fixture_txid(1), judge);
        assert_eq!(eviction.txids, (1..=7).map(fixture_txid).collect());
        assert_eq!(eviction.signed, [1, 2, 6, 7].map(fixture_txid).into());
        assert_eq!(eviction.descendant_fee, units(1_000_100), "2 and 6, and 7 at no known fee");
    }

    #[test]
    fn a_transaction_is_given_up_only_while_no_address_knows_better() {
        let given_up = CursorPending { is_given_up: true, ..pending(1, &[9]) };
        let checked = CursorPending { is_checked: true, ..pending(1, &[9]) };
        let rival = CursorPending { is_checked: true, ..pending(2, &[9]) };
        let coin = OutPoint { txid: fixture_txid(9), vout: 0 };
        for (known, expected) in [
            ([&given_up, &given_up], true),
            ([&given_up, &checked], false),
            ([&checked, &given_up], false),
        ] {
            let mut unsettled = Unsettled::default();
            unsettled.extend(known);
            assert_eq!(unsettled.is_given_up(&fixture_txid(1)), expected);
            assert_eq!(unsettled.held().is_empty(), expected);
            unsettled.extend([&rival]);
            assert_eq!(unsettled.rivals().is_empty(), expected, "the rival's change is free");
            assert_eq!(unsettled.spenders(&[coin]).len(), 2);
        }
    }

    #[test]
    fn a_send_that_one_address_only_got_change_from_is_no_incoming_payment() {
        let sent = pending(1, &[9]);
        let change = CursorPending { direction: TxDirection::Incoming, ..sent.clone() };
        for order in [[&sent, &change], [&change, &sent]] {
            let mut unsettled = Unsettled::default();
            unsettled.extend(order);
            let known: Vec<TxDirection> = unsettled.iter().map(|tx| tx.direction).collect();
            assert_eq!(known, [TxDirection::Outgoing]);
        }
    }
}
