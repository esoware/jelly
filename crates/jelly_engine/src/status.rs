use std::collections::BTreeMap;

use jelly_core::{ChainId, ChainSyncProgress};
use parking_lot::Mutex;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChainHeights {
    pub(crate) synced_height: Option<u64>,
    pub(crate) tip_height: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct StatusBoard {
    chains: Mutex<BTreeMap<ChainId, ChainHeights>>,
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

    pub(crate) fn clear(&self) {
        self.chains.lock().clear();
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
        });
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
    }

    fn update(&self, chain: ChainId, change: impl FnOnce(&mut ChainHeights)) {
        change(self.chains.lock().entry(chain).or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_success_sets_the_tip_history_counts_from() {
        let board = StatusBoard::default();
        let progress = ChainSyncProgress {
            chain: ChainId::Bitcoin,
            synced_height: Some(10),
            tip_height: Some(12),
        };
        board.record_success(ChainId::Bitcoin, progress);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(12));
    }

    #[test]
    fn a_preloaded_height_stands_in_for_the_tip_until_a_pass_reports_one() {
        let board = StatusBoard::default();
        board.preload_height(ChainId::Bitcoin, 90);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(90));

        let progress = ChainSyncProgress {
            chain: ChainId::Bitcoin,
            synced_height: Some(95),
            tip_height: Some(96),
        };
        board.record_success(ChainId::Bitcoin, progress);
        assert_eq!(board.tips().get(&ChainId::Bitcoin).copied(), Some(96));
    }

    /// An Electrum pass reports no synced height until it finishes.
    #[test]
    fn progress_that_states_no_height_leaves_the_last_one_standing() {
        let board = StatusBoard::default();
        board.preload_height(ChainId::Bitcoin, 800_000);

        let partway = ChainSyncProgress {
            chain: ChainId::Bitcoin,
            synced_height: None,
            tip_height: Some(800_010),
        };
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
        });
        let found = board.heights(ChainId::Bitcoin).expect("the heights");
        assert_eq!(found.synced_height, Some(700_000));
        assert_eq!(found.tip_height, Some(800_011));
    }

    #[test]
    fn clearing_forgets_every_height() {
        let board = StatusBoard::default();
        board.preload_height(ChainId::Bitcoin, 90);
        board.clear();
        assert!(board.tips().is_empty());
    }
}
