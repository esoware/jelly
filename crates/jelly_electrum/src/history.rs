use std::fmt;
use std::fmt::Write as _;

use bitcoin::Txid;
use serde::{Deserialize, Deserializer};
use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    Confirmed { height: u32 },
    Mempool { has_unconfirmed_parents: bool },
}

impl Confirmation {
    pub(crate) fn from_wire(height: i32) -> Self {
        match u32::try_from(height) {
            Ok(0) | Err(_) => Self::Mempool { has_unconfirmed_parents: height < 0 },
            Ok(height) => Self::Confirmed { height },
        }
    }

    fn wire_height(self) -> i32 {
        match self {
            Self::Confirmed { height } => {
                i32::try_from(height).expect("a confirmed height arrives as a positive i32")
            }
            Self::Mempool { has_unconfirmed_parents: false } => 0,
            Self::Mempool { has_unconfirmed_parents: true } => -1,
        }
    }

    pub const fn height(self) -> Option<u32> {
        match self {
            Self::Confirmed { height } => Some(height),
            Self::Mempool { .. } => None,
        }
    }

    pub const fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryEntry {
    pub txid: Txid,
    pub confirmation: Confirmation,
}

impl<'de> Deserialize<'de> for HistoryEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            tx_hash: Txid,
            height: i32,
            /// Never read, but a mempool fee that isn't a u64 still refuses the history.
            #[serde(rename = "fee")]
            _fee: Option<u64>,
        }

        let wire = Wire::deserialize(deserializer)?;
        Ok(Self { txid: wire.tx_hash, confirmation: Confirmation::from_wire(wire.height) })
    }
}

/// Electrum's status hash depends on intra-block and mempool order, which servers
/// disagree on, so this sorts first.
///
/// Disk format. Sync cursors store it, so changing [`HistoryDigest::of`] costs every
/// address one full pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HistoryDigest([u8; Self::LEN]);

impl HistoryDigest {
    pub const LEN: usize = 32;

    pub fn of(history: &[HistoryEntry]) -> Option<Self> {
        if history.is_empty() {
            return None;
        }
        let mut sorted_entries: Vec<&HistoryEntry> = history.iter().collect();
        sorted_entries.sort_unstable_by_key(|entry| {
            let confirmation = entry.confirmation;
            (
                u8::from(!confirmation.is_confirmed()),
                confirmation.wire_height().unsigned_abs(),
                entry.txid,
            )
        });
        let mut preimage = String::new();
        for entry in sorted_entries {
            let _ = write!(preimage, "{}:{}:", entry.txid, entry.confirmation.wire_height());
        }
        Some(Self(Sha256::digest(preimage.as_bytes()).into()))
    }

    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

impl fmt::Debug for HistoryDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HistoryDigest({})", hex::encode(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_protocol_heights_read_into_two_cases() {
        assert_eq!(Confirmation::from_wire(2473), Confirmation::Confirmed { height: 2473 });
        assert_eq!(
            Confirmation::from_wire(0),
            Confirmation::Mempool { has_unconfirmed_parents: false }
        );
        assert_eq!(
            Confirmation::from_wire(-1),
            Confirmation::Mempool { has_unconfirmed_parents: true }
        );
        assert_eq!(Confirmation::from_wire(-7), Confirmation::from_wire(-1));
    }

    #[test]
    fn the_wire_height_is_canonical_in_both_directions() {
        for height in [-7i32, -1, 0, 1, 2473, i32::MAX] {
            let confirmation = Confirmation::from_wire(height);
            assert_eq!(Confirmation::from_wire(confirmation.wire_height()), confirmation);
        }
        assert_eq!(Confirmation::from_wire(-7).wire_height(), -1);
        assert_eq!(Confirmation::from_wire(0).height(), None);
        assert_eq!(Confirmation::from_wire(9).height(), Some(9));
    }

    #[test]
    fn a_digest_round_trips_through_the_bytes_a_cursor_stores() {
        let digest = HistoryDigest::from_bytes([7u8; 32]);
        assert_eq!(HistoryDigest::from_bytes(*digest.as_bytes()), digest);
        assert_eq!(format!("{digest:?}"), format!("HistoryDigest({})", "07".repeat(32)));
    }

    #[test]
    fn an_empty_history_has_no_digest() {
        assert_eq!(HistoryDigest::of(&[]), None);
    }
}
