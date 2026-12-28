use jelly_core::CursorBytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::XrpError;

const SCAN_VERSION: u8 = 1;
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
        if cursor.version != SCAN_VERSION {
            return Err(XrpError::Internal("stored xrp history has an unsupported format"));
        }
        Ok(cursor)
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
    use serde_json::json;

    use super::*;

    #[test]
    fn a_cursor_a_release_stored_round_trips_and_one_of_another_or_no_version_is_refused() {
        let bytes = br#"{"version":1,"next_ledger":32570,"last_ledger":90000000,"marker":{"ledger":80000000,"seq":3}}"#;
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
}
