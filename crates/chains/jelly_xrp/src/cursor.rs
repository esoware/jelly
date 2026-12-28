use jelly_core::CursorBytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::XrpError;

const SCAN_VERSION: u8 = 2;
/// Its rows were read without their tags.
const UNTAGGED_SCAN_VERSION: u8 = 1;
const LEDGERS_PER_DAY: u32 = 22_000;
/// About a quarter of an hour.
const SAVED_LEDGERS: u32 = 256;
// Earlier mainnet ledgers were lost, so no server has them.
const FIRST_MAINNET_LEDGER: u32 = 32_570;

/// Stored per address, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    version: u8,
    next_ledger: Option<u32>,
    last_ledger: Option<u32>,
    marker: Option<Value>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self { version: SCAN_VERSION, next_ledger: None, last_ledger: None, marker: None }
    }
}

impl Cursor {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, XrpError> {
        let cursor: Self = serde_json::from_slice(bytes)
            .map_err(|_| XrpError::Internal("stored xrp history is unreadable"))?;
        match cursor.version {
            SCAN_VERSION => Ok(cursor),
            UNTAGGED_SCAN_VERSION => Ok(Self::default()),
            _ => Err(XrpError::Internal("stored xrp history has an unsupported format")),
        }
    }

    pub(crate) fn encode(&self) -> CursorBytes {
        CursorBytes::new(serde_json::to_vec(self).expect("a cursor serializes"))
    }

    pub(crate) fn from_ledger(next_ledger: u32) -> Self {
        Self { next_ledger: Some(next_ledger), ..Self::default() }
    }

    /// A server that reported a ledger far above the validated one was wrong, and what this cursor
    /// calls read was never listed. A server can be hours behind, which proves nothing.
    pub(crate) fn is_disproved_by(&self, tip: u32) -> bool {
        self.next_ledger
            .max(self.last_ledger)
            .is_some_and(|reached| reached.saturating_sub(tip) > LEDGERS_PER_DAY)
    }

    pub(crate) fn range(&self, tip: u32) -> (u32, u32) {
        (self.next_ledger.unwrap_or(FIRST_MAINNET_LEDGER), self.last_ledger.unwrap_or(tip))
    }

    pub(crate) const fn marker(&self) -> Option<&Value> {
        self.marker.as_ref()
    }

    /// Skips the ledgers up to `tip` that the account's own last change rules out. A half-read walk
    /// waits at a ledger that changed the account, so none of its rows are lost. Says whether the
    /// cursor has moved far enough to be worth a write.
    pub(crate) fn skip_unchanged(&mut self, previous_ledger: Option<u32>, tip: u32) -> bool {
        let is_unchanged = self.marker.is_none()
            && self
                .next_ledger
                .zip(previous_ledger)
                .is_some_and(|(next, previous)| previous < next && next <= tip);
        if !is_unchanged {
            return false;
        }
        let skipped_ledgers = self.next_ledger.map_or(0, |next| tip - next);
        *self = Self::from_ledger(tip.saturating_add(1));
        skipped_ledgers >= SAVED_LEDGERS
    }

    pub(crate) fn is_past(&self, tip: u32) -> bool {
        self.next_ledger.is_some_and(|next| next > tip)
    }

    pub(crate) fn has_read_through(&self, tip: u32) -> bool {
        self.marker.is_none() && self.is_past(tip)
    }

    /// `reached_ledger` is the ledger of the page's last row.
    ///
    /// rippled's marker names the next row it hasn't returned and Clio's the last row it
    /// returned, so resuming on the other kind of server can skip a row. A page that got past
    /// the first ledger resumes by rereading the ledger it reached. Only a page that finished
    /// no ledger resumes from its marker.
    pub(crate) fn mark_read(
        &mut self,
        marker: Option<Value>,
        reached_ledger: Option<u32>,
        tip: u32,
    ) -> Result<(), XrpError> {
        let (first_ledger, last_ledger) = self.range(tip);
        if reached_ledger.is_some_and(|reached| !(first_ledger..=last_ledger).contains(&reached)) {
            return Err(XrpError::Protocol);
        }
        match (marker, reached_ledger) {
            (None, _) => {
                self.next_ledger = Some(last_ledger.checked_add(1).ok_or(XrpError::Protocol)?);
                self.last_ledger = None;
                self.marker = None;
            }
            (Some(_), Some(reached)) if reached > first_ledger => {
                self.next_ledger = Some(reached);
                self.last_ledger = Some(last_ledger);
                self.marker = None;
            }
            (Some(marker), _) => {
                if self.marker.as_ref() == Some(&marker) {
                    return Err(XrpError::Protocol);
                }
                self.last_ledger = Some(last_ledger);
                self.marker = Some(marker);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashSet};

    use proptest::prelude::*;
    use proptest::test_runner::RngSeed;
    use serde_json::json;

    use super::*;

    const PROPERTY_SEED: u64 = 20_261_021;

    #[test]
    fn a_cursor_round_trips_and_one_of_another_or_no_version_is_refused() {
        let bytes = br#"{"version":2,"next_ledger":32570,"last_ledger":90000000,"marker":{"ledger":80000000,"seq":3}}"#;
        let cursor = Cursor::decode(bytes).unwrap();
        assert_eq!(cursor.range(90_000_009), (32_570, 90_000_000));
        assert_eq!(cursor.marker(), Some(&json!({"ledger":80_000_000,"seq":3})));
        assert!(cursor.encode().with_bytes(|encoded| encoded == bytes));
        let mut wire: Value = serde_json::from_slice(bytes).unwrap();
        wire["version"] = json!(SCAN_VERSION + 1);
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
        wire.as_object_mut().unwrap().remove("version");
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
    }

    /// As Jelly 0.5.0 stored one.
    #[test]
    fn a_history_read_without_its_tags_is_read_again() {
        let bytes = br#"{"version":1,"next_ledger":90000001,"last_ledger":null,"marker":null}"#;
        let cursor = Cursor::decode(bytes).unwrap();
        assert_eq!(cursor.version, SCAN_VERSION);
        assert_eq!(cursor.range(90_000_009), (FIRST_MAINNET_LEDGER, 90_000_009));
    }

    #[test]
    fn a_walk_keeps_its_first_tip_and_resumes_from_the_ledger_a_marked_page_reached() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.range(90_000_000), (FIRST_MAINNET_LEDGER, 90_000_000));
        cursor.mark_read(Some(json!("next")), Some(50_000_000), 90_000_000).unwrap();
        assert_eq!(cursor.range(90_000_009), (50_000_000, 90_000_000));
        assert_eq!(cursor.marker(), None);
        cursor.mark_read(None, Some(90_000_000), 90_000_009).unwrap();
        assert!(cursor.has_read_through(90_000_000));
        assert!(!cursor.has_read_through(90_000_001));
        assert_eq!(cursor.range(90_000_009), (90_000_001, 90_000_009));
    }

    #[test]
    fn a_repeated_marker_or_a_row_outside_the_range_is_refused() {
        let mut cursor = Cursor::default();
        cursor.mark_read(Some(json!("next")), None, 90_000_000).unwrap();
        assert_eq!(cursor.marker(), Some(&json!("next")));
        for (marker, reached_ledger) in [
            (Some(json!("next")), None),
            (None, Some(FIRST_MAINNET_LEDGER - 1)),
            (None, Some(90_000_001)),
        ] {
            assert!(matches!(
                cursor.mark_read(marker, reached_ledger, 90_000_000),
                Err(XrpError::Protocol)
            ));
        }
    }

    /// A ledger can hold several of the account's transactions, oldest first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct Row {
        ledger: u32,
        index: u32,
    }

    #[derive(Debug, Clone, Copy)]
    enum Kind {
        /// Its marker names the next row it hasn't returned.
        Rippled,
        /// Its marker names the last row it returned.
        Clio,
    }

    #[derive(Debug, Clone)]
    struct Pass {
        new_ledgers: u32,
        /// How far below the tip each new row is, and how many share its ledger.
        rows: Vec<(u32, u32)>,
        /// How far the server that names the tip is behind.
        lag: u32,
        pages: Vec<Page>,
    }

    #[derive(Debug, Clone)]
    struct Page {
        kind: Kind,
        limit: usize,
        /// The row can't be recorded, or no server keeps the ledgers it is from.
        does_fail: bool,
    }

    impl Page {
        /// Rows from `first` to `last`, in the ledgers the marker doesn't rule out.
        fn read(&self, history: &[Row], cursor: &Cursor, tip: u32) -> (Vec<Row>, Option<Value>) {
            let (first, last) = cursor.range(tip);
            let held = history.iter().filter(|row| (first..=last).contains(&row.ledger));
            let mut rows: Vec<Row> = match cursor.marker() {
                None => held.copied().collect(),
                Some(marker) => {
                    let named = |field: &str| {
                        marker[field].as_u64().and_then(|number| u32::try_from(number).ok())
                    };
                    let at = Row {
                        ledger: named("ledger").expect("a ledger"),
                        index: named("seq").expect("an index"),
                    };
                    held.copied()
                        .filter(|row| match self.kind {
                            Kind::Rippled => *row >= at,
                            Kind::Clio => *row > at,
                        })
                        .collect()
                }
            };
            let rest = rows.split_off(self.limit.min(rows.len()));
            let next = match self.kind {
                Kind::Rippled => rest.first(),
                Kind::Clio => rest.first().and_then(|_| rows.last()),
            };
            let marker = next.map(|row| json!({"ledger": row.ledger, "seq": row.index}));
            (rows, marker)
        }
    }

    fn run(
        cursor: &mut Cursor,
        pages: &[Page],
        history: &[Row],
        tip: u32,
        recorded: &mut HashSet<Row>,
    ) {
        let previous = history.iter().rfind(|row| row.ledger <= tip).map(|row| row.ledger);
        cursor.skip_unchanged(previous, tip);
        for page in pages {
            if cursor.is_past(tip) || page.does_fail {
                break;
            }
            let (rows, marker) = page.read(history, cursor, tip);
            let reached = rows.last().map(|row| row.ledger);
            cursor.mark_read(marker, reached, tip).expect("an honest page");
            recorded.extend(rows);
            if cursor.has_read_through(tip) {
                break;
            }
        }
    }

    /// The two kinds of server mix only while every ledger has fewer rows than a page. A marker
    /// inside a ledger that fills one means nothing to the other kind.
    fn passes() -> impl Strategy<Value = Vec<Pass>> {
        let kinds = prop_oneof![
            Just((vec![Kind::Rippled, Kind::Clio], 1..3u32)),
            Just((vec![Kind::Rippled], 1..12u32)),
            Just((vec![Kind::Clio], 1..12u32)),
        ];
        kinds.prop_flat_map(|(kinds, sharing)| {
            let page = (prop::sample::select(kinds), 3..8usize, prop::bool::weighted(0.1))
                .prop_map(|(kind, limit, does_fail)| Page { kind, limit, does_fail });
            let pages = prop::collection::vec(page, 0..4);
            let pass = (1..2_000u32, pages).prop_flat_map(move |(new_ledgers, pages)| {
                let rows = prop::collection::vec((0..new_ledgers, sharing.clone()), 0..6);
                (rows, prop_oneof![3 => Just(0), 1 => 0..400u32]).prop_map(move |(rows, lag)| {
                    Pass { new_ledgers, rows, lag, pages: pages.clone() }
                })
            });
            prop::collection::vec(pass, 1..12)
        })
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
            passes in passes(),
            last_kind in prop::sample::select(vec![Kind::Rippled, Kind::Clio]),
        ) {
            let mut cursor = Cursor::default();
            let mut tip = FIRST_MAINNET_LEDGER;
            let mut history: Vec<Row> = Vec::new();
            let mut recorded = HashSet::new();
            let mut kind = last_kind;
            for pass in &passes {
                tip += pass.new_ledgers;
                let fresh: BTreeSet<Row> = pass
                    .rows
                    .iter()
                    .flat_map(|&(below, sharing)| {
                        (0..sharing).map(move |index| Row { ledger: tip - below, index })
                    })
                    .collect();
                history.extend(fresh);
                let seen_tip = tip.saturating_sub(pass.lag).max(FIRST_MAINNET_LEDGER);
                run(&mut cursor, &pass.pages, &history, seen_tip, &mut recorded);
                if let Some(page) = pass.pages.last() {
                    kind = page.kind;
                }
                cursor = Cursor::decode(&cursor.encode().with_bytes(<[u8]>::to_vec))
                    .expect("what it stored reads back");
            }

            let honest = vec![Page { kind, limit: 5, does_fail: false }; 3];
            let most_passes = 2 + history.len();
            for _ in 0..most_passes {
                run(&mut cursor, &honest, &history, tip, &mut recorded);
            }
            prop_assert!(cursor.has_read_through(tip), "{:?}", cursor);
            let lost: Vec<&Row> = history.iter().filter(|row| !recorded.contains(row)).collect();
            prop_assert!(lost.is_empty(), "{:?} of {:?}", lost, history);
        }
    }
}
