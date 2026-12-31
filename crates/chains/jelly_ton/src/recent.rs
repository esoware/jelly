use std::collections::BTreeMap;
use std::time::Duration;

use jelly_core::{Amount, Moment, Token};
use tonlib_core::types::TonAddress;

use crate::client::Account;
use crate::payload::Payment;

/// For what a payment's source holds.
pub(crate) const SOURCE_KEPT: Duration = Duration::from_secs(15);
pub(crate) const KEPT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub(crate) tip: u64,
    pub(crate) account: Account,
    /// When a node named its newest block. What is read at that block later is as old.
    pub(crate) read_at: Moment,
}

#[derive(Debug, Clone)]
pub(crate) struct NamedWallet {
    pub(crate) address: TonAddress,
    pub(crate) read_at: Moment,
}

/// What a jetton wallet can send.
#[derive(Debug, Clone)]
pub(crate) struct Holding {
    pub(crate) wallet: TonAddress,
    pub(crate) code: String,
    pub(crate) lt: u64,
    pub(crate) balance: Amount,
    pub(crate) read_at: Moment,
}

#[derive(Debug, Clone)]
pub(crate) struct Recipient {
    pub(crate) address: TonAddress,
    pub(crate) is_active: bool,
    pub(crate) code: String,
    pub(crate) read_at: Moment,
}

#[derive(Debug, Clone)]
pub(crate) struct Estimate {
    /// The [`Payment::fee_basis`] it was made for.
    pub(crate) basis: Payment,
    pub(crate) fee_nanogram: u64,
    pub(crate) read_at: Moment,
}

/// TON Center answers one request every 1.1 seconds without a key, so a quote, its edits, and the
/// review share what was just read.
#[derive(Debug, Default)]
pub(crate) struct Recent {
    pub(crate) heads: BTreeMap<i64, Head>,
    /// Only what a payment asked for. A pass can go by what a master named days ago.
    pub(crate) wallets: BTreeMap<(i64, Token), NamedWallet>,
    pub(crate) holdings: BTreeMap<(i64, Token), Holding>,
    pub(crate) recipient: Option<Recipient>,
    pub(crate) estimate: Option<Estimate>,
}
