use std::mem;
use std::ops::RangeInclusive;

use alloy::primitives::B256;
use jelly_core::{TxId, TxRecord, WalletEvent};

use super::{PassInputs, TARGET};
use crate::cursor::{Newest, ScanCursor};
use crate::rpc::Receipt;

pub(super) fn positions_of<'a>(records: impl Iterator<Item = &'a TxRecord>) -> Vec<Newest> {
    records
        .filter_map(|record| {
            Some(Newest { height: record.height.value()?, txid: record.txid.value().parse().ok()? })
        })
        .collect()
}

/// `listed` is a new read of the blocks in `read`. A transaction it leaves out counts as removed
/// only once a node that has those blocks finds it in none.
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
        match inputs.in_time(inputs.client.receipts(&txids, highest)).await {
            None => {}
            Some(Ok(receipts)) => {
                let has_block = |receipt: &Receipt| receipt.landing().is_some();
                let found = txids.into_iter().zip(receipts);
                removed = found
                    .filter(|(_, receipt)| !receipt.as_ref().is_some_and(has_block))
                    .map(|(txid, _)| txid)
                    .collect();
            }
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
        inputs.events.emit(WalletEvent::TxDropped(txid)).await;
    }
    newest.extend(missing.into_iter().filter(|known| !removed.contains(&known.txid)));
    newest.extend(listed);
    let overlap = inputs.params.rescan_overlap_blocks();
    // The walk reads a gap later, and only then does it find what went missing there.
    newest.retain(|known| {
        known.height.saturating_add(overlap) > tip || cursor.frontiers.is_in_gap(known.height)
    });
    newest.sort_unstable();
    newest.dedup();
    cursor.newest = newest;
    removed
}
