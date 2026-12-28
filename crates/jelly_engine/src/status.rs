use std::collections::BTreeMap;
use std::mem::take;
use std::time::Duration;

use jelly_core::{ChainId, ChainSyncProgress, ErrorCode, duration_millis};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::watch;

/// A chain that fails for a moment recovers by itself, so nobody is told.
const STALE_AFTER: Duration = Duration::from_secs(30);
const STALE_PASSES: u32 = 2;

/// A chain whose balances and history may be out of date.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StaleChain {
    pub chain: ChainId,
    pub code: ErrorCode,
    /// `None` when no pass has finished since the wallet was opened.
    pub last_synced_unix_secs: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct Failing {
    since_elapsed_millis: u64,
    passes: u32,
    code: ErrorCode,
    is_stale: bool,
}

#[derive(Debug, Default)]
struct Freshness {
    last_synced_unix_secs: Option<i64>,
    failing: Option<Failing>,
    /// The database refused what a pass that finished had read.
    has_lost_rows: bool,
}

impl Freshness {
    fn stale_code(&self) -> Option<ErrorCode> {
        if self.has_lost_rows {
            return Some(ErrorCode::Storage);
        }
        self.failing.filter(|failing| failing.is_stale).map(|failing| failing.code)
    }
}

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
    freshness: Mutex<BTreeMap<ChainId, Freshness>>,
    stale: watch::Sender<Vec<StaleChain>>,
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
        self.update_freshness(BTreeMap::clear);
    }

    pub(crate) fn stale(&self) -> watch::Receiver<Vec<StaleChain>> {
        self.stale.subscribe()
    }

    /// For a chain that has nothing to sync.
    pub(crate) fn forget_failures(&self, chain: ChainId) {
        self.update_freshness(|chains| {
            chains.remove(&chain);
        });
    }

    pub(crate) fn record_failure(
        &self,
        chain: ChainId,
        code: ErrorCode,
        began_elapsed_millis: u64,
        now_elapsed_millis: u64,
    ) {
        self.update_freshness(|chains| {
            let failing = chains.entry(chain).or_default().failing.get_or_insert(Failing {
                since_elapsed_millis: began_elapsed_millis,
                passes: 0,
                code,
                is_stale: false,
            });
            failing.passes = failing.passes.saturating_add(1);
            failing.code = code;
            let failing_for = now_elapsed_millis.saturating_sub(failing.since_elapsed_millis);
            failing.is_stale |=
                failing.passes >= STALE_PASSES && failing_for >= duration_millis(STALE_AFTER);
        });
    }

    pub(crate) fn set_lost_rows(&self, chain: ChainId, has_lost_rows: bool) {
        self.update_freshness(|chains| {
            chains.entry(chain).or_default().has_lost_rows = has_lost_rows;
        });
    }

    pub(crate) fn preload_height(&self, chain: ChainId, synced: u64) {
        self.update(chain, |heights| {
            if heights.synced_height.is_none() {
                heights.synced_height = Some(synced);
            }
        });
    }

    pub(crate) fn record_success(
        &self,
        chain: ChainId,
        progress: ChainSyncProgress,
        now_unix_secs: Option<i64>,
    ) {
        self.update(chain, |heights| {
            heights.synced_height = progress.synced_height;
            heights.tip_height = progress.tip_height;
            heights.is_history_complete = progress.is_history_complete;
        });
        self.set_loading(chain, !progress.is_history_complete);
        self.update_freshness(|chains| {
            let freshness = chains.entry(chain).or_default();
            freshness.failing = None;
            freshness.last_synced_unix_secs = now_unix_secs;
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
        if self.loading.borrow().contains_key(&progress.chain) {
            self.set_loading(progress.chain, true);
        }
    }

    fn update(&self, chain: ChainId, change: impl FnOnce(&mut ChainHeights)) {
        change(self.chains.lock().entry(chain).or_default());
    }

    /// Publishes under the lock, so the newest change is published last.
    fn update_freshness(&self, change: impl FnOnce(&mut BTreeMap<ChainId, Freshness>)) {
        let mut chains = self.freshness.lock();
        change(&mut chains);
        let stale: Vec<StaleChain> = chains
            .iter()
            .filter_map(|(&chain, freshness)| {
                let last_synced_unix_secs = freshness.last_synced_unix_secs;
                Some(StaleChain { chain, code: freshness.stale_code()?, last_synced_unix_secs })
            })
            .collect();
        self.stale.send_if_modified(|published| {
            let has_changed = *published != stale;
            *published = stale;
            has_changed
        });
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
        board.record_success(ChainId::Bitcoin, progress, None);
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
        board.record_success(ChainId::Bitcoin, partway, None);
        assert!(!loading.has_changed().unwrap(), "it was already loading");

        let finished = ChainSyncProgress { is_history_complete: true, ..partway };
        board.record_progress(finished);
        assert!(!loading.has_changed().unwrap(), "the pass is still running");
        board.record_success(ChainId::Bitcoin, finished, None);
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
        board.record_success(ChainId::Monero, at(2_020_000, false), None);
        assert_eq!(left(), Some(Some(980_000)));
        board.record_success(ChainId::Monero, at(3_000_000, true), None);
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
    const HALF_MINUTE: u64 = 30_000;

    fn finished() -> ChainSyncProgress {
        ChainSyncProgress::at_tip(ChainId::Bitcoin, 100, true)
    }

    fn stale_codes(board: &StatusBoard) -> Vec<(ChainId, ErrorCode)> {
        board.stale().borrow().iter().map(|stale| (stale.chain, stale.code)).collect()
    }

    #[test]
    fn a_chain_is_stale_after_half_a_minute_and_two_failed_passes() {
        let board = StatusBoard::default();
        let chain = ChainId::Bitcoin;
        board.record_success(chain, finished(), Some(1_700_000_000));

        board.record_failure(chain, ErrorCode::EndpointsDown, 0, HALF_MINUTE);
        assert!(stale_codes(&board).is_empty(), "one slow pass");
        let quick = StatusBoard::default();
        quick.record_failure(chain, ErrorCode::EndpointsDown, 0, 1);
        quick.record_failure(chain, ErrorCode::EndpointsDown, 2_000, 2_001);
        assert!(stale_codes(&quick).is_empty(), "two quick ones");

        let mut published = board.stale();
        published.mark_unchanged();
        board.record_failure(chain, ErrorCode::EndpointsDown, HALF_MINUTE, HALF_MINUTE + 1);
        assert_eq!(
            *published.borrow_and_update(),
            [StaleChain {
                chain,
                code: ErrorCode::EndpointsDown,
                last_synced_unix_secs: Some(1_700_000_000)
            }]
        );
        board.record_failure(chain, ErrorCode::EndpointsDown, 2 * HALF_MINUTE, 2 * HALF_MINUTE);
        assert!(!published.has_changed().unwrap(), "another failure is no news");

        board.record_success(chain, finished(), None);
        assert!(stale_codes(&board).is_empty());
        board.record_failure(chain, ErrorCode::Rpc, 3 * HALF_MINUTE, 4 * HALF_MINUTE);
        assert!(stale_codes(&board).is_empty(), "the count starts over");
    }

    #[test]
    fn refused_rows_outlast_the_passes_that_read_them() {
        let board = StatusBoard::default();
        board.set_lost_rows(ChainId::Bitcoin, true);
        board.record_success(ChainId::Bitcoin, finished(), None);
        assert_eq!(stale_codes(&board), [(ChainId::Bitcoin, ErrorCode::Storage)]);
        board.set_lost_rows(ChainId::Bitcoin, false);
        assert!(stale_codes(&board).is_empty());
    }

    #[test]
    fn clearing_and_forgetting_leave_no_chain_stale() {
        let board = StatusBoard::default();
        for chain in [ChainId::Bitcoin, ChainId::Solana] {
            board.set_lost_rows(chain, true);
        }
        board.forget_failures(ChainId::Bitcoin);
        assert_eq!(stale_codes(&board), [(ChainId::Solana, ErrorCode::Storage)]);
        board.clear();
        assert!(stale_codes(&board).is_empty());
    }
}
