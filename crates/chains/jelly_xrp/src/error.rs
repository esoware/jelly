use jelly_core::{Amount, ChainError, ClockError, CoreError, FailureKind, KeyError, SendBookError};
use jelly_net::NetError;

use crate::config::{MAX_FEE_DROPS, XRP};
use crate::preview::xrp_text;

#[derive(Debug, thiserror::Error)]
pub enum XrpError {
    #[error(transparent)]
    Net(#[from] NetError),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("the XRP payment expired before it was sent")]
    Expired,
    #[error("the XRP node returned an invalid response")]
    Protocol,
    #[error("Wait for the pending XRP payment to finish before sending again.")]
    Busy,
    #[error("insufficient XRP for the payment and its fee")]
    Funds { needed_drops: u64, available_drops: u64 },
    #[error(
        "XRP accounts must keep a reserve, which is {} for yours. {}",
        xrp_text(*reserve_drops),
        sendable_text(*sendable_drops)
    )]
    Reserve { reserve_drops: u64, sendable_drops: u64 },
    #[error(
        "The fee of {} is below the network minimum of {}.",
        xrp_text(*fee_drops),
        xrp_text(*minimum_drops)
    )]
    FeeBelowMinimum { fee_drops: u64, minimum_drops: u64 },
    #[error("The fee can be at most {}.", xrp_text(MAX_FEE_DROPS))]
    FeeAboveMaximum,
    #[error("XRP signing failed")]
    Key(#[from] KeyError),
    #[error("XRP state storage failed")]
    Storage(#[from] CoreError),
    #[error(transparent)]
    Sends(#[from] SendBookError),
    #[error("the system clock is unusable")]
    Clock(#[from] ClockError),
    #[error("internal: {0}")]
    Internal(&'static str),
}

/// Every server answered, and none keeps the ledgers asked for.
pub(crate) fn is_missing_everywhere(error: &NetError) -> bool {
    matches!(error, NetError::AllFailed { attempts, .. }
        if attempts.iter().all(|attempt| attempt.kind == FailureKind::MissingData))
}

fn sendable_text(sendable_drops: u64) -> String {
    if sendable_drops == 0 {
        String::from("Nothing is left above it to send.")
    } else {
        format!("You can send up to {}.", xrp_text(sendable_drops))
    }
}

impl XrpError {
    /// No endpoint can have acted on the request.
    pub(crate) const fn is_unsent(&self) -> bool {
        matches!(self, Self::Net(inner) if inner.is_unsent())
    }
}

impl From<XrpError> for ChainError {
    fn from(error: XrpError) -> Self {
        match error {
            XrpError::Net(source) => source.into(),
            XrpError::Expired => Self::Expired,
            error @ (XrpError::Invalid(_)
            | XrpError::Busy
            | XrpError::Reserve { .. }
            | XrpError::FeeBelowMinimum { .. }
            | XrpError::FeeAboveMaximum) => Self::invalid_input(error),
            error @ XrpError::Protocol => Self::rpc(error),
            XrpError::Funds { needed_drops, available_drops } => Self::InsufficientFunds {
                asset: XRP,
                needed: Amount::from(needed_drops),
                available: Amount::from(available_drops),
            },
            XrpError::Key(source) => Self::internal("XRP signing failed", source),
            XrpError::Storage(source) => source.into(),
            XrpError::Sends(source) => source.into(),
            XrpError::Clock(source) => Self::internal("XRP clock", source),
            XrpError::Internal(context) => Self::internal_without_source(context),
        }
    }
}
