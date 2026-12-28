use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bitcoin::Txid;
use jelly_core::confirmations;
use jelly_electrum::HistoryEntry;

use crate::adapter::watched::Watched;
use crate::claim::OutpointClaims;
use crate::cursor::CursorPending;
use crate::pass::{Decoded, PendingTx};
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

#[derive(Debug, Clone, Default)]
struct AddressState {
    coins: Vec<Utxo>,
    heights: HashMap<Txid, Option<u32>>,
    /// The next pass reads this without holding the state's lock.
    pending: Arc<[PendingTx]>,
    has_listed_coins: bool,
}

/// Each pass rebuilds this from scratch, so the next full pass picks up any cursor a
/// cut pass advanced.
#[derive(Debug, Clone, Default)]
pub(super) struct ChainState {
    tip: Option<u32>,
    addresses: BTreeMap<i64, AddressState>,
    unsettled: Unsettled,
}

impl ChainState {
    pub(super) fn at_tip(tip_height: u32) -> Self {
        Self { tip: Some(tip_height), ..Self::default() }
    }

    pub(super) fn record(
        &mut self,
        address_id: i64,
        coins: Vec<Utxo>,
        history: &[HistoryEntry],
        pending: Arc<[PendingTx]>,
        has_listed_coins: bool,
    ) {
        let heights = history.iter().map(|item| (item.txid, item.height)).collect();
        let state = AddressState { coins, heights, pending, has_listed_coins };
        self.addresses.insert(address_id, state);
    }

    pub(super) fn has_listed_coins(&self, address_id: i64) -> bool {
        self.addresses.get(&address_id).is_some_and(|state| state.has_listed_coins)
    }

    pub(super) fn remember<'a>(&mut self, txs: impl IntoIterator<Item = &'a CursorPending>) {
        self.unsettled.extend(txs);
    }

    pub(super) const fn unsettled(&self) -> &Unsettled {
        &self.unsettled
    }

    pub(super) const fn tip(&self) -> Option<u32> {
        self.tip
    }

    pub(super) fn pending_by_address(&self) -> BTreeMap<i64, Arc<[PendingTx]>> {
        self.addresses
            .iter()
            .map(|(address_id, state)| (*address_id, Arc::clone(&state.pending)))
            .collect()
    }

    /// Pending transactions a pass of this session read.
    pub(super) fn decoded(&self) -> BTreeMap<Txid, Arc<Decoded>> {
        let pending = self.addresses.values().flat_map(|state| state.pending.iter());
        pending.map(|tx| (tx.txid, Arc::clone(&tx.decoded))).collect()
    }

    pub(super) fn spendable(&self, address_id: i64, claims: &OutpointClaims) -> Option<Vec<Utxo>> {
        self.addresses.get(&address_id).map(|state| claims.spendable(&state.coins))
    }

    pub(super) fn has_read(&self, address_id: i64) -> bool {
        self.addresses.contains_key(&address_id)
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
        let mut state = ChainState::at_tip(102);
        state.record(1, Vec::new(), &[HistoryEntry { txid, height: None }], Arc::default(), true);
        state.record(
            2,
            Vec::new(),
            &[HistoryEntry { txid, height: Some(100) }],
            Arc::default(),
            true,
        );

        assert_eq!(state.confirmations(&txid), 3);
    }
}
