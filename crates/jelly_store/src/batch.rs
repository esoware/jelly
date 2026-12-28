use std::collections::HashMap;
use std::collections::hash_map::Entry;

use jelly_core::{BalanceUpdate, ScanAdvance, TxRecord};

use crate::address::AddressOwner;
use crate::error::StoreError;
use crate::store::Writer;
use crate::tx::TxWrite;

/// Every write is keyed, so rescanning after a lost batch is safe.
///
/// Reservations skip the batch because `Store::reserve` must persist them before broadcast.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncBatch {
    pub txs: Vec<TxRecord>,
    pub balances: Vec<BalanceUpdate>,
    pub scans: Vec<ScanAdvance>,
}

impl SyncBatch {
    pub const fn is_empty(&self) -> bool {
        self.txs.is_empty() && self.balances.is_empty() && self.scans.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncWrites {
    /// One per record of the batch.
    pub txs: Vec<TxWrite>,
    /// Only those that differ from what was stored.
    pub balances: Vec<BalanceUpdate>,
}

impl Writer<'_> {
    /// Returning its error from the transaction rolls back the whole batch.
    pub fn apply_sync_batch(&self, batch: &SyncBatch) -> Result<SyncWrites, StoreError> {
        let SyncBatch { txs, balances, scans } = batch;
        let mut owners: HashMap<i64, AddressOwner> = HashMap::new();
        let mut writes = SyncWrites { txs: Vec::with_capacity(txs.len()), balances: Vec::new() };
        for record in txs {
            let owner = match owners.entry(record.address_id) {
                Entry::Occupied(known) => *known.get(),
                Entry::Vacant(slot) => *slot.insert(self.address_owner(record.address_id)?),
            };
            writes.txs.push(self.put_tx(record, owner)?);
        }
        for update in balances {
            if self.put_balance(update)? {
                writes.balances.push(update.clone());
            }
        }
        for advance in scans {
            self.put_scan(advance)?;
        }
        tracing::debug!(
            target: "jelly::store::sync",
            txs = txs.len(),
            balances = balances.len(),
            scans = scans.len(),
            "sync batch applied"
        );
        Ok(writes)
    }
}
