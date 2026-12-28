//! A forward walk reads new signatures and a backfill reads old ones. Each phase gets the
//! full page budget, so a one-page forward check can't starve the backfill.
//!
//! A cursor moves only past rows that became records, and `newest` moves only once the
//! forward walk catches up, so no gap opens between passes.
//!
//! Most public nodes keep a few days of ledger and list an older signature as if it never
//! happened. A short page ends a phase only if the node's ledger covers what the phase had left,
//! and otherwise the backfill takes the rest to an archive node. It also takes over from a listed
//! row whose transaction no node serves. The forward walk never waits on an archive node, so new
//! history shows up even while none answers.

use std::collections::HashSet;
use std::mem;

use serde::{Deserialize, Serialize};

use crate::client::Source;
use crate::config::SolanaConfig;
use crate::rpc::SignatureRow;

/// Stored in the scan cursor, so the field names are a disk format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredMarker")]
pub(crate) struct Marker {
    pub(crate) signature: String,
    /// A node that hasn't come as far as this lists neither the signature nor anything new.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) slot: Option<u64>,
}

/// 0.5.0 stored the signature alone.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredMarker {
    Signature(String),
    Whole { signature: String, slot: Option<u64> },
}

impl From<StoredMarker> for Marker {
    fn from(stored: StoredMarker) -> Self {
        match stored {
            StoredMarker::Signature(signature) => Self { signature, slot: None },
            StoredMarker::Whole { signature, slot } => Self { signature, slot },
        }
    }
}

impl Marker {
    fn of(row: &SignatureRow) -> Self {
        Self { signature: row.signature.clone(), slot: Some(row.slot) }
    }

    /// Two nodes can list one slot in another order, so a row beside the marker counts as new.
    fn is_reached_by(&self, row: &SignatureRow) -> bool {
        row.signature == self.signature || self.slot.is_some_and(|slot| row.slot < slot)
    }

    /// A slot past the tip came from a wrong node, and would hide everything new.
    fn at_tip(mut self, tip_slot: u64) -> Self {
        self.slot = self.slot.filter(|slot| *slot <= tip_slot);
        self
    }
}

/// Stored in the scan cursor, so the field names are a disk format.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignatureCursor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) newest: Option<Marker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) forward_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) forward_newest: Option<Marker>,
    /// The tip the forward walk in progress began at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) forward_tip_slot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backfill_before: Option<String>,
    /// Where a backfill over a gap stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backfill_until: Option<Marker>,
    /// The walks have read everything newer than `newest` up to this slot. It moves in steps, so
    /// a quiet address writes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) through_slot: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) should_ask_archive: bool,
    #[serde(rename = "backfillComplete")]
    pub(crate) is_backfill_complete: bool,
    /// A backfill that a gap interrupted. It goes on once the gap is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) interrupted: Option<Interrupted>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Interrupted {
    pub(crate) before: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) until: Option<Marker>,
}

impl SignatureCursor {
    const fn is_forward_in_progress(&self) -> bool {
        self.forward_before.is_some()
    }

    pub(crate) const fn is_complete(&self) -> bool {
        self.is_backfill_complete && !self.is_forward_in_progress()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageRequest {
    pub(crate) limit: u32,
    pub(crate) before: Option<String>,
    pub(crate) until: Option<Marker>,
    pub(crate) source: Source,
}

#[derive(Debug, Clone)]
pub(crate) struct SignaturePage {
    /// Cut off at the request's `until`.
    rows: Vec<SignatureRow>,
    end: PageEnd,
}

impl SignaturePage {
    pub(crate) fn new(
        mut rows: Vec<SignatureRow>,
        request: &PageRequest,
        first_slot: Option<u64>,
    ) -> Self {
        let stop = request
            .until
            .as_ref()
            .and_then(|until| rows.iter().position(|row| until.is_reached_by(row)));
        if let Some(stop) = stop {
            rows.truncate(stop);
        }
        let end = PageEnd {
            row_count: rows.len(),
            has_reached_until: stop.is_some(),
            first_slot,
            limit: request.limit,
            is_anchor_false: false,
        };
        Self { rows, end }
    }

    /// From an archive with the whole ledger, which doesn't know the request's `before`.
    pub(crate) fn below_false_anchor(request: &PageRequest) -> Self {
        let mut page = Self::new(Vec::new(), request, Some(0));
        page.end.is_anchor_false = true;
        page
    }

    pub(crate) const fn has_false_anchor(&self) -> bool {
        self.end.is_anchor_false
    }

    /// From a node whose ledger doesn't hold the request's `before`, and so nothing below it.
    pub(crate) fn unanchored(request: &PageRequest) -> Self {
        Self::new(Vec::new(), request, Some(u64::MAX))
    }
}

/// What a page says besides its rows.
#[derive(Debug, Clone, Copy)]
struct PageEnd {
    row_count: usize,
    has_reached_until: bool,
    /// The oldest slot the node that answered still has, if it said.
    first_slot: Option<u64>,
    /// The request's, which can be below the walk's page size.
    limit: u32,
    /// The request's `before` is no transaction, so an earlier page made it up.
    is_anchor_false: bool,
}

/// Allows for a node behind the one that reported the tip.
pub(crate) const TIP_LAG_SLOTS: u64 = 1_500;

/// Far less than any public node's ledger.
const THROUGH_STEP_SLOTS: u64 = 50_000;

/// Taken as the ledger of a node that doesn't report its first slot. It still spans how far
/// `through_slot` trails the tip while passes run.
const UNREPORTED_LEDGER_SLOTS: u64 = THROUGH_STEP_SLOTS + 2 * TIP_LAG_SLOTS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Forward,
    Backfill,
    Done,
}

#[derive(Debug, Clone)]
struct Position {
    cursor: SignatureCursor,
    phase: Phase,
    before: Option<String>,
    pending_newest: Option<Marker>,
    tip_slot: u64,
}

impl Position {
    fn new(cursor: SignatureCursor, tip_slot: u64) -> Self {
        let (phase, before) = if cursor.through_slot.is_some() {
            (Phase::Forward, cursor.forward_before.clone())
        } else {
            (Phase::Backfill, cursor.backfill_before.clone())
        };
        let pending_newest = cursor.forward_newest.clone();
        Self { cursor, phase, before, pending_newest, tip_slot }
    }

    fn source(&self) -> Source {
        if self.phase == Phase::Backfill && self.cursor.should_ask_archive {
            Source::Archive
        } else {
            Source::Any
        }
    }

    fn request(&self, limit: u32) -> Option<PageRequest> {
        let until = match self.phase {
            Phase::Done => return None,
            Phase::Forward => self.cursor.newest.clone(),
            Phase::Backfill => self.cursor.backfill_until.clone(),
        };
        let until = until.map(|until| until.at_tip(self.tip_slot));
        Some(PageRequest { limit, before: self.before.clone(), until, source: self.source() })
    }

    /// A slot past the tip came from a wrong one, so it says nothing about what was read.
    fn through_slot(&self) -> Option<u64> {
        self.cursor.through_slot.filter(|through| *through <= self.tip_slot)
    }

    fn mark_through(&mut self, tip_slot: u64) {
        let reached = tip_slot.saturating_sub(TIP_LAG_SLOTS);
        if self
            .through_slot()
            .is_none_or(|through| reached.saturating_sub(through) >= THROUGH_STEP_SLOTS)
        {
            self.cursor.through_slot = Some(reached);
        }
    }

    fn advance(&mut self, rows: &[SignatureRow]) {
        let newest = rows.first().map(Marker::of);
        match self.phase {
            Phase::Done => return,
            Phase::Forward => {
                if self.pending_newest.is_none() {
                    self.pending_newest = newest;
                }
            }
            Phase::Backfill => {
                // Only the first backfill page of the first pass starts at the tip,
                // so only it may set `newest`.
                if self.before.is_none() && self.cursor.newest.is_none() {
                    self.cursor.newest = newest;
                    self.mark_through(self.tip_slot);
                }
            }
        }
        if let Some(oldest) = rows.last() {
            self.before = Some(oldest.signature.clone());
        }
    }

    /// Pass only whole pages, since a page the caller cut short still has rows below it.
    ///
    /// A short page with rows proves nothing, since a node can list fewer than it was asked for. The
    /// empty one after it does.
    fn end_phase_if_short(&mut self, end: PageEnd) -> bool {
        if end.is_anchor_false {
            // Nothing says how much of what is above it was read.
            self.before = None;
            self.cursor.should_ask_archive = false;
            return true;
        }
        if end.row_count >= end.limit as usize {
            return false;
        }
        let can_have_more = end.row_count > 0 && !end.has_reached_until;
        match self.phase {
            Phase::Forward => {
                let first_slot = end
                    .first_slot
                    .unwrap_or_else(|| self.tip_slot.saturating_sub(UNREPORTED_LEDGER_SLOTS));
                let is_covered = end.has_reached_until
                    || self.through_slot().is_some_and(|through| first_slot <= through);
                if is_covered && can_have_more {
                    return false;
                }
                self.end_forward(is_covered);
                true
            }
            Phase::Backfill => {
                if !end.has_reached_until && end.first_slot != Some(0) {
                    self.cursor.should_ask_archive = true;
                } else if can_have_more {
                    return false;
                } else if let Some(Interrupted { before, until }) = self.cursor.interrupted.take() {
                    self.before = Some(before);
                    self.cursor.backfill_until = until;
                    self.cursor.should_ask_archive = false;
                } else {
                    self.cursor.is_backfill_complete = true;
                    self.cursor.backfill_until = None;
                    self.cursor.should_ask_archive = false;
                    self.phase = Phase::Done;
                }
                true
            }
            Phase::Done => false,
        }
    }

    /// Unless `is_covered`, a backfill reads what this walk had left from an archive node, ahead
    /// of any backfill still under way.
    fn end_forward(&mut self, is_covered: bool) {
        if !is_covered {
            let cursor = &mut self.cursor;
            if cursor.is_backfill_complete {
                cursor.backfill_until.clone_from(&cursor.newest);
            } else if cursor.interrupted.is_none()
                && let Some(before) = cursor.backfill_before.take()
            {
                let until = mem::replace(&mut cursor.backfill_until, cursor.newest.clone());
                cursor.interrupted = Some(Interrupted { before, until });
            }
            cursor.backfill_before = self.before.take();
            cursor.is_backfill_complete = false;
            cursor.should_ask_archive = true;
            cursor.through_slot = None;
        }
        let began_at = self.cursor.forward_tip_slot.unwrap_or(self.tip_slot);
        self.mark_through(began_at);
        if let Some(found) = self.pending_newest.take() {
            self.cursor.newest = Some(found);
        }
        self.cursor.forward_before = None;
        self.cursor.forward_newest = None;
        self.cursor.forward_tip_slot = None;
        self.phase = if self.cursor.is_backfill_complete { Phase::Done } else { Phase::Backfill };
        self.before = self.cursor.backfill_before.clone();
    }

    /// `unserved` is the next row down. A backfill already waits for its rows.
    fn leave_to_archive(&mut self, unserved: &SignatureRow) {
        if self.phase == Phase::Forward {
            self.pending_newest.get_or_insert_with(|| Marker::of(unserved));
            self.end_forward(false);
        }
    }

    fn into_cursor(mut self) -> SignatureCursor {
        match self.phase {
            Phase::Forward => {
                if !self.cursor.is_forward_in_progress() {
                    self.cursor.forward_tip_slot = self.before.is_some().then_some(self.tip_slot);
                }
                self.cursor.forward_before = self.before;
                self.cursor.forward_newest = self.pending_newest;
            }
            Phase::Backfill => {
                self.cursor.backfill_before = self.before;
            }
            Phase::Done => {}
        }
        self.cursor
    }
}

/// A state machine rather than a loop, so a caller advances every walk one page per
/// batched round trip.
#[derive(Debug, Clone)]
pub(crate) struct Walk {
    start: SignatureCursor,
    position: Position,
    pages: u32,
    limit: u32,
    budget: u32,
    found: Vec<SignatureRow>,
    archived: HashSet<String>,
    page_ends: Vec<PageEnd>,
}

impl Walk {
    pub(crate) fn new(cursor: SignatureCursor, config: &SolanaConfig, tip_slot: u64) -> Self {
        Self {
            start: cursor.clone(),
            position: Position::new(cursor, tip_slot),
            pages: 0,
            limit: config.signature_page_size,
            budget: config.page_budget,
            found: Vec::new(),
            archived: HashSet::new(),
            page_ends: Vec::new(),
        }
    }

    pub(crate) fn next_page(&self) -> Option<PageRequest> {
        if self.pages >= self.budget {
            return None;
        }
        self.position.request(self.limit)
    }

    pub(crate) fn accept(&mut self, page: SignaturePage) {
        let SignaturePage { rows, end } = page;
        if self.position.source() == Source::Archive {
            self.archived.extend(rows.iter().map(|row| row.signature.clone()));
        }
        self.pages += 1;
        self.position.advance(&rows);
        if self.position.end_phase_if_short(end) {
            self.pages = 0;
        }
        self.page_ends.push(end);
        self.found.extend(rows);
    }

    pub(crate) const fn has_looked(&self) -> bool {
        !self.page_ends.is_empty()
    }

    pub(crate) fn is_archived(&self, signature: &str) -> bool {
        self.archived.contains(signature)
    }

    pub(crate) fn has_row(&self, signature: &str) -> bool {
        self.found.iter().any(|row| row.signature == signature)
    }

    /// One signature can appear in two walks, so the caller deduplicates across them.
    pub(crate) fn rows(&self) -> &[SignatureRow] {
        &self.found
    }

    /// Replays the pages over only the first `recorded` rows, so a pass cut short resumes
    /// below the last one recorded.
    ///
    /// `is_next_unserved` says no node served the transaction of the row after them.
    pub(crate) fn finish(self, recorded: usize, is_next_unserved: bool) -> SignatureCursor {
        let mut position = Position::new(self.start, self.position.tip_slot);
        let mut rest = self.found.as_slice();
        let mut left = recorded;
        for end in self.page_ends {
            let (page, after) = rest.split_at(end.row_count);
            if left < end.row_count {
                if left > 0 {
                    position.advance(&page[..left]);
                }
                if is_next_unserved {
                    position.leave_to_archive(&page[left]);
                }
                break;
            }
            position.advance(page);
            position.end_phase_if_short(end);
            left -= end.row_count;
            rest = after;
        }
        position.into_cursor()
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Reverse;

    use proptest::prelude::*;
    use proptest::test_runner::RngSeed;

    use super::*;
    use crate::fixtures::marker;

    const TIP: u64 = 10_000_000;
    const PROPERTY_SEED: u64 = 20_261_021;

    impl SignatureCursor {
        fn newest_signature(&self) -> Option<&str> {
            self.newest.as_ref().map(|marker| marker.signature.as_str())
        }
    }

    struct Ledger {
        rows: Vec<SignatureRow>,
        /// How many of the newest rows a pruned node still has, and from which slot.
        pruned: Option<(usize, u64)>,
        is_first_slot_hidden: bool,
    }

    impl Ledger {
        fn new(count: usize) -> Self {
            let rows = (0..count)
                .map(|i| SignatureRow { signature: format!("sig{i:05}"), slot: 0 })
                .collect();
            Self { rows, pruned: None, is_first_slot_hidden: false }
        }

        fn prepend(&mut self, count: usize) {
            let mut fresh: Vec<SignatureRow> = (0..count)
                .map(|i| SignatureRow { signature: format!("new{i:05}"), slot: 0 })
                .collect();
            fresh.append(&mut self.rows);
            self.rows = fresh;
        }

        fn page(&self, request: &PageRequest) -> SignaturePage {
            let pruned = self.pruned.filter(|_| request.source == Source::Any);
            let (kept, first_slot) = pruned.unwrap_or((self.rows.len(), 0));
            let start = request.before.as_deref().map_or(0, |marker| {
                let at = self.rows.iter().position(|row| row.signature == marker);
                at.expect("the anchor is in the ledger") + 1
            });
            let rows = self.rows[..kept]
                .iter()
                .skip(start)
                .take(request.limit as usize)
                .cloned()
                .collect();
            let is_hidden = self.is_first_slot_hidden && request.source == Source::Any;
            SignaturePage::new(rows, request, (!is_hidden).then_some(first_slot))
        }
    }

    fn config() -> SolanaConfig {
        SolanaConfig { signature_page_size: 4, page_budget: 2, ..SolanaConfig::default() }
    }

    fn pass(
        ledger: &Ledger,
        cursor: SignatureCursor,
        config: &SolanaConfig,
    ) -> (SignatureCursor, Vec<String>, u32) {
        pass_at(ledger, cursor, config, TIP)
    }

    fn pass_at(
        ledger: &Ledger,
        cursor: SignatureCursor,
        config: &SolanaConfig,
        tip_slot: u64,
    ) -> (SignatureCursor, Vec<String>, u32) {
        let mut walk = Walk::new(cursor, config, tip_slot);
        let mut pages = 0;
        while let Some(request) = walk.next_page() {
            walk.accept(ledger.page(&request));
            pages += 1;
        }
        let found: Vec<String> = walk.rows().iter().map(|row| row.signature.clone()).collect();
        (walk.finish(found.len(), false), found, pages)
    }

    fn cut_short(
        ledger: &Ledger,
        cursor: SignatureCursor,
        config: &SolanaConfig,
        recorded: usize,
    ) -> (SignatureCursor, Vec<String>) {
        let mut walk = Walk::new(cursor, config, TIP);
        while let Some(request) = walk.next_page() {
            walk.accept(ledger.page(&request));
        }
        let found = walk.rows().iter().take(recorded).map(|row| row.signature.clone()).collect();
        (walk.finish(recorded, false), found)
    }

    #[test]
    fn a_first_pass_over_a_short_history_finishes_and_seeds_the_frontier() {
        let ledger = Ledger::new(4);
        let (cursor, found, pages) = pass(&ledger, SignatureCursor::default(), &config());
        assert_eq!(pages, 2, "one full page, then the short page that ends the walk");
        assert!(cursor.is_backfill_complete);
        assert!(cursor.is_complete());
        assert_eq!(cursor.newest_signature(), Some("sig00000"));
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn repeated_passes_cover_the_whole_history_with_no_gap_and_no_repeat() {
        let config = config();
        let ledger = Ledger::new(30);
        let mut cursor = SignatureCursor::default();
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..40 {
            let (next, found, _) = pass(&ledger, cursor, &config);
            seen.extend(found);
            cursor = next;
            if cursor.is_complete() {
                break;
            }
        }
        assert!(cursor.is_backfill_complete, "the backfill must finish");
        assert_eq!(seen.len(), 30, "no signature is walked twice: {seen:?}");
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 30, "every signature exactly once: {seen:?}");
    }

    #[test]
    fn a_forward_walk_that_runs_out_of_budget_keeps_the_frontier_until_it_finishes() {
        let config = config();
        let mut ledger = Ledger::new(4);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        assert_eq!(settled.newest_signature(), Some("sig00000"));

        // Twenty new signatures, more than one pass of two pages of four.
        ledger.prepend(20);
        let mut cursor = settled;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..20 {
            let (next, found, _) = pass(&ledger, cursor, &config);
            seen.extend(found);
            cursor = next;
            if !cursor.is_forward_in_progress() {
                break;
            }
            assert_eq!(
                cursor.newest_signature(),
                Some("sig00000"),
                "the frontier must not move while the walk is unfinished"
            );
            assert!(cursor.forward_newest.is_some(), "the newest seen is remembered");
        }
        assert_eq!(cursor.newest_signature(), Some("new00000"));
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 20, "{seen:?}");
    }

    #[test]
    fn a_quiet_address_asks_one_page_and_changes_nothing() {
        let config = config();
        let ledger = Ledger::new(4);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        let before = settled.clone();
        let (after, found, pages) = pass(&ledger, settled, &config);
        assert_eq!(pages, 1, "the forward walk terminates on its first short page");
        assert!(found.is_empty());
        assert_eq!(after, before);
    }

    #[test]
    fn an_empty_history_is_a_complete_walk() {
        let ledger = Ledger::new(0);
        let (cursor, found, pages) = pass(&ledger, SignatureCursor::default(), &config());
        assert_eq!(pages, 1);
        assert!(found.is_empty());
        assert!(cursor.is_complete());
        assert_eq!(cursor.newest, None, "there is no frontier to seed");
    }

    #[test]
    fn a_cursor_round_trips_through_its_stored_form() {
        let marker_at = |signature, slot| Marker { slot: Some(slot), ..marker(signature) };
        let cursor = SignatureCursor {
            newest: Some(marker_at("a", 4)),
            forward_before: Some(String::from("b")),
            forward_newest: Some(marker_at("c", 5)),
            forward_tip_slot: Some(7),
            backfill_before: Some(String::from("d")),
            backfill_until: Some(marker_at("e", 6)),
            through_slot: Some(9),
            should_ask_archive: true,
            is_backfill_complete: true,
            interrupted: Some(Interrupted { before: String::from("f"), until: Some(marker("g")) }),
        };
        let json = serde_json::to_string(&cursor).expect("it encodes");
        assert_eq!(
            json,
            concat!(
                r#"{"newest":{"signature":"a","slot":4},"forwardBefore":"b","#,
                r#""forwardNewest":{"signature":"c","slot":5},"forwardTipSlot":7,"#,
                r#""backfillBefore":"d","backfillUntil":{"signature":"e","slot":6},"#,
                r#""throughSlot":9,"shouldAskArchive":true,"backfillComplete":true,"#,
                r#""interrupted":{"before":"f","until":{"signature":"g"}}}"#
            )
        );
        assert_eq!(serde_json::from_str::<SignatureCursor>(&json).expect("it decodes"), cursor);
        let bare = serde_json::to_string(&SignatureCursor::default()).expect("it encodes");
        assert_eq!(bare, r#"{"backfillComplete":false}"#);
    }

    #[test]
    fn a_cursor_0_5_0_stored_still_reads() {
        let stored = concat!(
            r#"{"newest":"a","forwardNewest":"c","backfillBefore":"d","backfillUntil":"e","#,
            r#""backfillComplete":false,"interrupted":{"before":"f","until":"g"}}"#
        );
        let cursor: SignatureCursor = serde_json::from_str(stored).expect("it decodes");
        assert_eq!(cursor.newest, Some(marker("a")));
        assert_eq!(cursor.forward_newest, Some(marker("c")));
        assert_eq!(cursor.backfill_until, Some(marker("e")));
        assert_eq!(cursor.interrupted.and_then(|held| held.until), Some(marker("g")));
    }

    fn rising(count: usize) -> Ledger {
        let mut ledger = Ledger::new(count);
        for (slot, row) in ledger.rows.iter_mut().rev().enumerate() {
            row.slot = 1_000 + slot as u64;
        }
        ledger
    }

    #[test]
    fn bug_a_node_that_lacks_the_newest_row_is_asked_one_page_and_nothing_is_read_again() {
        let config = SolanaConfig { page_budget: 10, ..config() };
        let mut ledger = rising(30);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        assert!(settled.is_complete());

        ledger.rows.remove(0);
        let (behind, found, pages) = pass(&ledger, settled.clone(), &config);
        assert_eq!((found.len(), pages), (0, 1), "{found:?}");
        assert_eq!(behind, settled);
    }

    #[test]
    fn a_newest_row_past_the_tip_hides_nothing_new() {
        let config = SolanaConfig { page_budget: 10, ..config() };
        let mut ledger = rising(5);
        ledger.rows[0].slot = TIP + 1;
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        assert_eq!(settled.newest.as_ref().and_then(|marker| marker.slot), Some(TIP + 1));

        ledger.rows.insert(0, SignatureRow { signature: String::from("new"), slot: 2_000 });
        let (_, found, _) = pass(&ledger, settled, &config);
        assert_eq!(found, ["new"]);
    }

    #[test]
    fn a_new_row_in_the_newest_rows_own_slot_is_read() {
        let config = config();
        let mut ledger = rising(3);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        let newest = ledger.rows[0].clone();
        ledger.rows.insert(1, SignatureRow { signature: String::from("beside"), ..newest });
        ledger.rows.swap(0, 1);
        let (_, found, _) = pass(&ledger, settled, &config);
        assert_eq!(found, ["beside"]);
    }

    #[test]
    fn bug_a_gap_read_from_a_node_that_lacks_its_lower_end_stops_there() {
        let config = SolanaConfig { page_budget: 10, ..config() };
        let mut ledger = rising(30);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        let gap = |i: u64| SignatureRow { signature: format!("gap{i}"), slot: 2_000 - i };
        ledger.rows.splice(0..1, (0..3).map(gap));
        ledger.pruned = Some((1, TIP));
        let (cursor, found, _) = pass_at(&ledger, settled, &config, TIP + 1_000_000);
        assert_eq!(found, ["gap0", "gap1", "gap2"]);
        assert!(cursor.is_complete(), "{cursor:?}");
    }

    #[test]
    fn a_pruned_node_does_not_end_the_history_it_no_longer_keeps() {
        let config = SolanaConfig { page_budget: 3, ..config() };
        for kept in [0, 2, 4] {
            let mut ledger = Ledger::new(6);
            ledger.pruned = Some((kept, 9_000_000));
            let (cursor, found, _) = pass(&ledger, SignatureCursor::default(), &config);
            assert!(cursor.is_complete(), "{kept} kept: {cursor:?}");
            assert_eq!(found.len(), 6, "{kept} kept: {found:?}");
        }
    }

    #[test]
    fn a_gap_wider_than_a_pruned_ledger_is_read_from_an_archive_down_to_the_old_frontier() {
        let config = SolanaConfig { page_budget: 5, ..config() };
        let mut ledger = Ledger::new(6);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        assert_eq!(settled.through_slot, Some(TIP - TIP_LAG_SLOTS));

        ledger.prepend(5);
        ledger.pruned = Some((2, TIP));
        let (cursor, found, _) = pass(&ledger, settled, &config);
        assert!(cursor.is_complete(), "{cursor:?}");
        assert_eq!(cursor.newest_signature(), Some("new00000"));
        let expected: Vec<String> = (0..5).map(|i| format!("new{i:05}")).collect();
        assert_eq!(found, expected, "only the gap, and no row twice");
    }

    #[test]
    fn a_forward_walk_finished_in_a_later_pass_vouches_only_up_to_the_tip_it_began_at() {
        const BEGAN: u64 = TIP + 2 * THROUGH_STEP_SLOTS;
        const LATER: u64 = TIP + 1_500_000;
        let config = config();
        let mut ledger = Ledger::new(4);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        ledger.prepend(12);
        let (unfinished, _, _) = pass_at(&ledger, settled, &config, BEGAN);
        assert!(unfinished.is_forward_in_progress());

        for name in ["gap00001", "gap00000"] {
            ledger.rows.insert(0, SignatureRow { signature: String::from(name), slot: 0 });
        }
        let (resumed, found, _) = pass_at(&ledger, unfinished, &config, LATER);
        assert_eq!(found.len(), 4, "only what the first pass left: {found:?}");
        assert_eq!(resumed.newest_signature(), Some("new00000"));
        assert_eq!(resumed.through_slot, Some(BEGAN - TIP_LAG_SLOTS));
        assert_eq!(resumed.forward_tip_slot, None);

        ledger.pruned = Some((1, LATER - 400_000));
        let (cursor, found, _) = pass_at(&ledger, resumed, &config, LATER);
        assert_eq!(found, ["gap00000", "gap00001"], "an archive lists what the pruned node lost");
        assert!(cursor.is_complete(), "{cursor:?}");
    }

    #[test]
    fn new_history_is_read_while_no_archive_answers() {
        let config = SolanaConfig { page_budget: 3, ..config() };
        let mut ledger = Ledger::new(6);
        ledger.pruned = Some((0, 9_000_000));
        let without_archive = |ledger: &Ledger, cursor: SignatureCursor| {
            let mut walk = Walk::new(cursor, &config, TIP);
            while let Some(request) =
                walk.next_page().filter(|request| request.source == Source::Any)
            {
                walk.accept(ledger.page(&request));
            }
            let found = walk.rows().len();
            (walk.finish(found, false), found)
        };
        let (waiting, found) = without_archive(&ledger, SignatureCursor::default());
        assert_eq!(found, 0);
        assert!(!waiting.is_complete(), "nobody has read the older history");

        ledger.prepend(1);
        ledger.pruned = Some((1, 9_000_000));
        let (cursor, found) = without_archive(&ledger, waiting);
        assert_eq!((cursor.newest_signature(), found), (Some("new00000"), 1));
        assert!(!cursor.is_complete());

        let (cursor, found, _) = pass(&ledger, cursor, &config);
        assert_eq!(found.len(), 7, "the archive lists the new row again: {found:?}");
        assert!(cursor.is_complete());
    }

    #[test]
    fn a_forward_walk_leaves_a_row_no_node_serves_and_all_below_it_to_the_archive() {
        let config = config();
        let mut ledger = Ledger::new(2);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        ledger.prepend(3);

        for recorded in [0, 2] {
            let mut walk = Walk::new(settled.clone(), &config, TIP);
            while let Some(request) = walk.next_page() {
                walk.accept(ledger.page(&request));
            }
            let cursor = walk.finish(recorded, true);
            assert!(!cursor.is_complete(), "{recorded} recorded: {cursor:?}");
            assert!(!cursor.is_forward_in_progress(), "{recorded} recorded: {cursor:?}");
            assert_eq!(cursor.newest_signature(), Some("new00000"), "{recorded} recorded");

            let (cursor, found, _) = pass(&ledger, cursor, &config);
            assert!(cursor.is_complete(), "{recorded} recorded: {cursor:?}");
            let left: Vec<String> = (recorded..3).map(|i| format!("new{i:05}")).collect();
            assert_eq!(found, left, "{recorded} recorded: the gap and nothing older");
        }
    }

    #[test]
    fn a_forward_walk_leaves_what_is_below_an_anchor_the_node_lacks_to_the_archive() {
        let config = config();
        let mut ledger = Ledger::new(2);
        let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        ledger.prepend(6);

        let mut walk = Walk::new(settled, &config, TIP);
        let first = walk.next_page().expect("a first page");
        walk.accept(ledger.page(&first));
        let second = walk.next_page().expect("a second page");
        walk.accept(SignaturePage::unanchored(&second));
        let cursor = walk.finish(4, false);
        assert_eq!(cursor.newest_signature(), Some("new00000"));
        assert!(!cursor.is_complete(), "{cursor:?}");

        let (cursor, found, _) = pass(&ledger, cursor, &config);
        assert_eq!(found, ["new00004", "new00005"], "the gap and nothing older");
        assert!(cursor.is_complete(), "{cursor:?}");
    }

    #[test]
    fn a_quiet_address_on_a_node_that_hides_its_first_slot_stays_complete_while_passes_run() {
        let config = config();
        for count in [0, 4] {
            let mut ledger = Ledger::new(count);
            let (settled, _, _) = pass(&ledger, SignatureCursor::default(), &config);
            ledger.pruned = Some((0, TIP));
            ledger.is_first_slot_hidden = true;

            let soon = TIP + THROUGH_STEP_SLOTS / 2;
            let (quiet, found, pages) = pass_at(&ledger, settled.clone(), &config, soon);
            assert_eq!((found.len(), pages), (0, 1), "{count} rows: no archive read");
            assert_eq!(quiet, settled, "{count} rows");

            let late = TIP + 2 * THROUGH_STEP_SLOTS;
            let (checked, _, pages) = pass_at(&ledger, settled, &config, late);
            assert_eq!(pages, 2, "{count} rows: an archive reads what the node may have lost");
            assert!(checked.is_complete(), "{count} rows: {checked:?}");
            assert_eq!(checked.through_slot, Some(late - TIP_LAG_SLOTS), "{count} rows");
        }
    }

    #[test]
    fn a_gap_that_interrupts_a_backfill_is_read_first_and_the_backfill_goes_on_where_it_stopped() {
        let config = config();
        let mut ledger = Ledger::new(30);
        ledger.pruned = Some((2, 9_000_000));
        let (mut cursor, mut seen, _) = pass(&ledger, SignatureCursor::default(), &config);
        assert!(!cursor.is_complete(), "{cursor:?}");
        assert_eq!(cursor.backfill_before.as_deref(), Some("sig00009"));

        ledger.prepend(3);
        ledger.pruned = Some((1, TIP));
        for _ in 0..10 {
            let (next, found, _) = pass_at(&ledger, cursor, &config, TIP + 1_000_000);
            seen.extend(found);
            cursor = next;
            if cursor.is_complete() {
                break;
            }
        }
        assert!(cursor.is_complete(), "{cursor:?}");
        assert_eq!(cursor.newest_signature(), Some("new00000"));
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!((seen.len(), unique.len()), (33, 33), "every row once: {seen:?}");
    }

    #[test]
    fn a_short_page_without_its_own_nodes_first_slot_ends_no_history() {
        let mut walk = Walk::new(SignatureCursor::default(), &config(), TIP);
        let request = walk.next_page().expect("a first page");
        let rows = vec![SignatureRow { signature: String::from("sig00000"), slot: 0 }];
        walk.accept(SignaturePage::new(rows, &request, None));
        assert_eq!(walk.next_page().map(|request| request.source), Some(Source::Archive));
        assert!(!walk.finish(1, false).is_complete());
    }

    #[test]
    fn an_archive_page_asked_below_the_page_size_ends_the_backfill_only_when_short() {
        let config = config();
        let mut ledger = Ledger::new(6);
        ledger.pruned = Some((0, 9_000_000));
        let mut cursor = SignatureCursor::default();
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..10 {
            let mut walk = Walk::new(cursor, &config, TIP);
            while let Some(mut request) = walk.next_page() {
                if request.source == Source::Archive {
                    request.limit = 2;
                }
                walk.accept(ledger.page(&request));
            }
            let found = walk.rows().len();
            seen.extend(walk.rows().iter().map(|row| row.signature.clone()));
            cursor = walk.finish(found, false);
            if cursor.is_complete() {
                break;
            }
        }
        assert!(cursor.is_complete(), "{cursor:?}");
        let expected: Vec<String> = (0..6).map(|i| format!("sig{i:05}")).collect();
        assert_eq!(seen, expected, "every row once, in order");
    }

    /// A provider can cap a page below the limit asked for, and Agave before 4.5 could list too few
    /// while it uploaded a block.
    #[test]
    fn bug_a_short_page_with_rows_ends_nothing() {
        let config = SolanaConfig { page_budget: 20, ..config() };
        let capped = |ledger: &Ledger, cursor: SignatureCursor| {
            let mut walk = Walk::new(cursor, &config, TIP);
            while let Some(request) = walk.next_page() {
                let capped = PageRequest { limit: 3, ..request.clone() };
                let page = ledger.page(&capped);
                walk.accept(SignaturePage::new(page.rows, &request, Some(0)));
            }
            let found: Vec<String> = walk.rows().iter().map(|row| row.signature.clone()).collect();
            (walk.finish(found.len(), false), found.len())
        };
        let mut ledger = Ledger::new(10);
        let (settled, found) = capped(&ledger, SignatureCursor::default());
        assert_eq!((found, settled.is_complete()), (10, true));
        ledger.prepend(7);
        let (settled, found) = capped(&ledger, settled);
        assert_eq!((found, settled.is_complete()), (7, true));
    }

    #[test]
    fn a_budget_of_one_page_still_advances_the_backfill() {
        let config =
            SolanaConfig { signature_page_size: 2, page_budget: 1, ..SolanaConfig::default() };
        let ledger = Ledger::new(10);
        let mut cursor = SignatureCursor::default();
        let mut passes = 0;
        for _ in 0..20 {
            let (next, _, _) = pass(&ledger, cursor, &config);
            cursor = next;
            passes += 1;
            if cursor.is_complete() {
                break;
            }
        }
        assert!(cursor.is_backfill_complete, "after {passes} passes");
        assert_eq!(cursor.newest_signature(), Some("sig00000"));
    }

    #[test]
    fn history_that_arrives_after_an_empty_first_pass_is_walked_once() {
        let config = config();
        let mut ledger = Ledger::new(0);
        let (empty, _, _) = pass(&ledger, SignatureCursor::default(), &config);
        assert!(empty.is_complete());

        ledger.prepend(10);
        let mut cursor = empty;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..10 {
            let (next, found, _) = pass(&ledger, cursor, &config);
            seen.extend(found);
            cursor = next;
            if !cursor.is_forward_in_progress() {
                break;
            }
        }
        assert_eq!(cursor.newest_signature(), Some("new00000"));
        let (quiet, found, pages) = pass(&ledger, cursor.clone(), &config);
        assert_eq!((found.len(), pages), (0, 1));
        assert_eq!(quiet, cursor);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 10, "{seen:?}");
    }

    #[test]
    fn a_pass_cut_short_resumes_below_the_last_recorded_row() {
        let config = config();
        let ledger = Ledger::new(30);
        let mut cursor = SignatureCursor::default();
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..40 {
            let (next, found) = cut_short(&ledger, cursor, &config, 3);
            seen.extend(found);
            cursor = next;
            if cursor.is_complete() {
                break;
            }
        }
        assert!(cursor.is_complete());
        assert_eq!(seen.len(), 30, "no row twice: {seen:?}");
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 30, "every row once: {seen:?}");
    }

    #[test]
    fn a_pass_that_recorded_nothing_keeps_its_cursor() {
        let config = config();
        let ledger = Ledger::new(30);
        let (fresh, _) = cut_short(&ledger, SignatureCursor::default(), &config, 0);
        assert_eq!(fresh, SignatureCursor::default());

        let (settled, _, _) = pass(&Ledger::new(4), SignatureCursor::default(), &config);
        let mut grown = Ledger::new(4);
        grown.prepend(20);
        let (unchanged, _) = cut_short(&grown, settled.clone(), &config, 0);
        assert_eq!(unchanged, settled);
    }

    /// One pass over a history that grew, on nodes that fail in one of the ways real ones do.
    #[derive(Debug, Clone)]
    struct Step {
        /// How far the tip moves before the pass, and how far below it the new rows are.
        slots: u64,
        new_rows: Vec<u64>,
        node: Node,
        /// How many of the rows it found the pass records, and whether that is because no node
        /// serves the next one.
        recorded: usize,
        is_next_unserved: bool,
        does_archive_answer: bool,
    }

    #[derive(Debug, Clone)]
    struct Node {
        kept_slots: u64,
        lag_slots: u64,
        is_first_slot_hidden: bool,
        page_cap: usize,
    }

    impl Node {
        const HONEST: Self =
            Self { kept_slots: u64::MAX, lag_slots: 0, is_first_slot_hidden: false, page_cap: 4 };

        /// `None` when the node refuses, as an archive does for an anchor it doesn't have.
        fn page(
            &self,
            history: &[SignatureRow],
            tip_slot: u64,
            request: &PageRequest,
        ) -> Option<SignaturePage> {
            let last = tip_slot - self.lag_slots;
            let first = match request.source {
                Source::Any => tip_slot.saturating_sub(self.kept_slots),
                Source::Archive => 0,
            };
            let held: Vec<&SignatureRow> =
                history.iter().filter(|row| (first..=last).contains(&row.slot)).collect();
            let start = match request.before.as_deref() {
                None => 0,
                Some(before) => match held.iter().position(|row| row.signature == before) {
                    Some(at) => at + 1,
                    None if request.source == Source::Archive => return None,
                    None => return Some(SignaturePage::unanchored(request)),
                },
            };
            let size = self.page_cap.min(request.limit as usize);
            let rows = held[start..].iter().take(size).map(|row| (*row).clone()).collect();
            let is_hidden = self.is_first_slot_hidden && request.source == Source::Any;
            Some(SignaturePage::new(rows, request, (!is_hidden).then_some(first)))
        }
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let node = (UNREPORTED_LEDGER_SLOTS..400_000, 0..=TIP_LAG_SLOTS, any::<bool>(), 1..=4usize)
            .prop_map(|(kept_slots, lag_slots, is_first_slot_hidden, page_cap)| Node {
                kept_slots,
                lag_slots,
                is_first_slot_hidden,
                page_cap,
            });
        let slots = prop_oneof![1..2_000u64, 1..600_000u64];
        let step = slots.prop_flat_map(move |slots| {
            (
                Just(slots),
                prop::collection::vec(0..slots, 0..12),
                prop_oneof![Just(Node::HONEST), node.clone()],
                prop_oneof![Just(usize::MAX), 0..12usize],
                any::<bool>(),
                any::<bool>(),
            )
        });
        let step = step.prop_map(
            |(slots, new_rows, node, recorded, is_next_unserved, does_archive_answer)| Step {
                slots,
                new_rows,
                node,
                recorded,
                is_next_unserved,
                does_archive_answer,
            },
        );
        prop::collection::vec(step, 1..10)
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            rng_seed: RngSeed::Fixed(PROPERTY_SEED),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_walk_over_any_history_records_every_row(
            steps in steps(),
            budget in 1..4u32,
            kept_slots in prop_oneof![Just(u64::MAX), UNREPORTED_LEDGER_SLOTS..400_000],
        ) {
            let config = SolanaConfig { page_budget: budget, ..config() };
            let mut tip_slot = TIP;
            let mut history: Vec<SignatureRow> = Vec::new();
            let mut recorded = HashSet::new();
            let mut cursor = SignatureCursor::default();
            let mut pass = |cursor: SignatureCursor, history: &[SignatureRow], tip_slot, step: &Step| {
                let mut walk = Walk::new(cursor, &config, tip_slot);
                while let Some(request) = walk
                    .next_page()
                    .filter(|next| next.source == Source::Any || step.does_archive_answer)
                {
                    let Some(page) = step.node.page(history, tip_slot, &request) else { break };
                    walk.accept(page);
                }
                let count = step.recorded.min(walk.rows().len());
                // The pass waits for a recent one, since a node behind can't serve it yet.
                let is_old =
                    walk.rows().get(count).is_some_and(|row| tip_slot - row.slot > TIP_LAG_SLOTS);
                recorded.extend(walk.rows()[..count].iter().map(|row| row.signature.clone()));
                walk.finish(count, is_old && step.is_next_unserved)
            };

            for (index, step) in steps.iter().enumerate() {
                tip_slot += step.slots;
                let mut fresh: Vec<SignatureRow> = step
                    .new_rows
                    .iter()
                    .enumerate()
                    .map(|(row, below)| SignatureRow {
                        signature: format!("{index}-{row}"),
                        slot: tip_slot - below,
                    })
                    .collect();
                fresh.sort_by_key(|row| Reverse(row.slot));
                fresh.append(&mut history);
                history = fresh;
                cursor = pass(cursor, &history, tip_slot, step);
            }

            let honest = Step {
                slots: 0,
                new_rows: Vec::new(),
                node: Node { kept_slots, ..Node::HONEST },
                recorded: usize::MAX,
                is_next_unserved: false,
                does_archive_answer: true,
            };
            // The first of them finds what the last step's node hid.
            let most_passes = 4 + 2 * history.len();
            for _ in 0..most_passes {
                cursor = pass(cursor, &history, tip_slot, &honest);
            }
            prop_assert!(cursor.is_complete(), "{:?}", cursor);
            let lost: Vec<&SignatureRow> =
                history.iter().filter(|row| !recorded.contains(&row.signature)).collect();
            prop_assert!(lost.is_empty(), "{:?} of {:?}", lost, history);
        }
    }
}
