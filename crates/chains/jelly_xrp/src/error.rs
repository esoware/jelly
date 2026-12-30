use jelly_core::{Amount, ChainError, ClockError, CoreError, FailureKind, KeyError};
use jelly_net::NetError;

use crate::config::{MAX_FEE_DROPS, XRP};
use crate::preview::xrp_text;

#[derive(Debug, thiserror::Error)]
pub enum XrpError {
    #[error(transparent)]
    Net(#[from] NetError),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("the XRP node returned an invalid response")]
    Protocol,
    #[error("Wait for the pending XRP payment to finish before sending again.")]
    Busy,
    #[error("insufficient XRP after the account reserve")]
    Funds { needed_drops: u64, available_drops: u64 },
    #[error(
        "This XRP account must keep a reserve of {}. You can send at most {}.",
        xrp_text(*reserve_drops),
        xrp_text(*sendable_drops)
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
    #[error("the system clock is unusable")]
    Clock(#[from] ClockError),
    #[error("internal: {0}")]
    Internal(&'static str),
}

impl XrpError {
    pub(crate) fn is_missing_ledgers(&self) -> bool {
        matches!(self, Self::Net(NetError::AllFailed { attempts, .. })
            if attempts.iter().all(|attempt| attempt.kind == FailureKind::MissingData))
    }

    /// No server has the payment or may still relay it. rippled can hold one that it refused for
    /// now, which reads as a rate limit.
    pub(crate) fn is_unsent(&self) -> bool {
        matches!(self, Self::Net(error) if error.is_unsent()
            && !matches!(error, NetError::AllFailed { attempts, .. }
                if attempts.iter().any(|attempt| attempt.kind == FailureKind::RateLimited)))
    }
}

impl From<XrpError> for ChainError {
    fn from(error: XrpError) -> Self {
        match error {
            XrpError::Net(source) => source.into(),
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
            XrpError::Clock(source) => Self::internal("XRP clock", source),
            XrpError::Internal(context) => Self::internal_without_source(context),
        }
    }
}
