use serde::{Deserialize, Serialize};

use crate::route::Route;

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
    pub(crate) backfill: Option<String>,
    #[serde(rename = "complete")]
    pub(crate) is_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Resume {
    pub(crate) fingerprint: String,
    /// Becomes the frontier once the walk reaches the old one.
    pub(crate) newest: Option<String>,
    #[serde(rename = "newestMs")]
    pub(crate) newest_millis: Option<i64>,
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

    pub(crate) fn advance_backfill(&mut self, fingerprint: Option<&str>, row_count: usize) {
        if row_count == 0 {
            self.finish_backfill();
        } else {
            self.backfill_from(fingerprint);
        }
    }

    pub(crate) const fn finish_backfill(&mut self) {
        self.is_complete = true;
    }

    pub(crate) fn backfill_from(&mut self, fingerprint: Option<&str>) {
        match fingerprint {
            Some(cursor) => self.backfill = Some(cursor.to_owned()),
            None => self.finish_backfill(),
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

    #[test]
    fn an_empty_page_ends_the_backfill_and_a_fingerprint_continues_it() {
        let mut cursor = StreamCursor::default();
        cursor.advance_backfill(Some("Fp1"), 2);
        assert_eq!(cursor.backfill.as_deref(), Some("Fp1"));
        assert!(!cursor.is_complete);

        cursor.advance_backfill(Some("Fp2"), 0);
        assert!(cursor.is_complete, "a fingerprint with no rows is the end of the stream");
        assert_eq!(cursor.backfill.as_deref(), Some("Fp1"), "the last useful cursor is kept");

        let mut dry = StreamCursor::default();
        dry.advance_backfill(None, 3);
        assert!(dry.is_complete, "no fingerprint at all is also the end");
    }

    #[test]
    fn a_backfill_starts_wherever_the_forward_walk_stopped() {
        let mut started = StreamCursor::default();
        started.backfill_from(Some("Fp1"));
        assert_eq!(started.backfill.as_deref(), Some("Fp1"));
        assert!(!started.is_complete);

        let mut ended = StreamCursor::default();
        ended.backfill_from(None);
        assert!(ended.is_complete, "a forward walk that reached the end leaves no backfill");
    }

    #[test]
    fn a_cursor_round_trips_through_its_stored_form() {
        let mut cursor = StreamCursor::default();
        cursor.advance_forward("aa", Some(7), TIP_MILLIS);
        cursor.advance_backfill(Some("Fp1"), 1);
        cursor.resume = Some(Resume {
            fingerprint: String::from("Fp2"),
            newest: Some(String::from("bb")),
            newest_millis: Some(9),
        });
        let json = serde_json::to_string(&cursor).expect("it encodes");
        assert_eq!(serde_json::from_str::<StreamCursor>(&json).expect("it decodes"), cursor);

        let stored: StreamCursor = serde_json::from_str(
            r#"{"newest":"aa","newestMs":7,"resume":{"fingerprint":"Fp2","newest":"bb",
                "newestMs":9},"backfill":null,"complete":true}"#,
        )
        .expect("a stored cursor");
        assert_eq!(stored.newest_millis, Some(7), "the stored key spellings read back");
        assert_eq!(stored.resume.and_then(|resume| resume.newest_millis), Some(9));
        assert!(stored.is_complete);

        let mut held = StreamCursor::default();
        held.advance_forward("aa", Some(TIP_MILLIS), TIP_MILLIS);
        let json = serde_json::to_string(&held).expect("it encodes");
        assert_eq!(serde_json::from_str::<StreamCursor>(&json).expect("it decodes"), held);
    }
}
