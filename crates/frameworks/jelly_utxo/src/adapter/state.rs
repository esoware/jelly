use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use bitcoin::Txid;
use jelly_core::{Amount, confirmations};
use jelly_electrum::HistoryEntry;

use crate::adapter::watched::Watched;
use crate::claim::OutpointClaims;
use crate::error::UtxoError;
use crate::pass::PendingTx;
use crate::utxo::{Utxo, sum};

#[derive(Debug, Clone, Default)]
struct AddressState {
    coins: Vec<Utxo>,
    heights: HashMap<Txid, Option<u32>>,
    /// The next pass reads this without holding the state's lock.
    pending: Arc<[PendingTx]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Descendants {
    pub(super) fee: Amount,
    pub(super) count: usize,
}

/// Each pass rebuilds this from scratch, so the next full pass picks up any cursor a
/// cut pass advanced.
#[derive(Debug, Clone, Default)]
pub(super) struct ChainState {
    tip: Option<u32>,
    addresses: BTreeMap<i64, AddressState>,
}

impl ChainState {
    pub(super) const fn at_tip(tip_height: u32) -> Self {
        Self { tip: Some(tip_height), addresses: BTreeMap::new() }
    }

    pub(super) fn record(
        &mut self,
        address_id: i64,
        coins: Vec<Utxo>,
        history: &[HistoryEntry],
        pending: Vec<PendingTx>,
    ) {
        let heights = history.iter().map(|item| (item.txid, item.confirmation.height())).collect();
        self.addresses.insert(address_id, AddressState { coins, heights, pending: pending.into() });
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

    pub(super) fn spendable(&self, address_id: i64, claims: &OutpointClaims) -> Option<Vec<Utxo>> {
        self.addresses.get(&address_id).map(|state| claims.spendable(&state.coins))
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

    pub(super) fn descendants(&self, txid: Txid) -> Result<Descendants, UtxoError> {
        let mut pending: BTreeMap<Txid, &PendingTx> = BTreeMap::new();
        for tx in self.addresses.values().flat_map(|state| state.pending.iter()) {
            pending.entry(tx.txid).or_insert(tx);
        }
        let mut evicted: HashSet<Txid> = HashSet::from([txid]);
        let mut total = Amount::ZERO;
        let mut has_grown = true;
        while has_grown {
            has_grown = false;
            for tx in pending.values() {
                if evicted.contains(&tx.txid)
                    || !tx.spends.iter().any(|outpoint| evicted.contains(&outpoint.txid))
                {
                    continue;
                }
                let fee = tx.record.fee.ok_or(UtxoError::UnpricedDescendant { txid: tx.txid })?;
                total = sum([total, fee]);
                evicted.insert(tx.txid);
                has_grown = true;
            }
        }
        Ok(Descendants { fee: total, count: evicted.len() - 1 })
    }

    /// Leaves claims alone. The engine resets the watch set before every pass, so
    /// releasing them here would free every claimed coin each poll.
    pub(super) fn retain(&mut self, watched: &[Watched]) {
        self.addresses.retain(|id, _| watched.iter().any(|entry| entry.address_id == *id));
    }
}

#[cfg(test)]
mod tests {
    use jelly_electrum::Confirmation;

    use super::*;
    use crate::test_util::fixture_txid;

    #[test]
    fn a_confirmed_sighting_is_not_hidden_by_an_earlier_unconfirmed_address() {
        let txid = fixture_txid(1);
        let mut state = ChainState::at_tip(102);
        state.record(
            1,
            Vec::new(),
            &[HistoryEntry {
                txid,
                confirmation: Confirmation::Mempool { has_unconfirmed_parents: false },
                fee: None,
            }],
            Vec::new(),
        );
        state.record(
            2,
            Vec::new(),
            &[HistoryEntry {
                txid,
                confirmation: Confirmation::Confirmed { height: 100 },
                fee: None,
            }],
            Vec::new(),
        );

        assert_eq!(state.confirmations(&txid), 3);
    }
}
