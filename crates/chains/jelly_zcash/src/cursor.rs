use std::collections::{BTreeMap, BTreeSet};

use jelly_core::CursorBytes;
use serde::{Deserialize, Serialize};

use crate::error::ZcashError;
use crate::record::Record;

pub(crate) const SCAN_VERSION: u8 = 4;

/// Didn't say which transactions were mining rewards.
const UNMARKED_REWARD_VERSION: u8 = 3;

/// Gave every address in a transaction its whole fee. Only the transaction says which one paid.
const WHOLE_FEE_VERSION: u8 = 1;

/// Gave an address the whole fee of a transaction that strangers helped to fund.
const SHARED_FEE_VERSION: u8 = 2;

/// Stored per address as the `zcash.transactions` scan cursor, so field names are a disk
/// format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    pub(crate) version: u8,
    pub(crate) tip_height: u32,
    pub(crate) tip_hash: String,
    pub(crate) records: BTreeMap<String, Record>,
    /// Read against a tip a reorg replaced, or for a wallet with other addresses. Never reused. A
    /// complete pass fetches each again, or reports it dropped unless it still has a height, which
    /// no reorg can have undone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) unverified: BTreeMap<String, Record>,
    /// Gone from the history but can still expire. Each stays until it's listed again or expires.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) dropped: BTreeMap<String, Record>,
    pub(crate) is_complete: bool,
    /// The wallet's addresses `records` were read for, which decide who paid each fee. Naming none
    /// has every record read again.
    #[serde(default)]
    pub(crate) own: BTreeSet<String>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            version: SCAN_VERSION,
            tip_height: 0,
            tip_hash: String::new(),
            records: BTreeMap::new(),
            unverified: BTreeMap::new(),
            dropped: BTreeMap::new(),
            is_complete: false,
            own: BTreeSet::new(),
        }
    }
}

impl Cursor {
    pub(crate) fn rewards(&self) -> BTreeSet<String> {
        let records = self.records.iter().chain(&self.unverified);
        records
            .filter(|(_, record)| record.is_reward == Some(true))
            .map(|(txid, _)| txid.clone())
            .collect()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, ZcashError> {
        let mut cursor: Self = serde_json::from_slice(bytes)
            .map_err(|_| ZcashError::Internal("stored zcash history is unreadable"))?;
        match cursor.version {
            SCAN_VERSION => return Ok(cursor),
            UNMARKED_REWARD_VERSION => {
                for record in cursor.records.values_mut().chain(cursor.unverified.values_mut()) {
                    record.rule_out_reward();
                }
                cursor.version = SCAN_VERSION;
                return Ok(cursor);
            }
            WHOLE_FEE_VERSION => {
                for record in cursor.records.values_mut().chain(cursor.unverified.values_mut()) {
                    record.fee_zat = None;
                }
            }
            SHARED_FEE_VERSION => {}
            _ => {
                return Err(ZcashError::Internal("stored zcash history has an unsupported format"));
            }
        }
        // These versions kept heights here that a reorg had undone.
        for record in cursor.unverified.values_mut() {
            record.height = None;
        }
        cursor.version = SCAN_VERSION;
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
    fn a_third_version_cursor_reads_again_only_what_can_be_a_mining_reward() {
        let record = |direction: &str, counterparty: Option<&str>| {
            json!({"txid":"ab","direction":direction,"amount_zat":5,"fee_zat":null,
                "counterparty":counterparty,"height":1,"timestamp":null,"expiry_height":null})
        };
        let stored = json!({"version":3,"tip_height":1,"tip_hash":"ab","is_complete":true,
            "records":{"reward":record("incoming", None),"payment":record("incoming", Some("t1")),
                "send":record("outgoing", None)},
            "own":["t1Wg9uPPAfwhBWeRjtDPa5ZHNzyBx9rJVKY"]});
        let cursor = Cursor::decode(&serde_json::to_vec(&stored).unwrap()).unwrap();
        assert_eq!(cursor.records["reward"].is_reward, None);
        assert_eq!(cursor.records["payment"].is_reward, Some(false));
        assert_eq!(cursor.records["send"].is_reward, Some(false));
        assert_eq!(cursor.own.len(), 1, "the rest keeps what was read");
        assert_eq!(cursor.records["reward"].height, Some(1));
        assert!(cursor.rewards().is_empty());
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
        let held: Vec<(&str, Option<u64>)> = cursor
            .records
            .iter()
            .chain(&cursor.unverified)
            .map(|(txid, record)| (txid.as_str(), record.fee_zat))
            .collect();
        assert_eq!(held, [("incoming", None), ("outgoing", None), ("dropped", None)]);
        assert!(cursor.own.is_empty(), "which no wallet matches");
        let encoded = cursor.encode().with_bytes(<[u8]>::to_vec);
        assert_eq!(serde_json::from_slice::<Value>(&encoded).unwrap()["version"], SCAN_VERSION);
    }

    #[test]
    fn a_second_version_cursor_reads_every_transaction_again() {
        let stored = json!({"version":2,"tip_height":1,"tip_hash":"ab","is_complete":true,
            "records":{"mined":{"txid":"mined","direction":"outgoing","amount_zat":0,"fee_zat":3,
                "counterparty":null,"height":1,"timestamp":null}},
            "unverified":{"orphaned":{"txid":"orphaned","direction":"incoming","amount_zat":5,
                "fee_zat":null,"counterparty":null,"height":1,"timestamp":null}}});
        let cursor = Cursor::decode(&serde_json::to_vec(&stored).unwrap()).unwrap();
        assert!(cursor.own.is_empty(), "which no wallet matches");
        assert_eq!(cursor.records["mined"].height, Some(1));
        assert_eq!(cursor.unverified["orphaned"].height, None);
    }
}
