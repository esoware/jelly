use std::collections::BTreeSet;

use alloy::primitives::{Address, B256};
use jelly_core::{Amount, AssetId, TxDetection, TxDirection, TxRecord};
use serde::{Deserialize, Serialize};

use crate::config::EvmConfig;
use crate::params::EvmParams;
use crate::record;

const VERSION: u8 = 1;

/// Coin moved before the oldest listed token was deployed, which is where a log walk stops.
const HISTORY_FLOOR: u64 = 0;

/// A network whose history source lists no native transfers leaves a placeholder for each one.
const MAX_PLACEHOLDERS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frontier {
    Forward,
    Backfill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) from: u64,
    pub(crate) to: u64,
    pub(crate) frontier: Frontier,
}

impl Window {
    pub(crate) const fn blocks(self) -> u64 {
        self.to - self.from + 1
    }
}

/// Provider limits vary widely and often go unpublished, so the width halves on a
/// refusal and doubles after a clean window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowSize {
    blocks: u64,
    floor: u64,
    ceiling: u64,
}

impl WindowSize {
    pub(crate) const fn new(params: &EvmParams, config: &EvmConfig) -> Self {
        let ceiling = params.log_window_blocks;
        Self { blocks: ceiling, floor: config.min_log_window_blocks, ceiling }
    }

    pub(crate) const fn blocks(self) -> u64 {
        self.blocks
    }

    pub(crate) const fn is_at_floor(self) -> bool {
        self.blocks <= self.floor
    }

    #[must_use]
    pub(crate) const fn shrink(self) -> Self {
        let halved = self.blocks / 2;
        Self { blocks: if halved < self.floor { self.floor } else { halved }, ..self }
    }

    #[must_use]
    pub(crate) const fn grow(self) -> Self {
        let doubled = self.blocks * 2;
        Self { blocks: if doubled > self.ceiling { self.ceiling } else { doubled }, ..self }
    }
}

/// A native balance change no transaction explained, recorded as a balance-delta placeholder.
/// Field names are a disk format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Placeholder {
    /// No higher than the block the balance it changed from was first judged at.
    pub(crate) from: u64,
    /// The height in its txid, no lower than the block its balance was read at.
    pub(crate) at: u64,
    #[serde(rename = "incoming")]
    pub(crate) is_incoming: bool,
    pub(crate) wei: u128,
}

/// A transaction a reorganization can still remove. Field names are a disk format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Newest {
    pub(crate) height: u64,
    pub(crate) txid: B256,
}

/// Which blocks an address's history has been read for. Field names are a disk format.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Frontiers {
    pub(crate) forward_to: Option<u64>,
    pub(crate) backfill_from: Option<u64>,
    /// Read before the wallet was closed, below the gap that `backfill_from` walks down through.
    /// Lowest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    older_spans: Vec<Span>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Span {
    from: u64,
    to: u64,
}

impl Frontiers {
    /// The window that ends at the tip, because the newest transfers are the ones a user looks for.
    pub(crate) fn next_forward(&self, tip: u64, window: u64, overlap: u64) -> Option<Window> {
        let newest = tip.saturating_sub(window - 1);
        let from = match self.forward_to {
            None => newest,
            Some(done) if done >= tip => return None,
            Some(done) => newest.max((done + 1).saturating_sub(overlap)),
        };
        Some(Window { from, to: tip, frontier: Frontier::Forward })
    }

    pub(crate) fn next_backfill(&self, floor: u64, window: u64) -> Option<Window> {
        let start = self.backfill_from?;
        if start <= floor {
            return None;
        }
        let to = start - 1;
        let floor = self.older_spans.last().map_or(floor, |span| floor.max(span.to + 1));
        let from = to.saturating_sub(window - 1).max(floor);
        Some(Window { from, to, frontier: Frontier::Backfill })
    }

    /// Keeps what was read below a window that skips blocks, so only the gap is read. The last
    /// `overlap` blocks are part of it, because a reorganization can have moved them.
    pub(crate) fn leave_gap(&mut self, window: Window, overlap: u64) {
        let Some((from, done)) = self.backfill_from.zip(self.forward_to) else { return };
        let to = done.saturating_sub(overlap.min(window.blocks() - 1));
        if window.from > to + 1 {
            if from <= to {
                self.older_spans.push(Span { from, to });
            }
            self.backfill_from = None;
        }
    }

    pub(crate) fn apply(&mut self, window: Window) {
        if window.frontier == Frontier::Forward {
            self.forward_to = Some(window.to);
        }
        let mut from = self.backfill_from.map_or(window.from, |low| low.min(window.from));
        while let Some(span) = self.older_spans.pop_if(|span| from <= span.to + 1) {
            from = from.min(span.from);
        }
        self.backfill_from = Some(from);
    }

    pub(crate) const fn has_gap(&self) -> bool {
        !self.older_spans.is_empty()
    }

    pub(crate) fn is_in_gap(&self, height: u64) -> bool {
        self.older_spans.last().is_some_and(|span| height > span.to)
            && self.backfill_from.is_some_and(|from| height < from)
    }

    /// For an address with nothing below the blocks it has read.
    pub(crate) fn skip_backfill(&mut self) {
        match self.older_spans.first_mut() {
            Some(span) => span.from = HISTORY_FLOOR,
            None => self.backfill_from = Some(HISTORY_FLOOR),
        }
    }

    pub(crate) const fn is_backfill_complete(&self, floor: u64) -> bool {
        match self.backfill_from {
            Some(from) => from <= floor,
            None => false,
        }
    }
}

/// Keeps the last judged native balance and nonce, so a later pass can tell an
/// unexplained native change from a cold start. Field names are a disk format.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScanCursor {
    version: Version,
    /// Nothing wider than 64 bits can go in here, because serde can't flatten it.
    #[serde(flatten)]
    pub(crate) frontiers: Frontiers,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) native_balance: Option<u128>,
    /// Read with `native_balance`, so it says which of the address's own sends that
    /// balance reflects.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) native_nonce: Option<u64>,
    pub(crate) settled_through: u64,
    /// The history service, not a log walk, read up to `forward_to`. Logs leave out native
    /// transfers.
    ///
    /// A cursor without it may have stepped over a transfer listed late, so it reads the whole
    /// history again.
    #[serde(rename = "indexed", default)]
    pub(crate) is_indexed: bool,
    /// No higher than the block `native_balance` was first judged at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_since: Option<u64>,
    /// Oldest first, and only those no transaction has named yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) placeholders: Vec<Placeholder>,
    /// Asset keys of the tokens the frontiers cover that the user added or that were listed after
    /// 0.5.0. A key names the scale, and a token added again at another one is a new asset with no
    /// records.
    #[serde(rename = "customTokens", default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) later_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) newest: Vec<Newest>,
    /// Native transactions `native_balance` already counts that the next indexed read lists again.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) judged_txids: BTreeSet<B256>,
    /// Payments from the wallet's other addresses that `native_balance` already counts and whose
    /// sends are still tracked.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) own_income: BTreeSet<B256>,
    /// The log walk left out what Bor's native token contract logs beside the movements themselves.
    #[serde(default)]
    pub(crate) counts_coin_once: bool,
}

/// Reads and writes only the version this build knows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
struct Version;

impl TryFrom<u8> for Version {
    type Error = &'static str;

    fn try_from(stored: u8) -> Result<Self, Self::Error> {
        if stored == VERSION { Ok(Self) } else { Err("another version") }
    }
}

impl From<Version> for u8 {
    fn from(_: Version) -> Self {
        VERSION
    }
}

impl ScanCursor {
    pub(crate) fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a scan cursor is json")
    }

    /// Version 0.5.0 marked an address that was never used and went on walking its logs.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Mark {
            #[serde(rename = "unused", default)]
            has_been_unused: bool,
        }
        let mut cursor: Self = serde_json::from_slice(bytes).ok()?;
        if serde_json::from_slice::<Mark>(bytes).ok()?.has_been_unused {
            cursor.frontiers.skip_backfill();
        }
        Some(cursor)
    }

    /// Walks the logs again when version 0.5.0 did, which counted that contract's own logs too.
    pub(crate) fn count_coin_once(&mut self) {
        if !self.counts_coin_once && !self.is_indexed {
            self.frontiers = Frontiers::default();
        }
        self.counts_coin_once = true;
    }

    /// Reads the whole history again. The judged balance stays, and so do the placeholders, which
    /// the transactions found again have to replace.
    pub(crate) fn rewind(&mut self) {
        self.frontiers = Frontiers::default();
        self.is_indexed = false;
    }

    /// Reads the whole history again when `later_tokens` holds one its earlier reads passed
    /// over.
    ///
    /// A removed token took the owner's calls to it out of the native rows, and only the history
    /// service lists those, so a log walk doesn't start over.
    pub(crate) fn cover(&mut self, later_tokens: &[String]) {
        if later_tokens.iter().any(|token| !self.later_tokens.contains(token)) {
            self.rewind();
        } else if later_tokens.len() < self.later_tokens.len() {
            self.is_indexed = false;
        }
        self.later_tokens = later_tokens.to_vec();
    }

    /// One wrong height can put a frontier where no read moves it until the chain gets that far.
    pub(crate) fn forget_beyond(&mut self, highest: u64) {
        self.frontiers.forward_to = self.frontiers.forward_to.filter(|to| *to <= highest);
        self.frontiers.backfill_from = self.frontiers.backfill_from.filter(|from| *from <= highest);
        self.frontiers.older_spans.retain(|span| span.to <= highest);
    }

    /// Two judgments can share a height, because a block can land between a balance read and the
    /// height read after it.
    pub(crate) fn placeholder_height(&self, judged_at: u64) -> u64 {
        let mut height = judged_at;
        while self.placeholders.iter().any(|known| known.at == height) {
            height += 1;
        }
        height
    }

    /// A retried judgment records its placeholder under the same height again.
    pub(crate) fn remember(&mut self, placeholder: Placeholder) {
        self.placeholders.retain(|known| known.at != placeholder.at);
        self.placeholders.push(placeholder);
        if self.placeholders.len() > MAX_PLACEHOLDERS {
            self.placeholders.remove(0);
        }
    }

    /// Names the placeholder a mined native transaction accounts for, one that moved the balance
    /// by as much the same way between judgments that bracket the transaction's block.
    pub(crate) fn claim(&mut self, owner: Address, record: &mut TxRecord) {
        let Some(height) = record.height.value() else { return };
        let (is_incoming, moved) = match record.direction {
            TxDirection::Incoming => (true, Some(record.amount)),
            TxDirection::Outgoing => {
                (false, record.amount.checked_add(record.fee.unwrap_or(Amount::ZERO)))
            }
            TxDirection::SelfTransfer => (false, record.fee),
        };
        if record.detection != TxDetection::Full || !matches!(record.asset, AssetId::Native(_)) {
            return;
        }
        let Some(wei) = moved.map(Amount::base_units) else { return };
        let found = self.placeholders.iter().position(|placeholder| {
            placeholder.is_incoming == is_incoming
                && placeholder.wei == wei
                && placeholder.from < height
                && height <= placeholder.at
        });
        if let Some(index) = found {
            let placeholder = self.placeholders.remove(index);
            record.replaces = Some(record::placeholder_txid(record.asset, owner, placeholder.at));
        }
    }

    /// How far the history service has already read the whole history.
    pub(crate) fn indexed_to(&self) -> Option<u64> {
        self.frontiers
            .forward_to
            .filter(|_| self.is_indexed && self.frontiers.is_backfill_complete(HISTORY_FLOOR))
    }

    pub(crate) fn history_from(&self, overlap: u64) -> u64 {
        self.indexed_to().map_or(HISTORY_FLOOR, |to| to.saturating_sub(overlap))
    }
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use jelly_core::TxId;
    use proptest::prelude::*;
    use proptest::test_runner::RngSeed;

    use super::*;
    use crate::fixtures::ETHEREUM;

    const PROPERTY_SEED: u64 = 20_261_021;

    fn indexed(cursor: &mut ScanCursor, from: u64, to: u64) {
        cursor.is_indexed = true;
        cursor.frontiers.apply(Window { from, to, frontier: Frontier::Forward });
    }

    #[test]
    fn a_cold_cursor_starts_one_window_below_the_tip() {
        let cursor = ScanCursor::default();
        let window = cursor.frontiers.next_forward(1_000, 100, 0).expect("a first window");
        assert_eq!((window.from, window.to, window.blocks()), (901, 1_000, 100));
        assert_eq!(window.frontier, Frontier::Forward);
        assert_eq!(
            cursor.frontiers.next_backfill(0, 100),
            None,
            "the backfill needs a starting point"
        );
    }

    #[test]
    fn forward_windows_advance_and_stop_at_the_tip_without_moving_the_floor() {
        let mut cursor = ScanCursor::default();
        let first = cursor.frontiers.next_forward(1_000, 100, 0).expect("a window");
        cursor.frontiers.apply(first);
        assert_eq!(cursor.frontiers.forward_to, Some(1_000));
        assert_eq!(cursor.frontiers.backfill_from, Some(901));
        assert_eq!(cursor.frontiers.next_forward(1_000, 100, 0), None);

        for expected in [(1_001, 1_100), (1_101, 1_150)] {
            let tip = expected.1;
            let next = cursor.frontiers.next_forward(tip, 100, 0).expect("a window");
            assert_eq!((next.from, next.to), expected);
            cursor.frontiers.leave_gap(next, 0);
            cursor.frontiers.apply(next);
            assert_eq!(cursor.frontiers.next_forward(tip, 100, 0), None);
        }
        assert_eq!(
            cursor.frontiers.backfill_from,
            Some(901),
            "walking forward never moves the floor"
        );
    }

    #[test]
    fn the_backfill_walks_down_and_clamps_at_the_floor() {
        let mut cursor = ScanCursor::default();
        cursor.frontiers.apply(cursor.frontiers.next_forward(1_000, 100, 0).expect("a window"));

        for expected in [(801, 900), (701, 800), (700, 700)] {
            let window = cursor.frontiers.next_backfill(700, 100).expect("a window");
            assert_eq!((window.from, window.to), expected);
            assert_eq!(window.frontier, Frontier::Backfill);
            cursor.frontiers.apply(window);
        }
        assert_eq!(cursor.frontiers.next_backfill(700, 100), None);
        assert!(cursor.frontiers.is_backfill_complete(700));
        assert_eq!(
            cursor.frontiers.forward_to,
            Some(1_000),
            "the backfill never moves the tip frontier"
        );
    }

    #[test]
    fn the_tip_ward_walk_re_reads_the_frontier_the_last_pass_left() {
        let mut cursor = ScanCursor::default();
        cursor.frontiers.apply(cursor.frontiers.next_forward(1_000, 100, 0).expect("a window"));
        assert_eq!(cursor.frontiers.forward_to, Some(1_000));

        let next = cursor.frontiers.next_forward(1_050, 100, 12).expect("a window");
        assert_eq!((next.from, next.to), (989, 1_050), "twelve blocks back, same upper edge");

        cursor.frontiers.apply(next);
        assert_eq!(cursor.frontiers.next_forward(1_050, 100, 12), None);
        assert_eq!(
            cursor.frontiers.backfill_from,
            Some(901),
            "walking forward never moves the floor"
        );
    }

    #[test]
    fn an_indexed_read_resumes_the_same_overlap_below_the_frontier() {
        let mut cursor = ScanCursor::default();
        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        assert_eq!(cursor.history_from(12), 18_000_010 - 12);

        let mut shallow = ScanCursor::default();
        indexed(&mut shallow, HISTORY_FLOOR, HISTORY_FLOOR + 3);
        assert_eq!(shallow.history_from(12), HISTORY_FLOOR, "the overlap stops at the floor");
    }

    #[test]
    fn a_rewound_cursor_forgets_only_how_far_it_read() {
        let mut cursor = ScanCursor {
            native_balance: Some(5),
            native_nonce: Some(2),
            settled_through: 18_000_000,
            native_since: Some(17_000_000),
            later_tokens: vec!["first".to_owned()],
            counts_coin_once: true,
            ..ScanCursor::default()
        };
        let placeholder =
            Placeholder { from: 17_000_000, at: 18_000_000, is_incoming: true, wei: 5 };
        cursor.remember(placeholder);
        let unread = cursor.clone();
        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        cursor.rewind();
        assert_eq!(cursor, unread);
    }

    #[test]
    fn a_token_added_later_reads_the_history_again_and_a_removed_one_only_from_the_service() {
        let [first, second] = ["first", "second"].map(String::from);
        let mut cursor = ScanCursor { native_balance: Some(5), ..ScanCursor::default() };
        cursor.cover(from_ref(&first));
        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        let read = cursor.clone();
        cursor.cover(from_ref(&first));
        assert_eq!(cursor, read, "nothing changed");

        cursor.cover(&[first.clone(), second.clone()]);
        assert_eq!(cursor.history_from(12), HISTORY_FLOOR);
        assert_eq!(
            (cursor.frontiers.forward_to, cursor.frontiers.backfill_from),
            (None, None),
            "logs start over too"
        );
        assert_eq!(cursor.native_balance, Some(5), "a judged balance is no token's");

        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        cursor.cover(from_ref(&first));
        assert_eq!(cursor.history_from(12), HISTORY_FLOOR);
        assert_eq!(cursor.frontiers.forward_to, Some(18_000_010), "logs list no calls to it");
        cursor.cover(&[first, second]);
        assert_eq!(cursor.frontiers.forward_to, None, "it missed what happened while it was gone");
    }

    #[test]
    fn a_frontier_past_the_chain_is_forgotten_and_the_backfill_goes_on() {
        let mut cursor = ScanCursor::default();
        cursor.frontiers.apply(Window { from: 700, to: 9_000, frontier: Frontier::Forward });
        cursor.forget_beyond(9_000);
        assert_eq!(cursor.frontiers.forward_to, Some(9_000));

        cursor.forget_beyond(1_000);
        let window = cursor
            .frontiers
            .next_forward(1_000, 100, 12)
            .expect("the newest blocks are read again");
        assert_eq!((window.from, window.to), (901, 1_000));
        cursor.frontiers.apply(window);
        assert_eq!(
            (cursor.frontiers.forward_to, cursor.frontiers.backfill_from),
            (Some(1_000), Some(700))
        );

        let mut unread = ScanCursor::default();
        unread.frontiers.apply(Window { from: 8_901, to: 9_000, frontier: Frontier::Forward });
        unread.forget_beyond(1_000);
        assert_eq!((unread.frontiers.forward_to, unread.frontiers.backfill_from), (None, None));
    }

    #[test]
    fn a_service_read_that_started_above_genesis_is_done_again_from_the_floor() {
        let mut cursor = ScanCursor::default();
        indexed(&mut cursor, 4_281_611, 18_000_100);
        assert_eq!(
            cursor.history_from(0),
            HISTORY_FLOOR,
            "v0.4.0 read the service from the block its log walk stops at"
        );
    }

    #[test]
    fn history_a_log_walk_covered_is_read_again_from_the_floor() {
        let mut cursor = ScanCursor::default();
        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        cursor.is_indexed = false;
        assert!(cursor.frontiers.is_backfill_complete(HISTORY_FLOOR));
        assert_eq!(cursor.history_from(12), HISTORY_FLOOR, "logs name no native transfer");
    }

    #[test]
    fn a_cursor_from_before_the_marks_decodes_as_unmarked() {
        let stored = br#"{"version":1,"forwardTo":9,"backfillFrom":0,"nativeBalance":5,"nativeNonce":0,"settledThrough":0}"#;
        let cursor = ScanCursor::decode(stored).expect("an older cursor still reads");
        assert_eq!(cursor.frontiers.forward_to, Some(9));
        assert!(!cursor.is_indexed);
    }

    #[test]
    fn an_address_an_older_version_marked_as_unused_has_nothing_left_to_walk() {
        let stored = br#"{"version":1,"forwardTo":9000,"backfillFrom":8000,"nativeBalance":0,"nativeNonce":0,"settledThrough":0,"unused":true}"#;
        let cursor = ScanCursor::decode(stored).expect("an older cursor still reads");
        assert_eq!(cursor.frontiers.forward_to, Some(9_000));
        assert_eq!(cursor.frontiers.next_backfill(700, 100), None);
        assert_eq!(ScanCursor::decode(&cursor.encode()), Some(cursor));
    }

    #[test]
    fn the_blocks_a_walk_skipped_are_read_down_to_the_last_ones_it_had() {
        let mut frontiers = Frontiers::default();
        frontiers.apply(Window { from: 901, to: 1_000, frontier: Frontier::Forward });
        for (tip, overlap) in [(1_350, 12), (1_700, 12)] {
            let window = frontiers.next_forward(tip, 100, overlap).expect("a window");
            assert_eq!((window.from, window.to), (tip - 99, tip));
            frontiers.leave_gap(window, overlap);
            frontiers.apply(window);
            assert!(frontiers.has_gap());
            assert!(!frontiers.is_backfill_complete(901));
        }
        assert!(frontiers.is_in_gap(1_500) && !frontiers.is_in_gap(1_300));
        let mut read = Vec::new();
        while let Some(window) = frontiers.next_backfill(901, 100) {
            frontiers.apply(window);
            read.push((window.from, window.to));
        }
        assert_eq!(
            read,
            [
                (1_501, 1_600),
                (1_401, 1_500),
                (1_339, 1_400),
                (1_151, 1_250),
                (1_051, 1_150),
                (989, 1_050)
            ]
        );
        assert!(!frontiers.has_gap());
        assert!(frontiers.is_backfill_complete(901));
    }

    #[test]
    fn a_cursor_round_trips_and_unreadable_formats_are_refused() {
        let cursor = ScanCursor {
            version: Version,
            frontiers: Frontiers {
                forward_to: Some(21_000_000),
                backfill_from: Some(20_999_000),
                older_spans: vec![Span { from: 9, to: 20_000_000 }],
            },
            native_balance: Some(u128::MAX),
            native_nonce: Some(41),
            settled_through: 7,
            is_indexed: true,
            native_since: Some(20_999_990),
            placeholders: vec![Placeholder { from: 1, at: 2, is_incoming: true, wei: u128::MAX }],
            later_tokens: vec![String::from("added")],
            newest: vec![Newest { height: 21_000_000, txid: B256::repeat_byte(1) }],
            judged_txids: BTreeSet::from([B256::repeat_byte(2)]),
            own_income: BTreeSet::from([B256::repeat_byte(3)]),
            counts_coin_once: true,
        };
        assert_eq!(ScanCursor::decode(&cursor.encode()), Some(cursor));
        assert_eq!(ScanCursor::decode(b"not json"), None);
        assert_eq!(ScanCursor::decode(br#"{"version":9}"#), None);
        assert_eq!(ScanCursor::decode(br#"{"version":0}"#), None, "an unstamped blob is refused");
    }

    #[test]
    fn a_cursor_missing_its_judgment_or_checkpoint_is_refused_and_only_the_judgment_may_be_null() {
        let cursor =
            ScanCursor { native_balance: Some(5), native_nonce: Some(0), ..ScanCursor::default() };
        let document: serde_json::Value = serde_json::from_slice(&cursor.encode()).unwrap();
        assert_eq!(ScanCursor::decode(&serde_json::to_vec(&document).unwrap()), Some(cursor));
        for field in ["nativeBalance", "nativeNonce", "settledThrough"] {
            let mut missing = document.clone();
            assert!(missing.as_object_mut().unwrap().remove(field).is_some());
            assert!(
                ScanCursor::decode(&serde_json::to_vec(&missing).unwrap()).is_none(),
                "missing {field}"
            );
        }
        for field in ["nativeBalance", "nativeNonce"] {
            let mut nullable = document.clone();
            nullable[field] = serde_json::Value::Null;
            let decoded = ScanCursor::decode(&serde_json::to_vec(&nullable).unwrap()).unwrap();
            assert_eq!(
                decoded.native_balance,
                if field == "nativeBalance" { None } else { Some(5) }
            );
            assert_eq!(decoded.native_nonce, if field == "nativeNonce" { None } else { Some(0) });
        }
        let mut invalid = document;
        invalid["settledThrough"] = serde_json::Value::Null;
        assert!(ScanCursor::decode(&serde_json::to_vec(&invalid).unwrap()).is_none());
        assert_eq!(
            ScanCursor::decode(&ScanCursor::default().encode()),
            Some(ScanCursor::default())
        );
    }

    fn native(direction: TxDirection, wei: u128, fee_wei: u128, height: u64) -> TxRecord {
        TxRecord::builder(
            AssetId::Native(ETHEREUM.chain),
            1,
            TxId::new(ETHEREUM.chain, format!("0x{height}")),
            direction,
            Amount::from_base_units(wei),
        )
        .fee(Amount::from_base_units(fee_wei))
        .confirmed_at(height, None, height)
        .build()
    }

    #[test]
    fn a_transaction_names_the_placeholder_whose_judgments_bracket_its_block() {
        let owner = Address::repeat_byte(1);
        let mut cursor = ScanCursor::default();
        for (from, at, is_incoming) in [(100, 110, true), (110, 130, true), (130, 140, false)] {
            cursor.remember(Placeholder { from, at, is_incoming, wei: 1_000 });
        }
        let named = |cursor: &mut ScanCursor, mut record: TxRecord| {
            cursor.claim(owner, &mut record);
            record.replaces.map(|txid| txid.value().to_owned())
        };

        let payment = native(TxDirection::Incoming, 1_000, 0, 120);
        assert_eq!(named(&mut cursor, payment.clone()), Some(format!("delta:{owner}:130")));
        assert_eq!(named(&mut cursor, payment), None, "a transaction read again names nothing");
        assert_eq!(named(&mut cursor, native(TxDirection::Incoming, 1_000, 0, 100)), None);
        assert_eq!(named(&mut cursor, native(TxDirection::Incoming, 999, 0, 105)), None);
        assert_eq!(
            named(&mut cursor, native(TxDirection::Outgoing, 990, 10, 140)),
            Some(format!("delta:{owner}:140")),
            "a send took its fee from the balance too"
        );
        assert_eq!(cursor.placeholders.len(), 1);
    }

    #[test]
    fn a_placeholder_recorded_again_replaces_its_earlier_amount_and_the_oldest_go_first() {
        let mut cursor = ScanCursor::default();
        let placeholder = |at, wei| Placeholder { from: 0, at, is_incoming: true, wei };
        cursor.remember(placeholder(5, 1));
        cursor.remember(placeholder(5, 2));
        assert_eq!(cursor.placeholders, [placeholder(5, 2)]);
        for at in 6..6 + MAX_PLACEHOLDERS as u64 {
            cursor.remember(placeholder(at, 1));
        }
        assert_eq!(cursor.placeholders.len(), MAX_PLACEHOLDERS);
        assert_eq!(cursor.placeholders[0].at, 6);
    }

    #[test]
    fn the_window_width_halves_on_a_refusal_and_grows_back_to_the_ceiling() {
        let start = WindowSize::new(&ETHEREUM, &EvmConfig::default());
        assert_eq!(start.blocks(), 1_000);
        assert!(!start.is_at_floor());

        let shrunk = start.shrink();
        assert_eq!(shrunk.blocks(), 500);
        assert_eq!(shrunk.grow().blocks(), 1_000);
        assert_eq!(start.grow().blocks(), 1_000, "the ceiling holds");

        let mut narrow = start;
        for _ in 0..10 {
            narrow = narrow.shrink();
        }
        assert_eq!(narrow.blocks(), 32, "the floor holds");
        assert!(narrow.is_at_floor());
        assert_eq!(narrow.shrink().blocks(), 32);
    }

    #[test]
    fn bug_a_self_transfer_names_the_placeholder_its_fee_left() {
        let owner = Address::repeat_byte(1);
        let mut cursor = ScanCursor::default();
        cursor.remember(Placeholder { from: 100, at: 110, is_incoming: false, wei: 10 });
        let mut to_self = native(TxDirection::SelfTransfer, 1_000, 10, 105);
        cursor.claim(owner, &mut to_self);
        assert!(
            to_self.replaces.is_some(),
            "the coin came straight back, so the fee is all that left the balance"
        );
    }

    /// A transfer that shows up `late` blocks after its own, as one a reorganization moved does.
    #[derive(Debug, Clone, Copy)]
    struct Transfer {
        height: u64,
        shown_at: u64,
    }

    /// One pass over the logs, the way `sync::logs` walks them.
    #[derive(Debug, Clone)]
    struct Pass {
        new_blocks: u64,
        /// By how far below the tip it is, and how late it shows up.
        transfers: Vec<(u64, u64)>,
        window: u64,
        backfills: usize,
        /// How far the node that answers is behind the tip.
        lag: u64,
        does_newest_fail: bool,
        /// A tip no chain ever had, which the next pass forgets.
        has_wrong_tip: bool,
    }

    const OVERLAP: u64 = 12;
    const FLOOR: u64 = 1_000;

    fn passes() -> impl Strategy<Value = Vec<Pass>> {
        let pass = (1..5_000u64, 32..1_000u64).prop_flat_map(|(new_blocks, window)| {
            let below = prop_oneof![0..new_blocks, 0..new_blocks.min(OVERLAP)];
            (
                prop::collection::vec((below, 0..OVERLAP), 0..8),
                0..5usize,
                prop_oneof![3 => Just(0), 1 => 0..window],
                prop::bool::weighted(0.2),
                prop::bool::weighted(0.1),
            )
                .prop_map(
                    move |(transfers, backfills, lag, does_newest_fail, has_wrong_tip)| Pass {
                        new_blocks,
                        transfers,
                        window,
                        backfills,
                        lag,
                        does_newest_fail,
                        has_wrong_tip,
                    },
                )
        });
        prop::collection::vec(pass, 1..12)
    }

    /// Returns the ranges it read, each up to the block its node had.
    fn run(frontiers: &mut Frontiers, pass: &Pass, tip: u64) -> Vec<(u64, u64)> {
        let mut read = Vec::new();
        if !pass.does_newest_fail
            && let Some(window) = frontiers.next_forward(tip, pass.window, OVERLAP)
        {
            // A node that lacks the window's first block isn't asked.
            let reached = tip.saturating_sub(pass.lag).max(window.from);
            let to = frontiers.forward_to.map_or(reached, |done| done.max(reached));
            frontiers.leave_gap(window, OVERLAP);
            frontiers.apply(Window { to, ..window });
            read.push((window.from, reached));
        }
        for _ in 0..pass.backfills {
            let Some(window) = frontiers.next_backfill(FLOOR, pass.window) else { break };
            frontiers.apply(window);
            read.push((window.from, window.to));
        }
        read
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            rng_seed: RngSeed::Fixed(PROPERTY_SEED),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_log_walk_over_any_history_reads_every_transfer(passes in passes()) {
            let mut cursor = ScanCursor::default();
            // The oldest token is far more than a window old on every network.
            let mut tip = FLOOR + 1_000;
            let mut unread: Vec<Transfer> = Vec::new();
            for pass in &passes {
                tip += pass.new_blocks;
                unread.extend(pass.transfers.iter().map(|&(below, late)| {
                    let height = tip - below;
                    Transfer { height, shown_at: height + late }
                }));
                let mut read = Vec::new();
                if pass.has_wrong_tip {
                    read.extend(run(&mut cursor.frontiers, pass, tip + 100_000_000));
                }
                cursor.forget_beyond(tip);
                read.extend(run(&mut cursor.frontiers, pass, tip));
                for (from, to) in read {
                    unread.retain(|transfer| {
                        !(from..=to).contains(&transfer.height) || transfer.shown_at > tip
                    });
                }
            }

            let honest = Pass {
                new_blocks: OVERLAP,
                transfers: Vec::new(),
                window: 1_000,
                backfills: 4,
                lag: 0,
                does_newest_fail: false,
                has_wrong_tip: false,
            };
            let most_passes = 2 + (tip - FLOOR) / 1_000;
            for _ in 0..most_passes {
                tip += honest.new_blocks;
                for (from, to) in run(&mut cursor.frontiers, &honest, tip) {
                    unread.retain(|transfer| !(from..=to).contains(&transfer.height));
                }
            }
            prop_assert!(cursor.frontiers.is_backfill_complete(FLOOR), "{:?}", cursor.frontiers);
            prop_assert!(!cursor.frontiers.has_gap(), "{:?}", cursor.frontiers);
            prop_assert!(unread.is_empty(), "{:?} never read", unread);
        }
    }
}
