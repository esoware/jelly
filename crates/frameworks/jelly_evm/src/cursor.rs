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
        let ceiling = if params.log_window_blocks == 0 { 1 } else { params.log_window_blocks };
        let floor =
            if config.min_log_window_blocks == 0 { 1 } else { config.min_log_window_blocks };
        let floor = if floor > ceiling { ceiling } else { floor };
        Self { blocks: ceiling, floor, ceiling }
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

/// A transaction read so close to the tip that a reorganization can still remove it. Field names
/// are a disk format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Newest {
    pub(crate) height: u64,
    pub(crate) txid: B256,
}

/// Keeps the last judged native balance and nonce, so a later pass can tell an
/// unexplained native change from a cold start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ScanCursor {
    pub(crate) forward_to: Option<u64>,
    pub(crate) backfill_from: Option<u64>,
    pub(crate) native_balance: Option<u128>,
    /// Read with `native_balance`, so it says which of the address's own sends that
    /// balance reflects.
    pub(crate) native_nonce: Option<u64>,
    pub(crate) settled_through: u64,
    /// The history service, not a log walk, read up to `forward_to`. Logs leave out native
    /// transfers.
    pub(crate) is_indexed: bool,
    /// A pass found the address empty with nothing sent, so the backfill has nothing to find,
    /// short of tokens that a relayer moved out.
    pub(crate) has_been_unused: bool,
    /// No higher than the block `native_balance` was first judged at.
    pub(crate) native_since: Option<u64>,
    /// Oldest first, and only those no transaction has named yet.
    pub(crate) placeholders: Vec<Placeholder>,
    /// Asset keys of the tokens the user added whose transfers the frontiers cover. A key names
    /// the scale, and a token added again at another one is a new asset with no records.
    pub(crate) custom_tokens: Vec<String>,
    /// In height order.
    pub(crate) newest: Vec<Newest>,
    /// Native transactions `native_balance` already counts that the next indexed read lists again.
    pub(crate) judged_txids: BTreeSet<B256>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wire {
    version: u8,
    forward_to: Option<u64>,
    backfill_from: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    native_balance: Option<u128>,
    #[serde(deserialize_with = "Option::deserialize")]
    native_nonce: Option<u64>,
    settled_through: u64,
    /// A cursor without it may have stepped over a transfer listed late, so it reads the whole
    /// history again.
    #[serde(rename = "indexed", default)]
    is_indexed: bool,
    #[serde(rename = "unused", default)]
    has_been_unused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    placeholders: Vec<Placeholder>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    custom_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    newest: Vec<Newest>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    judged_txids: BTreeSet<B256>,
}

impl ScanCursor {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let wire = Wire {
            version: VERSION,
            forward_to: self.forward_to,
            backfill_from: self.backfill_from,
            native_balance: self.native_balance,
            native_nonce: self.native_nonce,
            settled_through: self.settled_through,
            is_indexed: self.is_indexed,
            has_been_unused: self.has_been_unused,
            native_since: self.native_since,
            placeholders: self.placeholders.clone(),
            custom_tokens: self.custom_tokens.clone(),
            newest: self.newest.clone(),
            judged_txids: self.judged_txids.clone(),
        };
        serde_json::to_vec(&wire).expect("a scan cursor is json")
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let wire: Wire = serde_json::from_slice(bytes).ok()?;
        if wire.version != VERSION {
            return None;
        }
        Some(Self {
            forward_to: wire.forward_to,
            backfill_from: wire.backfill_from,
            native_balance: wire.native_balance,
            native_nonce: wire.native_nonce,
            settled_through: wire.settled_through,
            is_indexed: wire.is_indexed,
            has_been_unused: wire.has_been_unused,
            native_since: wire.native_since,
            placeholders: wire.placeholders,
            custom_tokens: wire.custom_tokens,
            newest: wire.newest,
            judged_txids: wire.judged_txids,
        })
    }

    /// Reads the whole history again when `custom_tokens` holds one its earlier reads passed
    /// over. The judged balance stays, since only native coin is judged.
    ///
    /// A removed token took the owner's calls to it out of the native rows, and only the history
    /// service lists those, so a log walk doesn't start over.
    pub(crate) fn cover(&mut self, custom_tokens: &[String]) {
        if custom_tokens.iter().any(|token| !self.custom_tokens.contains(token)) {
            self.forward_to = None;
            self.backfill_from = None;
            self.is_indexed = false;
            self.has_been_unused = false;
        } else if custom_tokens.len() < self.custom_tokens.len() {
            self.is_indexed = false;
        }
        self.custom_tokens = custom_tokens.to_vec();
    }

    /// Forgets a frontier above `highest`, where one wrong height can have put it. No read would
    /// move it until the chain gets that far.
    pub(crate) fn forget_beyond(&mut self, highest: u64) {
        self.forward_to = self.forward_to.filter(|to| *to <= highest);
        self.backfill_from = self.backfill_from.filter(|from| *from <= highest);
    }

    /// The first height from `judged_at` up that names no placeholder yet, because a block can land
    /// between a balance read and the height read after it.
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
        let Some(height) = record.height else { return };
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

    pub(crate) fn next_forward(&self, tip: u64, window: u64, overlap: u64) -> Option<Window> {
        let window = window.max(1);
        match self.forward_to {
            None => Some(Window {
                from: tip.saturating_sub(window - 1),
                to: tip,
                frontier: Frontier::Forward,
            }),
            Some(done) if done >= tip => None,
            Some(done) => {
                let from = (done + 1).saturating_sub(overlap.min(window - 1));
                let to = tip.min(from.saturating_add(window - 1));
                Some(Window { from, to, frontier: Frontier::Forward })
            }
        }
    }

    pub(crate) fn next_backfill(&self, floor: u64, window: u64) -> Option<Window> {
        let window = window.max(1);
        let start = self.backfill_from?;
        if start <= floor {
            return None;
        }
        let to = start - 1;
        let from = to.saturating_sub(window - 1).max(floor);
        Some(Window { from, to, frontier: Frontier::Backfill })
    }

    pub(crate) fn apply(&mut self, window: Window) {
        if window.frontier == Frontier::Forward {
            self.forward_to = Some(window.to);
        }
        self.backfill_from =
            Some(self.backfill_from.map_or(window.from, |low| low.min(window.from)));
    }

    /// A group cursor carries no balance, so copying it whole would erase this
    /// address's native balance.
    pub(crate) const fn take_frontiers(&mut self, other: &Self) {
        self.is_indexed = false;
        self.forward_to = other.forward_to;
        self.backfill_from = other.backfill_from;
    }

    pub(crate) const fn is_backfill_complete(&self, floor: u64) -> bool {
        match self.backfill_from {
            Some(from) => from <= floor,
            None => false,
        }
    }

    /// How far the history service has already read the whole history.
    pub(crate) fn indexed_to(&self) -> Option<u64> {
        self.forward_to.filter(|_| self.is_indexed && self.is_backfill_complete(HISTORY_FLOOR))
    }

    pub(crate) fn history_from(&self, overlap: u64) -> u64 {
        self.indexed_to().map_or(HISTORY_FLOOR, |to| to.saturating_sub(overlap))
    }
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use jelly_core::TxId;

    use super::*;
    use crate::fixtures::ETHEREUM;

    fn indexed(cursor: &mut ScanCursor, from: u64, to: u64) {
        cursor.is_indexed = true;
        cursor.apply(Window { from, to, frontier: Frontier::Forward });
    }

    #[test]
    fn a_cold_cursor_starts_one_window_below_the_tip() {
        let cursor = ScanCursor::default();
        let window = cursor.next_forward(1_000, 100, 0).expect("a first window");
        assert_eq!((window.from, window.to, window.blocks()), (901, 1_000, 100));
        assert_eq!(window.frontier, Frontier::Forward);
        assert_eq!(cursor.next_backfill(0, 100), None, "the backfill needs a starting point");
    }

    #[test]
    fn forward_windows_advance_and_stop_at_the_tip_without_moving_the_floor() {
        let mut cursor = ScanCursor::default();
        let first = cursor.next_forward(1_000, 100, 0).expect("a window");
        cursor.apply(first);
        assert_eq!(cursor.forward_to, Some(1_000));
        assert_eq!(cursor.backfill_from, Some(901));
        assert_eq!(cursor.next_forward(1_000, 100, 0), None);

        let next = cursor.next_forward(1_150, 100, 0).expect("a window");
        assert_eq!((next.from, next.to), (1_001, 1_100));
        cursor.apply(next);
        let last = cursor.next_forward(1_150, 100, 0).expect("a window");
        assert_eq!((last.from, last.to), (1_101, 1_150));
        cursor.apply(last);
        assert_eq!(cursor.next_forward(1_150, 100, 0), None);
        assert_eq!(cursor.backfill_from, Some(901), "walking forward never moves the floor");
    }

    #[test]
    fn the_backfill_walks_down_and_clamps_at_the_floor() {
        let mut cursor = ScanCursor::default();
        cursor.apply(cursor.next_forward(1_000, 100, 0).expect("a window"));

        for expected in [(801, 900), (701, 800), (700, 700)] {
            let window = cursor.next_backfill(700, 100).expect("a window");
            assert_eq!((window.from, window.to), expected);
            assert_eq!(window.frontier, Frontier::Backfill);
            cursor.apply(window);
        }
        assert_eq!(cursor.next_backfill(700, 100), None);
        assert!(cursor.is_backfill_complete(700));
        assert_eq!(cursor.forward_to, Some(1_000), "the backfill never moves the tip frontier");
    }

    #[test]
    fn a_tip_at_the_floor_leaves_nothing_to_scan() {
        let mut cursor = ScanCursor::default();
        cursor.apply(Window { from: 700, to: 700, frontier: Frontier::Forward });
        assert!(cursor.is_backfill_complete(700));
    }

    #[test]
    fn the_tip_ward_walk_re_reads_the_frontier_the_last_pass_left() {
        let mut cursor = ScanCursor::default();
        cursor.apply(cursor.next_forward(1_000, 100, 0).expect("a window"));
        assert_eq!(cursor.forward_to, Some(1_000));

        let next = cursor.next_forward(1_050, 100, 12).expect("a window");
        assert_eq!((next.from, next.to), (989, 1_050), "twelve blocks back, same upper edge");
        assert_eq!(cursor.next_forward(1_050, 100, 12).expect("a window").to, 1_050);

        cursor.apply(next);
        assert_eq!(cursor.next_forward(1_050, 100, 12), None);
        assert_eq!(cursor.backfill_from, Some(901), "walking forward never moves the floor");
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
        assert_eq!((cursor.forward_to, cursor.backfill_from), (None, None), "logs start over too");
        assert_eq!(cursor.native_balance, Some(5), "a judged balance is no token's");

        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        cursor.cover(from_ref(&first));
        assert_eq!(cursor.history_from(12), HISTORY_FLOOR);
        assert_eq!(cursor.forward_to, Some(18_000_010), "logs list no calls to it");
        cursor.cover(&[first, second]);
        assert_eq!(cursor.forward_to, None, "it missed what happened while it was gone");
    }

    #[test]
    fn a_frontier_past_the_chain_is_forgotten_and_the_backfill_goes_on() {
        let mut cursor = ScanCursor::default();
        cursor.apply(Window { from: 700, to: 9_000, frontier: Frontier::Forward });
        cursor.forget_beyond(9_000);
        assert_eq!(cursor.forward_to, Some(9_000));

        cursor.forget_beyond(1_000);
        let window = cursor.next_forward(1_000, 100, 12).expect("the newest blocks are read again");
        assert_eq!((window.from, window.to), (901, 1_000));
        cursor.apply(window);
        assert_eq!((cursor.forward_to, cursor.backfill_from), (Some(1_000), Some(700)));

        let mut unread = ScanCursor::default();
        unread.apply(Window { from: 8_901, to: 9_000, frontier: Frontier::Forward });
        unread.forget_beyond(1_000);
        assert_eq!((unread.forward_to, unread.backfill_from), (None, None));
    }

    #[test]
    fn a_window_of_zero_blocks_still_makes_progress() {
        let cursor = ScanCursor::default();
        let window = cursor.next_forward(10, 0, 0).expect("a window");
        assert_eq!((window.from, window.to), (10, 10), "a zero width is read as one block");
        assert_eq!(window.blocks(), 1);
    }

    #[test]
    fn a_truncated_indexer_read_resumes_where_it_stopped_rather_than_at_the_floor() {
        let mut cursor = ScanCursor::default();
        assert_eq!(cursor.history_from(0), HISTORY_FLOOR, "a cold cursor reads the whole history");

        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        assert_eq!(cursor.forward_to, Some(18_000_010));
        assert_eq!(
            cursor.backfill_from,
            Some(HISTORY_FLOOR),
            "everything below what it read is covered"
        );
        assert!(cursor.is_backfill_complete(HISTORY_FLOOR));
        assert_eq!(
            cursor.history_from(0),
            18_000_010,
            "the next read continues instead of repeating ten thousand rows"
        );

        indexed(&mut cursor, 18_000_010, 18_000_100);
        assert_eq!(cursor.history_from(0), 18_000_100);
        assert_eq!(
            cursor.backfill_from,
            Some(HISTORY_FLOOR),
            "reading forward never lifts the floor"
        );
    }

    #[test]
    fn an_indexer_reads_from_the_floor_while_only_the_tip_has_been_scanned() {
        let mut cursor = ScanCursor::default();
        cursor.apply(Window { from: 18_000_000, to: 18_000_100, frontier: Frontier::Forward });
        assert_eq!(
            cursor.history_from(0),
            HISTORY_FLOOR,
            "a log walk that only touched the tip has not covered the history"
        );
    }

    #[test]
    fn history_a_log_walk_covered_is_read_again_from_the_floor() {
        let mut cursor = ScanCursor::default();
        indexed(&mut cursor, HISTORY_FLOOR, 18_000_010);
        let walked = ScanCursor { forward_to: Some(18_000_100), ..cursor.clone() };
        cursor.take_frontiers(&walked);
        assert!(cursor.is_backfill_complete(HISTORY_FLOOR));
        assert_eq!(cursor.history_from(12), HISTORY_FLOOR, "logs name no native transfer");
    }

    #[test]
    fn a_cursor_from_before_the_marks_decodes_as_unmarked() {
        let stored = br#"{"version":1,"forwardTo":9,"backfillFrom":0,"nativeBalance":5,"nativeNonce":0,"settledThrough":0}"#;
        let cursor = ScanCursor::decode(stored).expect("an older cursor still reads");
        assert_eq!(cursor.forward_to, Some(9));
        assert!(!cursor.is_indexed);
        assert!(!cursor.has_been_unused);
    }

    #[test]
    fn a_cursor_round_trips_and_unreadable_formats_are_refused() {
        let cursor = ScanCursor {
            forward_to: Some(21_000_000),
            backfill_from: Some(20_999_000),
            native_balance: Some(u128::MAX),
            native_nonce: Some(41),
            settled_through: 7,
            is_indexed: true,
            has_been_unused: true,
            native_since: Some(20_999_990),
            placeholders: vec![Placeholder { from: 1, at: 2, is_incoming: true, wei: u128::MAX }],
            custom_tokens: vec![String::from("added")],
            newest: vec![Newest { height: 21_000_000, txid: B256::repeat_byte(1) }],
            judged_txids: BTreeSet::from([B256::repeat_byte(2)]),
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
    fn the_window_bounds_are_ordered_whatever_the_configuration_says() {
        let config = EvmConfig::default();
        let shipped = WindowSize::new(&ETHEREUM, &config);
        assert_eq!((shipped.floor, shipped.ceiling), (32, 1_000));

        let narrow = EvmParams { log_window_blocks: 10, ..ETHEREUM };
        let high_floor = EvmConfig { min_log_window_blocks: 500, ..EvmConfig::default() };
        let inverted = WindowSize::new(&narrow, &high_floor);
        assert_eq!(
            (inverted.floor, inverted.ceiling),
            (10, 10),
            "a floor above the ceiling is the ceiling"
        );

        let zero = EvmParams { log_window_blocks: 0, ..ETHEREUM };
        let no_floor = EvmConfig { min_log_window_blocks: 0, ..EvmConfig::default() };
        let zeroed = WindowSize::new(&zero, &no_floor);
        assert_eq!((zeroed.floor, zeroed.ceiling), (1, 1), "a window of no blocks is one block");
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
}
