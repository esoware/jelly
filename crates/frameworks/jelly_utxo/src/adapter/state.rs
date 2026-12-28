use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bitcoin::Txid;
use jelly_core::{Clock, Deadline, confirmations};
use jelly_electrum::HistoryEntry;

use crate::adapter::watched::Watched;
use crate::claim::OutpointClaims;
use crate::cursor::{CursorPending, SyncCursor};
use crate::pass::Decoded;
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

#[derive(Debug, Clone, Default)]
struct AddressState {
    coins: Vec<Utxo>,
    heights: HashMap<Txid, Option<u32>>,
    has_listed_coins: bool,
}

/// Each pass rebuilds this from scratch, so the next full pass picks up any cursor a
/// cut pass advanced.
#[derive(Debug, Clone, Default)]
pub(super) struct ChainState {
    tip: Option<u32>,
    addresses: BTreeMap<i64, AddressState>,
    unsettled: Unsettled,
    decoded: BTreeMap<Txid, Arc<Decoded>>,
    /// When each payment that no server lists counts as unseen.
    unseen_at: BTreeMap<Txid, Deadline>,
}

impl ChainState {
    pub(super) fn at_tip(tip_height: u32, decoded: BTreeMap<Txid, Arc<Decoded>>) -> Self {
        Self { tip: Some(tip_height), decoded, ..Self::default() }
    }

    pub(super) fn record(
        &mut self,
        address_id: i64,
        coins: Vec<Utxo>,
        history: &[HistoryEntry],
        has_listed_coins: bool,
    ) {
        let heights = history.iter().map(|item| (item.txid, item.height)).collect();
        self.addresses.insert(address_id, AddressState { coins, heights, has_listed_coins });
    }

    /// Stands in for a pass until the first one reads the address.
    pub(super) fn adopt(&mut self, entry: &Watched, cursor: &SyncCursor) {
        let coins = cursor.restore(&entry.script);
        self.record(entry.address_id, coins, &cursor.history(), false);
        self.remember(cursor.pending());
    }

    pub(super) fn has_listed_coins(&self, address_id: i64) -> bool {
        self.addresses.get(&address_id).is_some_and(|state| state.has_listed_coins)
    }

    pub(super) fn remember<'a>(&mut self, txs: impl IntoIterator<Item = &'a CursorPending>) {
        self.unsettled.extend(txs);
    }

    /// Call once `self` has all that a pass read, before it takes the place of `last`.
    pub(super) fn go_on_from(&mut self, last: &Self, unseen_at: Deadline) {
        let unlisted = self.unsettled.iter().filter(|tx| tx.unlisted.is_some());
        self.unseen_at = unlisted
            .map(|tx| (tx.txid, last.unseen_at.get(&tx.txid).copied().unwrap_or(unseen_at)))
            .collect();
    }

    pub(super) fn is_unseen(&self, txid: &Txid, clock: &dyn Clock) -> bool {
        self.unseen_at.get(txid).is_some_and(|at| at.is_expired(clock))
    }

    pub(super) const fn unsettled(&self) -> &Unsettled {
        &self.unsettled
    }

    pub(super) const fn tip(&self) -> Option<u32> {
        self.tip
    }

    /// Pending transactions a pass of this session read.
    pub(super) const fn decoded(&self) -> &BTreeMap<Txid, Arc<Decoded>> {
        &self.decoded
    }

    pub(super) fn spendable(&self, address_id: i64, claims: &OutpointClaims) -> Vec<Utxo> {
        let state = self.addresses.get(&address_id);
        state.map_or_default(|state| claims.spendable(&state.coins))
    }

    pub(super) fn is_listed(&self, txid: &Txid) -> bool {
        self.addresses.values().any(|state| state.heights.contains_key(txid))
    }

    pub(super) fn confirmations(&self, txid: &Txid) -> u32 {
        let height =
            self.addresses.values().find_map(|state| state.heights.get(txid).copied().flatten());
        confirmations(height.map(u64::from), u64::from(self.tip.unwrap_or(0)))
    }

    pub(super) fn is_pending(&self, txid: &Txid) -> bool {
        let mut sightings =
            self.addresses.values().filter_map(|state| state.heights.get(txid)).peekable();
        sightings.peek().is_some() && sightings.all(Option::is_none)
    }

    /// Leaves claims alone. The engine resets the watch set before every pass, so
    /// releasing them here would free every claimed coin each poll.
    pub(super) fn retain(&mut self, watched: &[Watched]) {
        self.addresses.retain(|id, _| watched.iter().any(|entry| entry.address_id == *id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::fixture_txid;

    #[test]
    fn a_confirmed_sighting_is_not_hidden_by_an_earlier_unconfirmed_address() {
        let txid = fixture_txid(1);
        let mut state = ChainState::at_tip(102, BTreeMap::new());
        state.record(1, Vec::new(), &[HistoryEntry { txid, height: None }], true);
        state.record(2, Vec::new(), &[HistoryEntry { txid, height: Some(100) }], true);

        assert_eq!(state.confirmations(&txid), 3);
    }
}
