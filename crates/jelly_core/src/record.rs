use crate::amount::Amount;
use crate::asset::AssetId;
use crate::token::clean_label;
use crate::txid::TxId;
use crate::wire_enum;

/// A comment or destination tag as history keeps it.
pub fn clean_reference(text: &str) -> String {
    clean_label(text, 1024).unwrap_or_default()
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
    /// Read from the whole transaction, so a missing fee is one this row doesn't carry, not one
    /// still unknown. Never persisted.
    pub is_whole: bool,
    /// Read from what a token call asked for, which the transfers it logged can differ from. A
    /// stored row keeps its amount, direction, and counterparty unless the call reverted. Never
    /// persisted.
    pub is_from_call: bool,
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
    pub height: Option<u64>,
    /// The height is only the tip when this was read, since the provider names no block. A stored
    /// row keeps the height it has. Never persisted.
    pub has_stand_in_height: bool,
    pub replaced: Option<ReplacedTx>,
    /// The comment or destination tag it carries, empty when it was read and carries none.
    pub reference: Option<String>,
    pub call: Option<TxCall>,
    /// Unix seconds of the block, or of the first sighting while unmined.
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
                is_whole: false,
                is_from_call: false,
                rent: None,
                counterparty: None,
                pays_for: None,
                can_be_speed_up: true,
                replaces: None,
                height: None,
                has_stand_in_height: false,
                replaced: None,
                reference: None,
                call: None,
                timestamp: None,
                confirmations: 0,
                detection: TxDetection::Full,
            },
        }
    }

    /// A send that no mempool or block shows. It can name the whole amount and an estimated fee
    /// under one address, so it changes nothing that was read already.
    pub fn is_only_broadcast(&self) -> bool {
        self.detection == TxDetection::Full
            && self.outcome == TxOutcome::Unknown
            && self.height.is_none()
            && !self.is_whole
            && !self.is_from_call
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

    pub const fn whole(mut self) -> Self {
        self.record.is_whole = true;
        self
    }

    pub const fn read_from_call(mut self) -> Self {
        self.record.is_from_call = true;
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
        // The database can't hold a larger one.
        self.record.height = i64::try_from(height).is_ok().then_some(height);
        self.record.timestamp = unix_secs;
        self.record.confirmations = confirmations(self.record.height, tip);
        self
    }

    pub const fn stand_in_height(mut self) -> Self {
        self.record.has_stand_in_height = true;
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
