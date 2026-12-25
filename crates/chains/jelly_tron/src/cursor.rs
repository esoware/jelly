use std::fmt;

use serde::{Deserialize, Serialize};

use crate::route::{HISTORY_PAGE_ROWS, Route};

/// `TronGrid` can list a row this long after its block, behind rows it listed sooner, and the
/// sender's history can list an internal transfer's transaction as late.
const INDEXER_LAG_MILLIS: i64 = 3_600_000;

/// Walks match on this instead of [`Route`] so each match stays exhaustive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Stream {
    Native,
    Token,
    Internal,
}

impl Stream {
    /// Internal goes last so it can skip a transaction the native stream already reported whole.
    pub(crate) const ALL: [Self; 3] = [Self::Native, Self::Token, Self::Internal];

    pub(crate) const fn route(self) -> Route {
        match self {
            Self::Native => Route::NativeHistory,
            Self::Token => Route::TokenHistory,
            Self::Internal => Route::InternalHistory,
        }
    }
}

/// Where a stream's next page starts, stored as `fingerprint/reached/rows` without the empty end.
///
/// `TronGrid` refuses a fingerprint under any query but the one that gave it out, so rows too large
/// to read in one page can only be asked for again by time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub(crate) struct Position {
    pub(crate) fingerprint: Option<String>,
    /// The block time of the last row above. More rows of that block can follow.
    pub(crate) reached_millis: Option<i64>,
    /// The size of a page asked for by time, `None` for the stream's usual query.
    pub(crate) timed_rows: Option<u32>,
}

impl From<String> for Position {
    fn from(stored: String) -> Self {
        let mut parts = stored.split('/');
        Self {
            fingerprint: parts.next().filter(|text| !text.is_empty()).map(ToOwned::to_owned),
            reached_millis: parts.next().and_then(|text| text.parse().ok()),
            timed_rows: parts.next().and_then(|text| text.parse().ok()),
        }
    }
}

impl From<Position> for String {
    fn from(position: Position) -> Self {
        position.to_string()
    }
}

impl Position {
    /// `None` when the page named no next one, which ends the stream.
    pub(crate) fn after(
        &self,
        fingerprint: Option<&str>,
        oldest_millis: Option<i64>,
    ) -> Option<Self> {
        let fingerprint = Some(fingerprint?.to_owned());
        let reached_millis = oldest_millis.or(self.reached_millis);
        if self.timed_rows.is_none() {
            return Some(Self { fingerprint, reached_millis, timed_rows: None });
        }
        // One block can fill a page, and only the fingerprint gets past its rows.
        if reached_millis == self.reached_millis {
            return Some(Self { fingerprint, ..self.clone() });
        }
        Some(Self { fingerprint: None, reached_millis, timed_rows: Some(HISTORY_PAGE_ROWS) })
    }

    /// `None` when a page of one row was already too large.
    pub(crate) fn narrowed(&self) -> Option<Self> {
        let rows = self.timed_rows.unwrap_or(HISTORY_PAGE_ROWS);
        (rows > 1).then(|| Self {
            fingerprint: None,
            reached_millis: self.reached_millis,
            timed_rows: Some((rows / 10).max(1)),
        })
    }
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.fingerprint.as_deref().unwrap_or_default())?;
        if self.reached_millis.is_some() || self.timed_rows.is_some() {
            f.write_str("/")?;
        }
        if let Some(reached_millis) = self.reached_millis {
            write!(f, "{reached_millis}")?;
        }
        if let Some(rows) = self.timed_rows {
            write!(f, "/{rows}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamCursor {
    /// Never above a row reported with no block, so a later walk reads that row again.
    pub(crate) newest: Option<String>,
    /// Bounds the walk alone while the frontier sits a lag below the tip, and when the indexer
    /// has pruned the `newest` txid.
    #[serde(rename = "newestMs")]
    pub(crate) newest_millis: Option<i64>,
    pub(crate) resume: Option<Resume>,
    pub(crate) backfill: Option<Position>,
    #[serde(rename = "complete")]
    pub(crate) is_complete: bool,
    /// Rows reported in blocks a fork could still drop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unsettled: Vec<Inclusion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Inclusion {
    pub(crate) txid: String,
    pub(crate) height: u64,
    #[serde(rename = "timestampMs")]
    pub(crate) timestamp_millis: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Resume {
    #[serde(rename = "fingerprint")]
    pub(crate) position: Position,
    /// Becomes the frontier once the walk reaches the old one.
    pub(crate) newest: Option<String>,
    #[serde(rename = "newestMs")]
    pub(crate) newest_millis: Option<i64>,
    /// The head's time when the walk began. A row listed late since then can sit above
    /// `position`.
    #[serde(rename = "beganMs", default)]
    pub(crate) began_millis: Option<i64>,
}

impl StreamCursor {
    pub(crate) fn is_caught_up(&self, txid: &str, timestamp_millis: Option<i64>) -> bool {
        if self.newest.as_deref() == Some(txid) {
            return true;
        }
        match (self.newest_millis, timestamp_millis) {
            (Some(frontier), Some(seen)) => seen < frontier,
            _ => false,
        }
    }

    /// Call only after emitting the row.
    ///
    /// Stops at least one lag below the tip, so every walk reads that span again and finds a row
    /// listed late below a newer one.
    pub(crate) fn advance_forward(
        &mut self,
        txid: &str,
        timestamp_millis: Option<i64>,
        tip_millis: i64,
    ) {
        let floor_millis = tip_millis.saturating_sub(INDEXER_LAG_MILLIS);
        match timestamp_millis {
            Some(seen) if seen < floor_millis => {
                self.newest = Some(txid.to_owned());
                self.newest_millis = Some(seen);
            }
            _ => {
                self.newest = None;
                self.newest_millis = Some(floor_millis);
            }
        }
    }

    /// For a walk whose rows are all without a block, so the next one reads every one again.
    pub(crate) fn hold_forward(&mut self, oldest_millis: i64, tip_millis: i64) {
        self.newest = None;
        self.newest_millis = Some(oldest_millis.min(tip_millis.saturating_sub(INDEXER_LAG_MILLIS)));
    }

    pub(crate) fn note_unsettled(&mut self, inclusion: Inclusion) {
        self.unsettled.retain(|held| held.txid != inclusion.txid);
        self.unsettled.push(inclusion);
    }

    pub(crate) fn advance_backfill(&mut self, next: Option<Position>, row_count: usize) {
        if row_count == 0 {
            self.finish_backfill();
        } else {
            self.backfill_from(next);
        }
    }

    pub(crate) const fn finish_backfill(&mut self) {
        self.is_complete = true;
    }

    pub(crate) fn backfill_from(&mut self, next: Option<Position>) {
        if next.is_none() {
            self.finish_backfill();
        } else {
            self.backfill = next;
            self.is_complete = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stream_names_one_history_route() {
        assert_eq!(Stream::Native.route(), Route::NativeHistory);
        assert_eq!(Stream::Token.route(), Route::TokenHistory);
        assert_eq!(Stream::Internal.route(), Route::InternalHistory);
        for stream in Stream::ALL {
            assert!(stream.route().is_indexer(), "{stream:?}");
        }
    }

    #[test]
    fn a_fresh_cursor_is_caught_up_to_nothing() {
        let cursor = StreamCursor::default();
        assert!(!cursor.is_complete);
        assert!(!cursor.is_caught_up("aa", Some(9)));
        assert_eq!(cursor.backfill, None);
    }

    const TIP_MILLIS: i64 = 10 * INDEXER_LAG_MILLIS;

    #[test]
    fn the_forward_frontier_stops_on_the_id_it_last_reported() {
        let mut cursor = StreamCursor::default();
        cursor.advance_forward("aa", Some(1_000), TIP_MILLIS);
        assert!(cursor.is_caught_up("aa", Some(1_000)));
        assert!(!cursor.is_caught_up("bb", Some(1_001)), "a newer row is not behind the frontier");
        assert!(
            cursor.is_caught_up("cc", Some(999)),
            "an older row is behind the frontier even under a different id"
        );
        assert!(
            !cursor.is_caught_up("cc", None),
            "a row with no time of its own is never assumed to be old"
        );
    }

    #[test]
    fn a_frontier_inside_the_lag_stops_a_lag_below_the_tip_instead() {
        let floor_millis = TIP_MILLIS - INDEXER_LAG_MILLIS;
        for newest_millis in [Some(floor_millis), Some(TIP_MILLIS), None] {
            let mut cursor = StreamCursor::default();
            cursor.advance_forward("aa", newest_millis, TIP_MILLIS);
            assert_eq!(
                (cursor.newest.as_deref(), cursor.newest_millis),
                (None, Some(floor_millis))
            );
            assert!(!cursor.is_caught_up("aa", Some(floor_millis)), "the newest row is read again");
            assert!(
                !cursor.is_caught_up("bb", Some(floor_millis + 1)),
                "a row listed late behind it too"
            );
            assert!(cursor.is_caught_up("cc", Some(floor_millis - 1)), "{newest_millis:?}");
        }
    }

    fn position(stored: &str) -> Position {
        Position::from(stored.to_owned())
    }

    #[test]
    fn an_empty_page_ends_the_backfill_and_a_fingerprint_continues_it() {
        let mut cursor = StreamCursor::default();
        cursor.advance_backfill(Some(position("Fp1")), 2);
        assert_eq!(cursor.backfill, Some(position("Fp1")));
        assert!(!cursor.is_complete);

        cursor.advance_backfill(Some(position("Fp2")), 0);
        assert!(cursor.is_complete, "a fingerprint with no rows is the end of the stream");
        assert_eq!(cursor.backfill, Some(position("Fp1")), "the last useful cursor is kept");

        let mut dry = StreamCursor::default();
        dry.advance_backfill(None, 3);
        assert!(dry.is_complete, "no fingerprint at all is also the end");
    }

    #[test]
    fn a_backfill_starts_wherever_the_forward_walk_stopped() {
        let mut started = StreamCursor::default();
        started.backfill_from(Some(position("Fp1")));
        assert_eq!(started.backfill, Some(position("Fp1")));
        assert!(!started.is_complete);

        let mut ended = StreamCursor::default();
        ended.backfill_from(None);
        assert!(ended.is_complete, "a forward walk that reached the end leaves no backfill");
    }

    #[test]
    fn a_cursor_round_trips_through_its_stored_form() {
        let mut cursor = StreamCursor::default();
        cursor.advance_forward("aa", Some(7), TIP_MILLIS);
        cursor.advance_backfill(Some(position("Fp1")), 1);
        cursor.resume = Some(Resume {
            position: position("Fp2/9/5"),
            newest: Some(String::from("bb")),
            newest_millis: Some(9),
            began_millis: Some(10),
        });
        cursor.note_unsettled(Inclusion {
            txid: String::from("bb"),
            height: 3,
            timestamp_millis: 9,
        });
        let json = serde_json::to_string(&cursor).expect("it encodes");
        assert_eq!(serde_json::from_str::<StreamCursor>(&json).expect("it decodes"), cursor);

        let stored: StreamCursor = serde_json::from_str(
            r#"{"newest":"aa","newestMs":7,"resume":{"fingerprint":"Fp2","newest":"bb",
                "newestMs":9},"backfill":null,"complete":true}"#,
        )
        .expect("a stored cursor");
        assert_eq!(stored.newest_millis, Some(7), "the stored key spellings read back");
        let resume = stored.resume.expect("a walk to resume");
        assert_eq!(resume.newest_millis, Some(9));
        assert_eq!(resume.position.fingerprint.as_deref(), Some("Fp2"));
        assert!(stored.is_complete);
        assert_eq!(stored.unsettled, [], "a cursor stored before these were kept still reads");

        let mut held = StreamCursor::default();
        held.advance_forward("aa", Some(TIP_MILLIS), TIP_MILLIS);
        let json = serde_json::to_string(&held).expect("it encodes");
        assert_eq!(serde_json::from_str::<StreamCursor>(&json).expect("it decodes"), held);
    }
}
