use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;

use crate::amount::Amount;
use crate::asset::AssetId;
use crate::chain::ChainId;
use crate::record::TxRecord;
use crate::txid::TxId;
use crate::wire_enum;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainSyncProgress {
    pub chain: ChainId,
    /// `None` for a pass that had no address to read.
    pub tip_height: Option<u64>,
    /// For a chain that is read block by block from the wallet's birthday, which can take hours.
    pub blocks_left: Option<u64>,
    /// False while any of a watched address's history is still unread. The heights can't say so,
    /// because some adapters reach the tip before they walk back. Only a finished pass's counts.
    pub is_history_complete: bool,
    /// Another pass would get further at once. Unread history alone doesn't say so, since a server
    /// can refuse it. Only a finished pass's counts.
    pub is_behind: bool,
}

impl ChainSyncProgress {
    pub const fn at_tip(chain: ChainId, tip: u64, is_history_complete: bool) -> Self {
        Self {
            chain,
            tip_height: Some(tip),
            blocks_left: None,
            is_history_complete,
            is_behind: false,
        }
    }
}

wire_enum! {
    /// Why a part of a balance can't be spent now.
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum HeldReason {
        /// A payment that has too few confirmations brought it.
        Confirming => "confirming",
        /// The network locks mining rewards, and coins that left MWEB, for a number of blocks.
        Maturing => "maturing",
        /// It is on coins that also hold tokens, which Jelly never spends.
        WithTokens => "with_tokens",
        /// A payment that is on its way takes it.
        Sending => "sending",
        /// The network asks the account to keep it.
        Reserve => "reserve",
        Staked => "staked",
        /// It is in a token account of the owner other than the one Jelly sends from.
        OtherAccount => "other_account",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceUpdate {
    pub address_id: i64,
    pub asset: AssetId,
    /// With what is held.
    pub balance: Amount,
    pub held: BTreeMap<HeldReason, Amount>,
}

impl BalanceUpdate {
    pub const fn new(address_id: i64, asset: AssetId, balance: Amount) -> Self {
        Self { address_id, asset, balance, held: BTreeMap::new() }
    }

    /// Of `amount`, as much as nothing else holds already.
    #[must_use]
    pub fn holding(mut self, reason: HeldReason, amount: Amount) -> Self {
        let free = self.held.values().fold(self.balance, |left, held| left.saturating_sub(*held));
        let amount = amount.min(free);
        if !amount.is_zero() {
            self.held.insert(reason, amount);
        }
        self
    }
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
