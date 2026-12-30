use jelly_core::TxPayload;
use serde::{Deserialize, Serialize};

use crate::error::XrpError;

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
    pub(crate) fn of(payload: &TxPayload) -> Result<&Self, XrpError> {
        payload.read().ok_or(XrpError::Invalid("The XRP payment is not valid. Build it again."))
    }
}
