use std::fmt;

use async_trait::async_trait;

use crate::amount::Amount;
use crate::asset::AssetId;
use crate::chain::ChainId;
use crate::record::TxRecord;
use crate::txid::TxId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainSyncProgress {
    chain: ChainId,
    synced_height: Option<u64>,
    tip_height: Option<u64>,
}

impl ChainSyncProgress {
    pub const fn new(chain: ChainId) -> Self {
        Self { chain, synced_height: None, tip_height: None }
    }

    #[must_use]
    pub const fn with_heights(mut self, synced: Option<u64>, tip: Option<u64>) -> Self {
        self.synced_height = synced;
        self.tip_height = tip;
        self
    }

    pub const fn chain(self) -> ChainId {
        self.chain
    }

    pub const fn synced_height(self) -> Option<u64> {
        self.synced_height
    }

    pub const fn tip_height(self) -> Option<u64> {
        self.tip_height
    }

    #[cfg(feature = "test-util")]
    pub const fn is_complete(self) -> bool {
        matches!((self.synced_height, self.tip_height), (Some(synced), Some(tip)) if synced == tip)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceUpdate {
    pub address_id: i64,
    pub asset: AssetId,
    pub balance: Amount,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxConfirmation {
    pub txid: TxId,
    pub confirmations: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletEvent {
    /// Coalesced by `(address_id, asset)`.
    BalanceChanged(BalanceUpdate),
    /// Lossless and in order. Adapters emit every transaction they read, and the engine
    /// passes on only those the store never held.
    TxDetected(TxRecord),
    /// Only the engine publishes it.
    TxUpdated(TxRecord),
    /// Lossless and in order.
    TxConfirmed(TxConfirmation),
    /// Coalesced by chain.
    SyncProgress(ChainSyncProgress),
}

#[async_trait]
pub trait EventSink: Send + Sync + fmt::Debug {
    /// Waits for room. For events that must not be dropped.
    async fn emit(&self, event: WalletEvent);

    /// Drops the event when the sink is full. For events the pump coalesces anyway.
    fn try_emit(&self, event: WalletEvent);
}
