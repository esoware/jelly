use std::collections::HashSet;
use std::fmt::Write as _;

use bitcoin::Txid;
use serde::{Deserialize, Deserializer};
use sha2::{Digest as _, Sha256};

/// A mempool transaction is listed at 0, or at -1 when it spends an unconfirmed one.
pub(crate) fn mined_height(listed: i32) -> Option<u32> {
    u32::try_from(listed).ok().filter(|height| *height > 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryEntry {
    pub txid: Txid,
    pub height: Option<u32>,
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
        Ok(Self { txid: wire.tx_hash, height: mined_height(wire.height) })
    }
}

/// `ElectrumX` can list a transaction that was just mined in its block and still in the mempool.
/// `None` for any other repeat, which no chain state explains.
pub(crate) fn without_repeats(mut listed: Vec<HistoryEntry>) -> Option<Vec<HistoryEntry>> {
    let (mut mined, mut waiting) = (HashSet::new(), HashSet::new());
    for entry in &listed {
        let seen = if entry.height.is_some() { &mut mined } else { &mut waiting };
        if !seen.insert(entry.txid) {
            return None;
        }
    }
    listed.retain(|entry| entry.height.is_some() || !mined.contains(&entry.txid));
    Some(listed)
}

/// Electrum's status hash depends on intra-block and mempool order, which servers
/// disagree on, so this sorts first.
///
/// Disk format. Sync cursors store it, so changing [`HistoryDigest::of`] costs every
/// address one full pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryDigest([u8; Self::LEN]);

impl HistoryDigest {
    pub const LEN: usize = 32;

    pub fn of(history: &[HistoryEntry]) -> Option<Self> {
        if history.is_empty() {
            return None;
        }
        let mut sorted_entries: Vec<&HistoryEntry> = history.iter().collect();
        sorted_entries
            .sort_unstable_by_key(|entry| (entry.height.is_none(), entry.height, entry.txid));
        let mut preimage = String::new();
        for entry in sorted_entries {
            let _ = write!(preimage, "{}:{}:", entry.txid, entry.height.unwrap_or(0));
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

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash as _;

    use super::*;

    #[test]
    fn only_a_positive_height_is_a_block() {
        for (listed, height) in
            [(-7, None), (-1, None), (0, None), (1, Some(1)), (2473, Some(2473))]
        {
            assert_eq!(mined_height(listed), height, "{listed}");
        }
    }

    #[test]
    fn the_digest_a_cursor_stores_never_moves() {
        let entry =
            |byte: u8, height| HistoryEntry { txid: Txid::from_byte_array([byte; 32]), height };
        // SHA-256 of `22..22:100:11..11:0:`.
        let stored = "9deaeb2d0a32f087b5a4de3a88d1609584383546a2d5362ec1e68d8782197785";
        let history = [entry(0x11, None), entry(0x22, Some(100))];
        let digest = HistoryDigest::of(&history).expect("a history");
        assert_eq!(hex::encode(digest.as_bytes()), stored);
    }

    #[test]
    fn an_empty_history_has_no_digest() {
        assert_eq!(HistoryDigest::of(&[]), None);
    }
}
