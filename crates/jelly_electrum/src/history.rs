use std::collections::HashSet;
use std::fmt::Write as _;

use bitcoin::Txid;
use bitcoin::hashes::{Hash as _, sha256};
use serde::Deserialize;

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
pub(crate) struct ListedTx {
    tx_hash: Txid,
    height: i32,
}

/// What the protocol announces for a history. `None` for an address nothing ever paid.
pub(crate) fn status_of(listed: &[ListedTx]) -> Option<String> {
    if listed.is_empty() {
        return None;
    }
    let mut preimage = String::new();
    for ListedTx { tx_hash, height } in listed {
        let _ = write!(preimage, "{tx_hash}:{height}:");
    }
    Some(sha256::Hash::hash(preimage.as_bytes()).to_string())
}

/// `ElectrumX` can list a transaction that was just mined in its block and still in the mempool.
pub(crate) fn history_of(listed: &[ListedTx]) -> Vec<HistoryEntry> {
    let mut entries: Vec<HistoryEntry> = listed
        .iter()
        .map(|tx| HistoryEntry { txid: tx.tx_hash, height: mined_height(tx.height) })
        .collect();
    entries.sort_by_key(|entry| entry.height.is_none());
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.txid));
    entries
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
