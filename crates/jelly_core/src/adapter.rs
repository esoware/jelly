use std::fmt;
use std::future::pending;
use std::ops::RangeInclusive;

use async_trait::async_trait;
use zeroize::Zeroizing;

use crate::address::{Address, WatchedAddress};
use crate::clock::Deadline;
use crate::error::ChainError;
use crate::event::{ChainSyncProgress, EventSink};
use crate::fee::{FeeQuote, FeeSelection};
use crate::secret::KeyMaterial;
use crate::send::{SignedTx, TxRequest, UnsignedTx};
use crate::token::TokenReader;
use crate::txid::TxId;

#[async_trait]
pub trait ChainAdapter: Send + Sync + fmt::Debug {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError>;

    /// Concurrent calls wait their turn. Emits in-flight progress only, and the engine
    /// publishes the returned final progress.
    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError>;

    /// Resolves on node activity that warrants an early sync, possibly spuriously.
    ///
    /// Must be cancellation-safe, since the engine races it against the poll timer. A failing
    /// listener must back off instead of spinning.
    async fn wait_activity(&self) {
        pending::<()>().await;
    }

    /// The user asked for a sync, so the next pass reads what a slower timer would put off. Doesn't
    /// wait for a pass that is running.
    fn hurry(&self) {}

    /// Prices `request.fee` and every other level, reading the market as
    /// [`ChainAdapter::build_tx`] would.
    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError>;

    /// Must decode everything the user authorizes in the preview.
    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError>;

    /// No network access. `keys` matches `tx.preview.from` in order, and none may be retained.
    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError>;

    /// One attempt, on the first endpoint that takes the bytes. A refusal is
    /// [`ChainError::Rejected`] only when it proves the transaction is in no mempool. An
    /// ambiguous failure keeps the reservations and is [`ChainError::Unresolved`]. Any other error
    /// means no node can have the transaction, from this attempt or an earlier one.
    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError>;

    /// The secret that proves what the wallet's own `txid` paid an address, on a chain that hides
    /// it. `None` for a transaction whose secret the wallet doesn't have.
    fn tx_key(&self, _txid: &TxId) -> Option<Zeroizing<String>> {
        None
    }

    fn fee_bump(&self) -> Option<&dyn FeeBump> {
        None
    }

    fn tx_cancel(&self) -> Option<&dyn TxCancel> {
        None
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        None
    }

    fn subaddresses(&self) -> Option<&dyn Subaddresses> {
        None
    }

    fn script_probe(&self) -> Option<&dyn ScriptProbe> {
        None
    }

    fn resender(&self) -> Option<&dyn Resender> {
        None
    }

    /// `Some` exactly where the spec has search paths.
    fn address_search(&self) -> Option<&dyn AddressSearch> {
        None
    }

    /// `Some` exactly where the spec has tokens.
    fn token_reader(&self) -> Option<&dyn TokenReader> {
        None
    }
}

pub fn sole_key(keys: &[KeyMaterial]) -> Result<&KeyMaterial, ChainError> {
    match keys {
        [key] => Ok(key),
        _ => Err(ChainError::signing("a transaction from one address takes one key")),
    }
}

/// Replace-by-fee, or child-pays-for-parent where nodes relay no replacements.
///
/// - Quotes and selections use the chain's own fee units.
/// - Only the price comes from `fee`. Everything else comes from the original transaction,
///   including reserved inputs, nonce, and change.
/// - Every level meets the network's minimum for a bump. A custom price below it is rejected,
///   never raised.
#[async_trait]
pub trait FeeBump: Send + Sync + fmt::Debug {
    async fn quote_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError>;

    async fn build_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError>;
}

/// Replaces an unconfirmed transaction with one that pays nobody else.
///
/// It moves nothing, or everything the original spends back to the wallet.
///
/// The rules of [`FeeBump`] apply.
#[async_trait]
pub trait TxCancel: Send + Sync + fmt::Debug {
    async fn quote_cancel(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError>;

    async fn build_cancel(&self, txid: &TxId, fee: &FeeSelection)
    -> Result<UnsignedTx, ChainError>;
}

/// A chain with a `ReservationSlot` persists reservations before broadcast. Other UTXO chains
/// hold them in memory.
#[async_trait]
pub trait PendingTracker: Send + Sync + fmt::Debug {
    /// Call only when the transaction can never land, never after an ambiguous broadcast
    /// failure.
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError>;
}

/// For chains where other wallets hold one key under several flavors, as TON wallets do
/// across contract versions.
#[async_trait]
pub trait ScriptProbe: Send + Sync + fmt::Debug {
    /// Returns those with a balance, a deployed contract, or any history.
    async fn used(&self, addresses: &[Address]) -> Result<Vec<Address>, ChainError>;

    /// Hands out each one as it is found, so a caller that stops waiting keeps those.
    async fn find_used(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        self.used(addresses).await?.into_iter().for_each(found);
        Ok(())
    }

    /// Whether to look after deriving an address too, and not only after importing a key. Looking
    /// takes time and shows a server which addresses belong together.
    fn should_check_derived_keys(&self) -> bool {
        true
    }
}

/// For a chain whose passes never send a payment again by themselves, since the user may have paid
/// another way meanwhile.
#[async_trait]
pub trait Resender: Send + Sync + fmt::Debug {
    /// The wallet's own payments that no server has shown for about ten minutes. One that a server
    /// took is listed within seconds.
    fn unseen(&self) -> Vec<UnseenTx>;

    /// Offers the stored payment to servers again.
    ///
    /// Whatever they answer, the wallet goes on following it, since an earlier attempt may have
    /// reached one that still has it.
    async fn resend(&self, txid: &TxId) -> Result<(), ChainError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnseenTx {
    pub txid: TxId,
    /// False without a copy of it, or once the wallet has sent another payment in its place.
    pub can_resend: bool,
}

/// Tells which addresses of a phrase another wallet used, once the user asks for them.
///
/// It isn't a [`ScriptProbe`], which looks on its own after every address the wallet adds.
#[async_trait]
pub trait AddressSearch: Send + Sync + fmt::Debug {
    /// How many addresses in a row have to be unused before nothing more is expected after them,
    /// which is also the most one call asks about. BIP-44's figure, unless servers answer slowly.
    fn gap_limit(&self) -> u32 {
        20
    }

    /// Hands out each address that holds or ever held something as it is found, so a caller that
    /// stops waiting keeps those. After an error the rest are unknown.
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError>;
}

#[async_trait]
pub trait Subaddresses: Send + Sync + fmt::Debug {
    /// Restarts the scan from the birthday if the window grows.
    async fn register_window(&self, major: u32, minor: u32) -> Result<(), ChainError>;

    /// The subaddresses paid so far that were never in the watch set, by account, with those
    /// below them. One that left the watch set again isn't among them.
    fn unlisted(&self) -> Vec<(u32, RangeInclusive<u32>)> {
        Vec::new()
    }
}
