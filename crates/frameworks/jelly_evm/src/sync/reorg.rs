use std::mem;
use std::ops::RangeInclusive;

use alloy::primitives::B256;
use jelly_core::{TxConfirmation, TxId, TxRecord, WalletEvent};

use super::{PassInputs, TARGET};
use crate::cursor::{Newest, ScanCursor};

pub(super) fn positions_of<'a>(records: impl Iterator<Item = &'a TxRecord>) -> Vec<Newest> {
    records
        .filter_map(|record| {
            Some(Newest { height: record.height?, txid: record.txid.value().parse().ok()? })
        })
        .collect()
}

/// Reports the transactions a reorganization has removed since an earlier read found them near the
/// tip, and returns their txids.
///
/// `listed`, a new read of the blocks in `read`, leaves such a transaction out, and a node that has
/// those blocks finds it in none.
pub(super) async fn drop_reorganized(
    inputs: &PassInputs<'_>,
    cursor: &mut ScanCursor,
    read: RangeInclusive<u64>,
    listed: Vec<Newest>,
    tip: u64,
) -> Vec<B256> {
    let (missing, mut newest): (Vec<Newest>, Vec<Newest>) = mem::take(&mut cursor.newest)
        .into_iter()
        .filter(|known| !listed.iter().any(|row| row.txid == known.txid))
        .partition(|known| read.contains(&known.height));
    let mut removed = Vec::new();
    if let Some(highest) = missing.iter().map(|known| known.height).max() {
        let txids: Vec<B256> = missing.iter().map(|known| known.txid).collect();
        match inputs.in_time(inputs.client.unmined(&txids, highest)).await {
            None => {}
            Some(Ok(unmined)) => removed = unmined,
            Some(Err(error)) => tracing::warn!(
                target: TARGET,
                %error,
                "a transaction missing from its block could not be checked and keeps its height"
            ),
        }
    }
    for txid in &removed {
        tracing::warn!(target: TARGET, %txid, "a reorganization removed a recorded transaction");
        let txid = TxId::new(inputs.params.chain, txid.to_string());
        let dropped = TxConfirmation { txid, confirmations: 0 };
        inputs.events.emit(WalletEvent::TxConfirmed(dropped)).await;
    }
    newest.extend(missing.into_iter().filter(|known| !removed.contains(&known.txid)));
    newest.extend(listed);
    let overlap = inputs.params.rescan_overlap_blocks();
    newest.retain(|known| known.height.saturating_add(overlap) > tip);
    newest.sort_unstable();
    newest.dedup();
    cursor.newest = newest;
    removed
}
