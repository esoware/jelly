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
    /// `None` for a pass that had no address to read.
    pub tip_height: Option<u64>,
    /// For a chain that is read block by block from the wallet's birthday, which can take hours.
    pub blocks_left: Option<u64>,
    /// False while any of a watched address's history is still unread. Only a finished pass's
    /// counts.
    pub is_history_complete: bool,
}

impl ChainSyncProgress {
    pub const fn at_tip(chain: ChainId, tip: u64, is_history_complete: bool) -> Self {
        Self { chain, tip_height: Some(tip), blocks_left: None, is_history_complete }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceUpdate {
    pub address_id: i64,
    pub asset: AssetId,
    pub balance: Amount,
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
    TxConfirmed(TxId),
    /// Lossless and in order. A reorganization removed the block of every row this wallet has of it.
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
