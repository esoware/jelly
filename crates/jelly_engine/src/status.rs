use std::collections::BTreeMap;
use std::mem::take;

use jelly_core::{ChainId, ChainSyncProgress, ErrorCode};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::watch;

/// The chains whose history isn't all read yet, with the blocks left to read where a chain is read
/// block by block.
pub type LoadingChains = BTreeMap<ChainId, Option<u64>>;

/// A chain that keeps failing to sync, so its balances and history may be out of date.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StaleChain {
    pub chain: ChainId,
    pub code: ErrorCode,
    /// `None` when no pass has finished since the wallet was opened.
    pub last_synced_unix_secs: Option<i64>,
}

#[derive(Debug, Default)]
struct ChainHeights {
    tip_height: Option<u64>,
    blocks_left: Option<u64>,
    /// A pass can reach the tip with history left unread.
    is_history_complete: bool,
    last_synced_unix_secs: Option<i64>,
}

#[derive(Debug, Default)]
pub(crate) struct StatusBoard {
    chains: Mutex<BTreeMap<ChainId, ChainHeights>>,
    loading: watch::Sender<LoadingChains>,
    stale: watch::Sender<Vec<StaleChain>>,
}

impl StatusBoard {
    pub(crate) fn tip(&self, chain: ChainId) -> Option<u64> {
        self.chains.lock().get(&chain)?.tip_height
    }

    /// The preloaded tip stands in until the first pass reports a real one.
    /// Without it, a freshly unlocked wallet would show every confirmed transaction as one
    /// block deep.
    pub(crate) fn tips(&self) -> BTreeMap<ChainId, u64> {
        self.chains
            .lock()
            .iter()
            .filter_map(|(&chain, heights)| Some((chain, heights.tip_height?)))
            .collect()
    }

    pub(crate) fn loading(&self) -> watch::Receiver<LoadingChains> {
        self.loading.subscribe()
    }

    pub(crate) fn set_loading(&self, chain: ChainId, is_loading: bool) {
        let blocks_left = self.chains.lock().get(&chain).and_then(|heights| heights.blocks_left);
        self.loading.send_if_modified(|chains| {
            if is_loading {
                chains.insert(chain, blocks_left) != Some(blocks_left)
            } else {
                chains.remove(&chain).is_some()
            }
        });
    }

    pub(crate) fn stale(&self) -> watch::Receiver<Vec<StaleChain>> {
        self.stale.subscribe()
    }

    /// `None` once a pass went well, or for a chain with nothing to sync.
    pub(crate) fn set_stale(&self, chain: ChainId, code: Option<ErrorCode>) {
        let last_synced_unix_secs =
            self.chains.lock().get(&chain).and_then(|heights| heights.last_synced_unix_secs);
        self.stale.send_if_modified(|stale| {
            let row = code.map(|code| StaleChain { chain, code, last_synced_unix_secs });
            if stale.iter().find(|held| held.chain == chain) == row.as_ref() {
                return false;
            }
            stale.retain(|held| held.chain != chain);
            stale.extend(row);
            true
        });
    }

    pub(crate) fn expect_first_pass(&self, chain: ChainId) {
        if !self.chains.lock().get(&chain).is_some_and(|heights| heights.is_history_complete) {
            self.set_loading(chain, true);
        }
    }

    pub(crate) fn preload_complete_history(&self, chain: ChainId) {
        self.update(chain, |heights| heights.is_history_complete = true);
    }

    pub(crate) fn clear(&self) {
        self.chains.lock().clear();
        self.loading.send_if_modified(|chains| !take(chains).is_empty());
        self.stale.send_if_modified(|chains| !take(chains).is_empty());
    }

    pub(crate) fn preload_tip(&self, chain: ChainId, tip: u64) {
        self.update(chain, |heights| {
            heights.tip_height.get_or_insert(tip);
        });
    }

    pub(crate) fn record_success(
        &self,
        chain: ChainId,
        progress: ChainSyncProgress,
        now_unix_secs: Option<i64>,
    ) {
        self.record_progress(progress);
        self.update(chain, |heights| {
            heights.is_history_complete = progress.is_history_complete;
            heights.last_synced_unix_secs = now_unix_secs;
        });
        self.set_loading(chain, !progress.is_history_complete);
    }

    /// A missing height means the adapter didn't observe one, not that it's cleared, so
    /// the previous one stays.
    pub(crate) fn record_progress(&self, progress: ChainSyncProgress) {
        self.update(progress.chain, |heights| {
            heights.tip_height = progress.tip_height.or(heights.tip_height);
            heights.blocks_left = progress.blocks_left;
        });
        if self.loading.borrow().contains_key(&progress.chain) {
            self.set_loading(progress.chain, true);
        }
    }

    fn update(&self, chain: ChainId, change: impl FnOnce(&mut ChainHeights)) {
        change(self.chains.lock().entry(chain).or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preloaded_height_stands_in_for_the_tip_until_a_pass_reports_one() {
        let board = StatusBoard::default();
        board.preload_tip(ChainId::Bitcoin, 90);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(90));

        let progress = ChainSyncProgress::at_tip(ChainId::Bitcoin, 96, true);
        board.record_success(ChainId::Bitcoin, progress, None);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(96));
    }

    #[test]
    fn a_chain_loads_until_a_pass_finishes_its_history() {
        let board = StatusBoard::default();
        let mut loading = board.loading();
        board.preload_tip(ChainId::Litecoin, 90);
        board.preload_complete_history(ChainId::Litecoin);
        board.expect_first_pass(ChainId::Litecoin);
        assert!(!loading.has_changed().unwrap(), "an earlier session finished a pass");

        board.expect_first_pass(ChainId::Monero);
        assert_eq!(*loading.borrow_and_update(), BTreeMap::from([(ChainId::Monero, None)]));

        let partway = ChainSyncProgress {
            blocks_left: Some(50),
            ..ChainSyncProgress::at_tip(ChainId::Monero, 100, false)
        };
        board.record_progress(partway);
        assert_eq!(*loading.borrow_and_update(), BTreeMap::from([(ChainId::Monero, Some(50))]));
        board.record_success(ChainId::Monero, partway, None);
        assert!(!loading.has_changed().unwrap(), "it was already loading");

        let finished = ChainSyncProgress { is_history_complete: true, ..partway };
        board.record_progress(finished);
        assert!(!loading.has_changed().unwrap(), "the pass is still running");
        board.record_success(ChainId::Monero, finished, None);
        assert!(loading.borrow_and_update().is_empty());
    }

    #[test]
    fn clearing_forgets_every_height_and_every_loading_chain() {
        let board = StatusBoard::default();
        board.preload_tip(ChainId::Bitcoin, 90);
        board.set_loading(ChainId::Bitcoin, true);
        board.set_stale(ChainId::Bitcoin, Some(ErrorCode::Rpc));
        board.clear();
        assert!(board.tips().is_empty());
        assert!(board.loading().borrow().is_empty());
        assert!(board.stale().borrow().is_empty());
    }

    #[test]
    fn a_chain_that_fails_the_same_way_again_is_no_news() {
        let board = StatusBoard::default();
        let mut stale = board.stale();
        for chain in [ChainId::Bitcoin, ChainId::Litecoin] {
            board.set_stale(chain, Some(ErrorCode::Rpc));
        }
        stale.mark_unchanged();
        board.set_stale(ChainId::Bitcoin, Some(ErrorCode::Rpc));
        board.set_stale(ChainId::Monero, None);
        assert!(!stale.has_changed().unwrap());

        board.set_stale(ChainId::Bitcoin, Some(ErrorCode::Storage));
        assert!(stale.has_changed().unwrap());
        assert_eq!(stale.borrow_and_update().len(), 2);
    }

    /// A pass can finish without having read a tip.
    #[test]
    fn progress_that_states_no_height_leaves_the_last_one_standing() {
        let board = StatusBoard::default();
        let tip = || board.tips().get(&ChainId::Bitcoin).copied();
        board.preload_tip(ChainId::Bitcoin, 800_000);

        let partway = ChainSyncProgress::at_tip(ChainId::Bitcoin, 800_010, false);
        board.record_progress(ChainSyncProgress { tip_height: None, ..partway });
        assert_eq!(tip(), Some(800_000), "the preloaded height survives");
        // A stated height still wins, even going down.
        for height in [800_010, 700_000] {
            board.record_progress(ChainSyncProgress { tip_height: Some(height), ..partway });
            assert_eq!(tip(), Some(height));
        }
    }
}
