use std::fmt;

use async_trait::async_trait;

use crate::amount::Amount;
use crate::asset::AssetId;
use crate::chain::ChainId;
use crate::record::TxRecord;
use crate::txid::TxId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainSyncProgress {
    pub chain: ChainId,
    pub synced_height: Option<u64>,
    pub tip_height: Option<u64>,
    /// False while any of a watched address's history is still unread. The heights can't say so,
    /// because some adapters reach the tip before they walk back. Only a finished pass's counts.
    pub is_history_complete: bool,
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
