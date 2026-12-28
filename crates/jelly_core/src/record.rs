use crate::amount::Amount;
use crate::asset::AssetId;
use crate::token::clean_label;
use crate::txid::TxId;
use crate::wire_enum;

const MAX_REFERENCE_CHARS: usize = 1024;

/// A comment or destination tag as history keeps it.
pub fn clean_reference(text: &str) -> String {
    clean_label(text, MAX_REFERENCE_CHARS).unwrap_or_default()
}

pub fn confirmations(height: Option<u64>, tip: u64) -> u32 {
    match height {
        None => 0,
        Some(mined) if mined > tip => 1,
        Some(mined) => u32::try_from((tip - mined).saturating_add(1)).unwrap_or(u32::MAX),
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum TxDirection {
        Incoming => "incoming",
        Outgoing => "outgoing",
        SelfTransfer => "self",
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum TxOutcome {
        Success => "success",
        /// Moved nothing, but may still have paid its fee.
        Failed => "failed",
        /// Never ran and paid nothing.
        Replaced => "replaced",
        Unknown => "unknown",
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum TxDetection {
        Full => "full",
        BalanceDelta => "balance_delta",
    }
}

wire_enum! {
    /// A contract call that moves nothing itself, which history names by what it allows.
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum TxCall {
        /// Lets another address move tokens, now or later.
        Approval => "approval",
        /// Takes that permission back.
        Revocation => "revocation",
    }
}

/// How much of a transaction a record was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TxSource {
    /// What one list or lookup says, which can leave out what another says.
    Partial,
    /// A payment that no mempool or block shows, such as one just sent. It can name the whole
    /// amount and an estimated fee under one address, so it changes nothing that was read already.
    Broadcast,
    /// What a token call asked for, which the transfers it logged can differ from. A stored row
    /// keeps its amount, direction, and counterparty unless the call reverted.
    Call,
    /// The whole transaction, so a missing fee is one this row doesn't carry, not one still
    /// unknown.
    Whole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TxHeight {
    Unknown,
    /// Only about when it was mined, since the provider names no block. A stored row keeps the
    /// height it has.
    StandIn(u64),
    Block(u64),
}

impl TxHeight {
    pub const fn value(self) -> Option<u64> {
        match self {
            Self::Unknown => None,
            Self::StandIn(height) | Self::Block(height) => Some(height),
        }
    }
}

/// The pending transaction whose place another one was sent to take. Only one of the two can
/// confirm.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReplacedTx {
    pub txid: TxId,
    /// Nobody gets paid in its place.
    pub is_canceled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct TxRecord {
    pub txid: TxId,
    pub asset: AssetId,
    pub address_id: i64,
    pub direction: TxDirection,
    pub outcome: TxOutcome,
    pub amount: Amount,
    pub fee: Option<Amount>,
    /// Never persisted.
    pub source: TxSource,
    /// Native-asset deposit for a token account the transfer opened. Held there, not spent.
    pub rent: Option<Amount>,
    pub counterparty: Option<String>,
    /// The parent, when this is a child-pays-for-parent speed-up that moves nothing else.
    pub pays_for: Option<TxId>,
    /// False when it moves something a speed-up doesn't, so a stored `pays_for` goes. Never
    /// persisted.
    pub can_be_speed_up: bool,
    /// A balance-delta placeholder of the same address and asset that this transaction accounts
    /// for. Never persisted. Writing the record deletes it.
    pub replaces: Option<TxId>,
    pub height: TxHeight,
    pub replaced: Option<ReplacedTx>,
    /// The comment or destination tag it carries, empty when it was read and carries none. A
    /// stranger can write anything here.
    pub reference: Option<String>,
    /// `None` too when nobody read the call.
    pub call: Option<TxCall>,
    /// Unix seconds of the block, of the first sighting while unmined, or of the pass that saw an
    /// unexplained change of a balance.
    pub timestamp: Option<i64>,
    /// Never persisted. Derived at read time from the tip.
    pub confirmations: u32,
    pub detection: TxDetection,
}

impl TxRecord {
    pub const fn builder(
        asset: AssetId,
        address_id: i64,
        txid: TxId,
        direction: TxDirection,
        amount: Amount,
    ) -> TxRecordBuilder {
        TxRecordBuilder {
            record: Self {
                txid,
                asset,
                address_id,
                direction,
                outcome: TxOutcome::Success,
                amount,
                fee: None,
                source: TxSource::Partial,
                rent: None,
                counterparty: None,
                pays_for: None,
                can_be_speed_up: true,
                replaces: None,
                height: TxHeight::Unknown,
                replaced: None,
                reference: None,
                call: None,
                timestamp: None,
                confirmations: 0,
                detection: TxDetection::Full,
            },
        }
    }
}

#[derive(Debug, Clone)]
#[must_use]
pub struct TxRecordBuilder {
    record: TxRecord,
}

impl TxRecordBuilder {
    pub const fn fee(mut self, fee: Amount) -> Self {
        self.record.fee = Some(fee);
        self
    }

    pub const fn source(mut self, source: TxSource) -> Self {
        self.record.source = source;
        self
    }

    pub const fn rent(mut self, rent: Amount) -> Self {
        self.record.rent = Some(rent);
        self
    }

    pub fn counterparty(mut self, counterparty: impl Into<String>) -> Self {
        self.record.counterparty = Some(counterparty.into());
        self
    }

    pub fn pays_for(mut self, txid: TxId) -> Self {
        self.record.pays_for = Some(txid);
        self
    }

    pub const fn not_a_speed_up(mut self) -> Self {
        self.record.can_be_speed_up = false;
        self
    }

    pub fn confirmed_at(mut self, height: u64, unix_secs: Option<i64>, tip: u64) -> Self {
        self.record.height = TxHeight::Block(height);
        self.record.timestamp = unix_secs;
        self.record.confirmations = confirmations(Some(height), tip);
        self
    }

    /// For a provider that doesn't name the block.
    pub fn confirmed_near(mut self, height: u64, unix_secs: Option<i64>, tip: u64) -> Self {
        self = self.confirmed_at(height, unix_secs, tip);
        self.record.height = TxHeight::StandIn(height);
        self
    }

    pub const fn seen_at(mut self, unix_secs: i64) -> Self {
        self.record.timestamp = Some(unix_secs);
        self
    }

    pub fn replaced(mut self, replaced: Option<ReplacedTx>) -> Self {
        self.record.replaced = replaced;
        self
    }

    /// An empty `text` says that it carries none.
    pub fn reference(mut self, text: &str) -> Self {
        self.record.reference = Some(clean_reference(text));
        self
    }

    pub const fn call(mut self, call: Option<TxCall>) -> Self {
        self.record.call = call;
        self
    }

    pub const fn outcome(mut self, outcome: TxOutcome) -> Self {
        self.record.outcome = outcome;
        self
    }

    pub const fn detection(mut self, detection: TxDetection) -> Self {
        self.record.detection = detection;
        self
    }

    pub fn build(self) -> TxRecord {
        self.record
    }
}
