use serde::{Deserialize, Serialize};

use crate::route::{MAX_PAGE_ROWS, Route};

/// `TronGrid` can list a row this long after its block, behind rows it listed sooner, and the
/// sender's history can list an internal transfer's transaction as late.
pub(crate) const INDEXER_LAG_MILLIS: i64 = 3_600_000;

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

    /// A native row holds its whole transaction, and the others a transfer each.
    pub(crate) const fn page_rows(self) -> u32 {
        match self {
            Self::Native => 50,
            Self::Token | Self::Internal => MAX_PAGE_ROWS,
        }
    }
}

/// A walk reads upward by block time, so every row below `from_millis` has been reported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamCursor {
    #[serde(rename = "fromMs")]
    pub(crate) from_millis: Option<i64>,
    /// Whether the last walk reached the newest row.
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

impl StreamCursor {
    /// Call only after emitting every row below `millis`.
    ///
    /// Stops one lag below the tip, so every walk reads that span again and finds a row listed late
    /// below a newer one, and one that had no block yet.
    pub(crate) fn advance(&mut self, millis: i64, tip_millis: i64) {
        let millis = millis.min(tip_millis.saturating_sub(INDEXER_LAG_MILLIS));
        self.from_millis = self.from_millis.max(Some(millis));
    }

    pub(crate) fn note_unsettled(&mut self, inclusion: Inclusion) {
        self.unsettled.retain(|held| held.txid != inclusion.txid);
        self.unsettled.push(inclusion);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIP_MILLIS: i64 = 10 * INDEXER_LAG_MILLIS;

    #[test]
    fn a_walk_starts_again_at_the_last_row_or_a_lag_below_the_tip_and_never_goes_back() {
        let floor_millis = TIP_MILLIS - INDEXER_LAG_MILLIS;
        let mut cursor = StreamCursor::default();
        for (millis, from_millis) in [
            (1_000, 1_000),
            (floor_millis - 1, floor_millis - 1),
            (TIP_MILLIS, floor_millis),
            (1_000, floor_millis),
        ] {
            cursor.advance(millis, TIP_MILLIS);
            assert_eq!(cursor.from_millis, Some(from_millis), "{millis}");
        }
        cursor.advance(TIP_MILLIS, TIP_MILLIS - 1);
        assert_eq!(cursor.from_millis, Some(floor_millis), "a head that is behind");
    }

    #[test]
    fn a_cursor_round_trips_through_its_stored_form() {
        let mut cursor = StreamCursor::default();
        cursor.advance(7, TIP_MILLIS);
        cursor.is_complete = true;
        cursor.note_unsettled(Inclusion {
            txid: String::from("bb"),
            height: 3,
            timestamp_millis: 9,
        });
        let json = serde_json::to_string(&cursor).expect("it encodes");
        assert_eq!(
            json,
            r#"{"fromMs":7,"complete":true,"unsettled":[{"txid":"bb","height":3,"timestampMs":9}]}"#
        );
        assert_eq!(serde_json::from_str::<StreamCursor>(&json).expect("it decodes"), cursor);
    }
}
