use std::collections::HashSet;
use std::fmt::Write as _;

use bitcoin::Txid;
use serde::Deserialize;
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

#[derive(Debug, Deserialize)]
struct ListedTx {
    tx_hash: Txid,
    height: i32,
}

/// A history as the server lists it. The status the protocol announces for it covers that order,
/// and tells a height of 0 from -1.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub(crate) struct Listing(Vec<ListedTx>);

impl Listing {
    /// `None` for an address nothing ever paid.
    pub(crate) fn status(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let mut preimage = String::new();
        for ListedTx { tx_hash, height } in &self.0 {
            let _ = write!(preimage, "{tx_hash}:{height}:");
        }
        Some(hex::encode(Sha256::digest(preimage.as_bytes())))
    }

    /// `ElectrumX` can list a transaction that was just mined in its block and still in the
    /// mempool. `None` for any other repeat, which no chain state explains.
    pub(crate) fn into_history(self) -> Option<Vec<HistoryEntry>> {
        let mut entries: Vec<HistoryEntry> = self
            .0
            .into_iter()
            .map(|listed| HistoryEntry {
                txid: listed.tx_hash,
                height: mined_height(listed.height),
            })
            .collect();
        let (mut mined, mut waiting) = (HashSet::new(), HashSet::new());
        for entry in &entries {
            let seen = if entry.height.is_some() { &mut mined } else { &mut waiting };
            if !seen.insert(entry.txid) {
                return None;
            }
        }
        entries.retain(|entry| entry.height.is_some() || !mined.contains(&entry.txid));
        Some(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_positive_height_is_a_block() {
        for (listed, height) in
            [(-7, None), (-1, None), (0, None), (1, Some(1)), (2473, Some(2473))]
        {
            assert_eq!(mined_height(listed), height, "{listed}");
        }
    }
}
