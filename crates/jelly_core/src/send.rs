use std::any::Any;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::amount::Amount;
use crate::asset::AssetId;
use crate::chain::ChainId;
use crate::fee::FeeSelection;
use crate::txid::TxId;
use crate::wire_enum;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxDetail {
    pub label: String,
    pub value: String,
}

impl TxDetail {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self { label: label.into(), value: value.into() }
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum TxWarningKind {
        DustOutput => "dust_output",
        HighFee => "high_fee",
        DroppedChange => "dropped_change",
        AmbiguousAddress => "ambiguous_address",
        RemoteDecoys => "remote_decoys",
        AccountActivation => "account_activation",
        AccountDeletion => "account_deletion",
        RentExemption => "rent_exemption",
        Replacement => "replacement",
        ChildPays => "child_pays",
        Estimated => "estimated",
        /// Another payment of the same amount to the same recipient is still pending.
        RepeatedPayment => "repeated_payment",
        Other => "other",
    }
}

/// `message` is shown verbatim, so it's copy.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxWarning {
    pub kind: TxWarningKind,
    pub message: String,
}

impl TxWarning {
    pub fn new(kind: TxWarningKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SendAmount {
    Exact { value: Amount },
    Max,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxRequest {
    /// A UTXO chain pools their coins and returns change to the first. Every other chain
    /// takes exactly one.
    pub from_address_ids: Vec<i64>,
    /// Unvalidated, as the user typed it.
    pub to: String,
    /// XRP only. Every other chain refuses a request that carries one.
    pub destination_tag: Option<u32>,
    pub comment: Option<String>,
    /// Pays the recipient everything less the deletion fee. Needs spec support and
    /// [`SendAmount::Max`].
    pub should_delete_account: bool,
    pub asset: AssetId,
    pub amount: SendAmount,
    pub fee: FeeSelection,
    /// Overrides the next nonce where the spec allows it.
    pub nonce: Option<u64>,
    /// Hex calldata, `0x` optional, sent beside an amount of the coin where the spec allows it.
    pub data: Option<String>,
}

impl TxRequest {
    pub const fn sole_source(&self) -> Option<i64> {
        match *self.from_address_ids.as_slice() {
            [address_id] => Some(address_id),
            _ => None,
        }
    }
}

/// Only previewed data may be signed. `from` and `to` are canonical.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxPreview {
    pub chain: ChainId,
    pub asset: AssetId,
    /// In request order. Change returns to the first.
    pub from: Vec<String>,
    pub to: String,
    pub destination_tag: Option<u32>,
    pub amount: Amount,
    pub fee: Amount,
    /// Native-asset deposit to open the recipient's token account. Only the recipient can
    /// reclaim it.
    pub rent: Option<Amount>,
    pub details: Vec<TxDetail>,
    pub warnings: Vec<TxWarning>,
}

/// Opaque to everything but the adapter that produced it. Another chain of the same framework reads
/// it too, so an adapter still checks the chain.
#[derive(Clone)]
pub struct TxPayload(Arc<dyn Any + Send + Sync>);

impl TxPayload {
    pub fn new(plan: impl Any + Send + Sync) -> Self {
        Self(Arc::new(plan))
    }

    pub fn read<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

impl fmt::Debug for TxPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TxPayload(..)")
    }
}

/// After an ambiguous broadcast, resend these exact bytes rather than building another
/// payment.
#[derive(Clone, PartialEq, Eq)]
pub struct RawTx(Vec<u8>);

impl RawTx {
    pub const fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for RawTx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RawTx({} bytes)", self.0.len())
    }
}

#[derive(Debug, Clone)]
pub struct UnsignedTx {
    pub preview: TxPreview,
    pub payload: TxPayload,
}

impl UnsignedTx {
    pub const fn chain(&self) -> ChainId {
        self.preview.chain
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTx {
    pub raw: RawTx,
    pub txid: TxId,
}

impl SignedTx {
    pub const fn chain(&self) -> ChainId {
        self.txid.chain()
    }
}

#[derive(Debug, Clone)]
pub struct HeldSend<P> {
    pub payment: P,
    pub stage: SendStage,
}

/// Only `Sent` is stored.
#[derive(Debug, Clone)]
pub enum SendStage {
    Built,
    Signed(SignedTx),
    Sent(SignedTx),
}

impl<P> HeldSend<P> {
    pub const fn signed(&self) -> Option<&SignedTx> {
        match &self.stage {
            SendStage::Built => None,
            SendStage::Signed(signed) | SendStage::Sent(signed) => Some(signed),
        }
    }

    pub const fn is_sent(&self) -> bool {
        matches!(self.stage, SendStage::Sent(_))
    }
}

/// Sends whose first attempt is still out.
///
/// A pass leaves them alone. If it sent one again meanwhile, an endpoint could have the transaction
/// when the attempt itself reports that none was offered it.
#[derive(Debug, Default)]
pub struct FirstAttempts(Mutex<BTreeSet<String>>);

impl FirstAttempts {
    pub fn begin(&self, txid: &TxId) -> FirstAttempt<'_> {
        self.0.lock().insert(txid.value().to_owned());
        FirstAttempt { attempts: self, txid: txid.value().to_owned() }
    }

    pub fn is_out(&self, txid: &TxId) -> bool {
        self.0.lock().contains(txid.value())
    }
}

#[derive(Debug)]
pub struct FirstAttempt<'a> {
    attempts: &'a FirstAttempts,
    txid: String,
}

impl Drop for FirstAttempt<'_> {
    fn drop(&mut self) {
        self.attempts.0.lock().remove(&self.txid);
    }
}
