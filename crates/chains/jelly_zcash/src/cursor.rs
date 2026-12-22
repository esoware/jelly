use std::collections::{BTreeMap, BTreeSet};
use std::mem;

use jelly_core::CursorBytes;
use serde::{Deserialize, Serialize};

use crate::error::ZcashError;
use crate::record::Record;

const SCAN_VERSION: u8 = 2;

/// Gave every address in a transaction its whole fee. Only the transaction says which one paid,
/// so each is read again.
const WHOLE_FEE_VERSION: u8 = 1;

/// Stored per address as the `zcash.transactions` scan cursor, so field names are a disk
/// format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    version: u8,
    pub(crate) tip_height: u32,
    pub(crate) tip_hash: String,
    pub(crate) records: BTreeMap<String, Record>,
    /// Read against a tip a reorg replaced, or for a wallet with other addresses. Never reused. A
    /// complete pass fetches each again or reports it dropped.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) unverified: BTreeMap<String, Record>,
    pub(crate) is_complete: bool,
    /// The wallet's addresses `records` were read for, which decide who paid each fee. A cursor
    /// from before they were kept names none, so it's read again.
    #[serde(default)]
    pub(crate) own: BTreeSet<String>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self::new(0, String::new(), BTreeMap::new(), BTreeMap::new(), false, BTreeSet::new())
    }
}

impl Cursor {
    pub(crate) const fn new(
        tip_height: u32,
        tip_hash: String,
        records: BTreeMap<String, Record>,
        unverified: BTreeMap<String, Record>,
        is_complete: bool,
        own: BTreeSet<String>,
    ) -> Self {
        Self { version: SCAN_VERSION, tip_height, tip_hash, records, unverified, is_complete, own }
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, ZcashError> {
        let mut cursor: Self = serde_json::from_slice(bytes)
            .map_err(|_| ZcashError::Internal("stored zcash history is unreadable"))?;
        match cursor.version {
            SCAN_VERSION => {}
            WHOLE_FEE_VERSION => {
                let records = mem::take(&mut cursor.records);
                cursor.unverified.extend(records);
                for record in cursor.unverified.values_mut() {
                    record.fee_zat = None;
                }
                cursor.version = SCAN_VERSION;
            }
            _ => {
                return Err(ZcashError::Internal("stored zcash history has an unsupported format"));
            }
        }
        Ok(cursor)
    }

    pub(crate) fn encode(&self) -> CursorBytes {
        CursorBytes::new(serde_json::to_vec(self).expect("a cursor serializes"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_cursor_round_trips_and_one_of_another_or_no_version_is_refused() {
        let bytes = Cursor::default().encode().with_bytes(<[u8]>::to_vec);
        let mut wire: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_vec(&Cursor::decode(&bytes).unwrap()).unwrap(), bytes);
        wire["version"] = json!(SCAN_VERSION + 1);
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
        wire.as_object_mut().unwrap().remove("version");
        Cursor::decode(&serde_json::to_vec(&wire).unwrap()).unwrap_err();
    }

    #[test]
    fn a_first_version_cursor_reads_every_transaction_again() {
        let record = |direction: &str| {
            json!({"txid":direction,"direction":direction,"amount_zat":5,"fee_zat":3,
                "counterparty":null,"height":1,"timestamp":null})
        };
        let stored = json!({"version":1,"tip_height":1,"tip_hash":"ab","is_complete":true,
            "records":{"incoming":record("incoming"),"outgoing":record("outgoing")},
            "unverified":{"dropped":record("self")}});
        let cursor = Cursor::decode(&serde_json::to_vec(&stored).unwrap()).unwrap();
        assert!(cursor.records.is_empty(), "{cursor:?}");
        let unverified: Vec<(&str, Option<u64>)> = cursor
            .unverified
            .iter()
            .map(|(txid, record)| (txid.as_str(), record.fee_zat))
            .collect();
        assert_eq!(unverified, [("dropped", None), ("incoming", None), ("outgoing", None)]);
        assert!(cursor.own.is_empty(), "which no wallet matches");
        let encoded = cursor.encode().with_bytes(<[u8]>::to_vec);
        assert_eq!(serde_json::from_slice::<Value>(&encoded).unwrap()["version"], SCAN_VERSION);
    }
}
