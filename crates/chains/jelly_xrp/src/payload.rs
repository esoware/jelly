use jelly_core::TxPayload;
use serde::{Deserialize, Serialize};

use crate::address::classic_account;
use crate::config::{MAX_DELETION_FEE_DROPS, MAX_DROPS, MAX_FEE_DROPS, VALIDITY_LEDGERS};
use crate::error::XrpError;

const INVALID_PAYMENT: &str = "The XRP payment is not valid. Build it again.";

jelly_core::wire_enum! {
    pub(crate) enum SendKind {
        Payment => "payment",
        AccountDelete => "account_delete",
    }
}

/// Stored in the `xrp.sends` reservation, so the field names are a disk format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payment {
    pub(crate) kind: SendKind,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) destination_tag: Option<u32>,
    /// A deletion pays whatever the account holds when applied, so this is a build-time estimate.
    pub(crate) amount_drops: u64,
    pub(crate) fee_drops: u64,
    pub(crate) sequence: u32,
    pub(crate) first_ledger: u32,
    pub(crate) last_ledger: u32,
    pub(crate) reserve_drops: u64,
    pub(crate) base_reserve_drops: u64,
    pub(crate) is_activation: bool,
}

impl Payment {
    pub(crate) fn validate(&self) -> Result<(), XrpError> {
        let is_kind_consistent = match self.kind {
            SendKind::Payment => self.fee_drops <= MAX_FEE_DROPS,
            SendKind::AccountDelete => {
                self.fee_drops <= MAX_DELETION_FEE_DROPS
                    && self.reserve_drops == 0
                    && !self.is_activation
            }
        };
        if classic_account(&self.from).is_none()
            || classic_account(&self.to).is_none()
            || self.from == self.to
            || !is_kind_consistent
            || self.amount_drops == 0
            || self.amount_drops > MAX_DROPS
            || self.fee_drops == 0
            || self.base_reserve_drops == 0
            || self.base_reserve_drops > MAX_DROPS
            || self.sequence == 0
            || self.first_ledger > self.last_ledger
            || self.last_ledger - self.first_ledger >= VALIDITY_LEDGERS
        {
            return Err(XrpError::Invalid(INVALID_PAYMENT));
        }
        Ok(())
    }

    pub(crate) fn encode(&self) -> TxPayload {
        TxPayload::from_bytes(serde_json::to_vec(self).expect("a payment serializes"))
    }

    pub(crate) fn decode(payload: &TxPayload) -> Result<Self, XrpError> {
        let payment: Self = serde_json::from_slice(payload.as_bytes())
            .map_err(|_| XrpError::Invalid(INVALID_PAYMENT))?;
        payment.validate()?;
        Ok(payment)
    }
}
