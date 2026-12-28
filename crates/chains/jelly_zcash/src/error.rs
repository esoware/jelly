use jelly_core::{AddressError, Amount, AssetId, ChainError, ClockError, CoreError, KeyError};
use jelly_net::NetError;

use crate::config::{CHAIN, DUST_ZAT};
use crate::payload::HeldCoins;
use crate::preview::zec;

/// zcashd's `RPC_DESERIALIZATION_ERROR`, which Zebra answers with too.
const DESERIALIZATION_ERROR: i64 = -22;

#[derive(Debug, thiserror::Error)]
pub enum ZcashError {
    #[error(transparent)]
    Net(#[from] NetError),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("the Zcash payment expired before it was sent")]
    Expired,
    #[error(transparent)]
    Address(#[from] AddressError),
    #[error("the Zcash endpoint returned inconsistent data")]
    Protocol,
    #[error("insufficient spendable Zcash")]
    Funds { needed_zat: u64, available_zat: u64 },
    #[error(
        "The amount of {} is below the minimum output amount of {}.",
        zec(*amount_zat),
        zec(DUST_ZAT)
    )]
    Dust { amount_zat: u64 },
    #[error(
        "The fee of {} is below the ZIP 317 fee of {} for this payment.",
        zec(*fee_zat),
        zec(*minimum_zat)
    )]
    FeeBelowMinimum { fee_zat: u64, minimum_zat: u64 },
    #[error(
        "The fee can be at most {} for this payment. A higher fee confirms no sooner.",
        zec(*maximum_zat)
    )]
    FeeAboveMaximum { maximum_zat: u64 },
    #[error("{}", reasons(.0))]
    Held(HeldCoins),
    #[error("Zcash key operation failed")]
    Key(#[from] KeyError),
    #[error("Zcash state storage failed")]
    Storage(#[from] CoreError),
    #[error("the system clock is unusable")]
    Clock(#[from] ClockError),
    #[error("internal: {0}")]
    Internal(&'static str),
}

impl ZcashError {
    /// No node can have the payment. One that refuses it for anything but its encoding can keep it
    /// and try again by itself.
    pub(crate) const fn is_unsent(&self) -> bool {
        matches!(self, Self::Net(NetError::Rpc { code: DESERIALIZATION_ERROR, .. }))
            || matches!(self, Self::Net(inner) if inner.is_unsent())
    }
}

fn reasons(held: &HeldCoins) -> String {
    let HeldCoins { unconfirmed, rewards, in_pubkey_outputs } = *held;
    [
        (
            unconfirmed,
            "comes from payments that are not confirmed yet. Send it once they confirm.",
        ),
        (
            rewards,
            "is mining rewards, which Jelly cannot send. To move them, restore this wallet in one that can shield coins.",
        ),
        (in_pubkey_outputs, "is in pay-to-pubkey outputs, an old type that Jelly cannot spend."),
    ]
    .into_iter()
    .filter(|(amount, _)| !amount.is_zero())
    .map(|(amount, reason)| format!("{} of the balance {reason}", CHAIN.format_amount(amount)))
    .collect::<Vec<String>>()
    .join(" ")
}

impl From<ZcashError> for ChainError {
    fn from(error: ZcashError) -> Self {
        match error {
            ZcashError::Net(source) => source.into(),
            ZcashError::Expired => Self::Expired,
            error @ (ZcashError::Invalid(_)
            | ZcashError::Address(_)
            | ZcashError::Dust { .. }
            | ZcashError::FeeBelowMinimum { .. }
            | ZcashError::FeeAboveMaximum { .. }
            | ZcashError::Held(_)) => Self::invalid_input(error),
            error @ ZcashError::Protocol => Self::rpc(error),
            ZcashError::Funds { needed_zat, available_zat } => Self::InsufficientFunds {
                asset: AssetId::Native(CHAIN),
                needed: Amount::from(needed_zat),
                available: Amount::from(available_zat),
            },
            ZcashError::Key(source) => Self::internal("Zcash key operation failed", source),
            ZcashError::Storage(source) => source.into(),
            ZcashError::Clock(source) => Self::internal("Zcash clock", source),
            ZcashError::Internal(context) => Self::internal_without_source(context),
        }
    }
}
