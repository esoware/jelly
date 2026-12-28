use serde::Serialize;

use crate::amount::Amount;

/// What a payment link names, whether or not the wallet carries it.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestedAsset {
    Native,
    Token {
        /// In its one spelling, as `ChainEntry::token_contract` gives it.
        contract: String,
    },
}

/// A bare address, or all that a payment link asks for.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequest {
    /// In its one spelling, without the tag that an XRP X-address carries.
    pub address: String,
    /// `None` when the link leaves it open, as a link without an amount does.
    pub asset: Option<RequestedAsset>,
    /// In base units of `asset`, and never zero.
    pub amount: Option<Amount>,
    pub destination_tag: Option<u32>,
    /// Never empty. Whoever is paid can need it to credit the payment.
    pub comment: Option<String>,
    /// The payment must not go through later.
    pub expires_at_unix_secs: Option<i64>,
}

impl PaymentRequest {
    pub fn to(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            asset: None,
            amount: None,
            destination_tag: None,
            comment: None,
            expires_at_unix_secs: None,
        }
    }

    /// Asks for the coin only with an amount, since a plain address code is a link too.
    #[must_use]
    pub fn of_coin(mut self, amount: Option<Amount>) -> Self {
        self.asset = amount.map(|_| RequestedAsset::Native);
        self.amount = amount;
        self
    }
}
