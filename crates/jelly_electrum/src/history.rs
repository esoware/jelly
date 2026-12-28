use std::collections::HashSet;

use bitcoin::Txid;
use serde::{Deserialize, Deserializer};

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
