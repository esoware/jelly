use std::collections::BTreeMap;
use std::mem::take;

use jelly_core::{ChainId, ChainSyncProgress};
use parking_lot::Mutex;
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChainHeights {
    pub(crate) synced_height: Option<u64>,
    pub(crate) tip_height: Option<u64>,
    /// A pass can reach the tip with history left unread.
    is_history_complete: bool,
}

#[derive(Debug, Default)]
pub(crate) struct StatusBoard {
    chains: Mutex<BTreeMap<ChainId, ChainHeights>>,
    loading: watch::Sender<LoadingChains>,
}

/// The chains whose history isn't all read yet, with the blocks left to read where a chain is read
/// block by block and both of its heights are known.
pub type LoadingChains = BTreeMap<ChainId, Option<u64>>;

impl ChainHeights {
    fn blocks_left(&self) -> Option<u64> {
        Some(self.tip_height?.saturating_sub(self.synced_height?))
    }
}

impl StatusBoard {
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn heights(&self, chain: ChainId) -> Option<ChainHeights> {
        self.chains.lock().get(&chain).copied()
    }

    /// The preloaded synced height stands in until the first pass reports a real tip.
    /// Without it, a freshly unlocked wallet would show every confirmed transaction as one
    /// block deep.
    pub(crate) fn tips(&self) -> BTreeMap<ChainId, u64> {
        self.chains
            .lock()
            .iter()
            .filter_map(|(&chain, heights)| {
                heights.tip_height.or(heights.synced_height).map(|tip| (chain, tip))
            })
            .collect()
    }

    pub(crate) fn tip(&self, chain: ChainId) -> Option<u64> {
        self.chains.lock().get(&chain)?.tip_height
    }

    pub(crate) fn loading(&self) -> watch::Receiver<LoadingChains> {
        self.loading.subscribe()
    }

    pub(crate) fn set_loading(&self, chain: ChainId, is_loading: bool) {
        let blocks_left = self.chains.lock().get(&chain).and_then(ChainHeights::blocks_left);
        self.loading.send_if_modified(|chains| {
            if is_loading {
                chains.insert(chain, blocks_left) != Some(blocks_left)
            } else {
                chains.remove(&chain).is_some()
            }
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
    }

    pub(crate) fn preload_height(&self, chain: ChainId, synced: u64) {
        self.update(chain, |heights| {
            if heights.synced_height.is_none() {
                heights.synced_height = Some(synced);
            }
        });
    }

    pub(crate) fn record_success(&self, chain: ChainId, progress: ChainSyncProgress) {
        self.update(chain, |heights| {
            heights.synced_height = progress.synced_height;
            heights.tip_height = progress.tip_height;
            heights.is_history_complete = progress.is_history_complete;
        });
        self.set_loading(chain, !progress.is_history_complete);
    }

    /// A missing height means the adapter didn't observe one, not that it's cleared, so
    /// the previous one stays.
    pub(crate) fn record_progress(&self, progress: ChainSyncProgress) {
        self.update(progress.chain, |heights| {
            if progress.synced_height.is_some() {
                heights.synced_height = progress.synced_height;
            }
            if progress.tip_height.is_some() {
                heights.tip_height = progress.tip_height;
            }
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
        board.preload_height(ChainId::Bitcoin, 90);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(90));

        let progress = ChainSyncProgress {
            chain: ChainId::Bitcoin,
            synced_height: Some(95),
            tip_height: Some(96),
            is_history_complete: true,
        };
        board.record_success(ChainId::Bitcoin, progress);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(96));
    }

    /// An Electrum pass reports no synced height until it finishes.
    #[test]
    fn progress_that_states_no_height_leaves_the_last_one_standing() {
        let board = StatusBoard::default();
        board.preload_height(ChainId::Bitcoin, 800_000);

        let partway = ChainSyncProgress::at_tip(ChainId::Bitcoin, 800_010, false);
        board.record_progress(partway);

        let found = board.heights(ChainId::Bitcoin).expect("the heights");
        assert_eq!(found.synced_height, Some(800_000), "the preloaded height survives");
        assert_eq!(found.tip_height, Some(800_010));

        // A stated height still wins, even going down, since a rescan from a birthday
        // restarts lower.
        board.record_progress(ChainSyncProgress {
            chain: ChainId::Bitcoin,
            synced_height: Some(700_000),
            tip_height: Some(800_011),
            is_history_complete: false,
        });
        let found = board.heights(ChainId::Bitcoin).expect("the heights");
        assert_eq!(found.synced_height, Some(700_000));
        assert_eq!(found.tip_height, Some(800_011));
    }

    #[test]
    fn a_chain_loads_until_a_pass_finishes_its_history() {
        let board = StatusBoard::default();
        let mut loading = board.loading();
        board.preload_height(ChainId::Litecoin, 90);
        board.preload_complete_history(ChainId::Litecoin);
        board.expect_first_pass(ChainId::Litecoin);
        assert!(!loading.has_changed().unwrap(), "an earlier session finished a pass");

        board.expect_first_pass(ChainId::Bitcoin);
        assert_eq!(*loading.borrow_and_update(), BTreeMap::from([(ChainId::Bitcoin, None)]));

        let partway = ChainSyncProgress::at_tip(ChainId::Bitcoin, 100, false);
        board.record_success(ChainId::Bitcoin, partway);
        assert!(!loading.has_changed().unwrap(), "it was already loading");

        let finished = ChainSyncProgress { is_history_complete: true, ..partway };
        board.record_progress(finished);
        assert!(!loading.has_changed().unwrap(), "the pass is still running");
        board.record_success(ChainId::Bitcoin, finished);
        assert!(loading.borrow_and_update().is_empty());
    }

    #[test]
    fn a_long_scan_counts_down_the_blocks_it_has_left() {
        let board = StatusBoard::default();
        let mut loading = board.loading();
        let at = |synced_height, is_history_complete| ChainSyncProgress {
            chain: ChainId::Monero,
            synced_height: Some(synced_height),
            tip_height: Some(3_000_000),
            is_history_complete,
        };
        board.record_progress(at(2_000_000, false));
        assert!(!loading.has_changed().unwrap(), "nothing is loading yet");
        board.expect_first_pass(ChainId::Monero);
        let mut left = || loading.borrow_and_update().get(&ChainId::Monero).copied();
        assert_eq!(left(), Some(Some(1_000_000)));
        board.record_progress(at(2_000_200, false));
        assert_eq!(left(), Some(Some(999_800)));
        board.record_success(ChainId::Monero, at(2_020_000, false));
        assert_eq!(left(), Some(Some(980_000)));
        board.record_success(ChainId::Monero, at(3_000_000, true));
        assert_eq!(left(), None);
    }

    #[test]
    fn clearing_forgets_every_height_and_every_loading_chain() {
        let board = StatusBoard::default();
        board.preload_height(ChainId::Bitcoin, 90);
        board.set_loading(ChainId::Bitcoin, true);
        board.clear();
        assert!(board.tips().is_empty());
        assert!(board.loading().borrow().is_empty());
    }
}
