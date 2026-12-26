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

impl ChainSyncProgress {
    pub fn at_tip(chain: ChainId, tip: u64, is_history_complete: bool) -> Self {
        Self {
            chain,
            synced_height: is_history_complete.then_some(tip),
            tip_height: Some(tip),
            is_history_complete,
        }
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

/// A transaction the address holds no native-asset row for. One is left from before the wallet
/// carried the token it moved, or from a block a reorg removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxRetraction {
    pub address_id: i64,
    pub txid: TxId,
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
    /// Lossless and in order. A reorganization removed the block of every row the transaction has.
    TxDropped(TxId),
    /// Lossless and in order. Repeated whenever the transaction is read again.
    TxRetracted(TxRetraction),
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
