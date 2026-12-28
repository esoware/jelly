use std::error::Error as StdError;
use std::io;
use std::time::Duration;

use jelly_core::{
    BoxedSource, BuildError, ChainError, ChainId, EndpointAttempt, EndpointLabel, FailureKind,
    duration_millis,
};
use tokio::time::timeout;

use crate::endpoint::UrlRejection;
use crate::retry_after::RetryAfter;

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("{endpoint}: {}", kind.as_str())]
    Endpoint {
        endpoint: EndpointLabel,
        kind: FailureKind,
        #[source]
        source: BoxedSource,
    },
    #[error("{endpoint}: timed out after {elapsed_millis} ms")]
    Timeout { endpoint: EndpointLabel, elapsed_millis: u64 },
    #[error("{endpoint}: malformed response: {detail}")]
    Protocol { endpoint: EndpointLabel, detail: &'static str },
    /// Every host would send the same bytes, so narrow the query instead of rotating.
    #[error("{endpoint}: the response is larger than {max_bytes} bytes")]
    TooLarge { endpoint: EndpointLabel, max_bytes: usize },
    #[error("{endpoint}: http {status}")]
    Status { endpoint: EndpointLabel, status: u16 },
    #[error("{endpoint}: rate limited")]
    RateLimited { endpoint: EndpointLabel, retry_after: Option<RetryAfter> },
    #[error("{endpoint}: rpc error {code}: {message}")]
    Rpc { endpoint: EndpointLabel, code: i64, message: String },
    /// Not the endpoint's failure. An attempt returns this only before it submits anything.
    #[error("{endpoint}: {detail}")]
    PassedOver { endpoint: EndpointLabel, detail: &'static str, has_answer: bool },
    #[error("{endpoint}: serves {found}, not {expected}")]
    WrongNetwork { endpoint: EndpointLabel, expected: String, found: String },
    #[error("{}: no endpoint is configured", chain.display_name())]
    NoEndpoints { chain: ChainId },
    /// Nothing was sent.
    #[error("{}: no endpoint was ready for {operation}", chain.display_name())]
    NoneReady { chain: ChainId, operation: &'static str },
    #[error("{}: no endpoint answered for {operation}", chain.display_name())]
    AllFailed {
        chain: ChainId,
        operation: &'static str,
        attempts: Vec<EndpointAttempt>,
        /// False when no endpoint can have acted on the request.
        has_sent: bool,
    },
    #[error("invalid endpoint url: {reason}")]
    InvalidUrl { reason: UrlRejection },
    #[error("{context}")]
    Config {
        context: &'static str,
        #[source]
        source: BoxedSource,
    },
}

/// Unlike a 429, a gateway can send a 503 after it passed the request on.
#[derive(Debug, thiserror::Error)]
#[error("http 503")]
struct Unavailable {
    retry_after: Option<RetryAfter>,
}

impl NetError {
    /// `source` must not contain a URL.
    pub fn endpoint<E: StdError + Send + Sync + 'static>(
        label: &EndpointLabel,
        kind: FailureKind,
        source: E,
    ) -> Self {
        Self::Endpoint { endpoint: label.clone(), kind, source: Box::new(source) }
    }

    pub fn protocol(label: &EndpointLabel, detail: &'static str) -> Self {
        Self::Protocol { endpoint: label.clone(), detail }
    }

    pub fn rate_limited(label: &EndpointLabel) -> Self {
        Self::RateLimited { endpoint: label.clone(), retry_after: None }
    }

    pub fn passed_over(label: &EndpointLabel, detail: &'static str) -> Self {
        Self::PassedOver { endpoint: label.clone(), detail, has_answer: false }
    }

    pub fn set_aside(label: &EndpointLabel, detail: &'static str) -> Self {
        Self::PassedOver { endpoint: label.clone(), detail, has_answer: true }
    }

    pub(crate) fn refused(
        endpoint: EndpointLabel,
        status: u16,
        retry_after: Option<RetryAfter>,
    ) -> Self {
        match status {
            429 => Self::RateLimited { endpoint, retry_after },
            503 => Self::endpoint(&endpoint, FailureKind::Unavailable, Unavailable { retry_after }),
            _ => Self::Status { endpoint, status },
        }
    }

    pub fn timed_out(label: &EndpointLabel, elapsed: Duration) -> Self {
        Self::Timeout { endpoint: label.clone(), elapsed_millis: duration_millis(elapsed) }
    }

    pub fn config<E: StdError + Send + Sync + 'static>(context: &'static str, source: E) -> Self {
        Self::Config { context, source: Box::new(source) }
    }

    pub const fn kind(&self) -> FailureKind {
        match *self {
            Self::Endpoint { kind, .. } => kind,
            Self::Timeout { .. } => FailureKind::Timeout,
            Self::Protocol { .. }
            | Self::TooLarge { .. }
            | Self::WrongNetwork { .. }
            | Self::Rpc { .. } => FailureKind::Protocol,
            Self::Status { status, .. } => {
                if status >= 500 {
                    FailureKind::Server
                } else {
                    FailureKind::Client
                }
            }
            Self::PassedOver { .. } => FailureKind::MissingData,
            Self::RateLimited { .. } | Self::NoneReady { .. } => FailureKind::RateLimited,
            Self::NoEndpoints { .. }
            | Self::AllFailed { .. }
            | Self::InvalidUrl { .. }
            | Self::Config { .. } => FailureKind::Client,
        }
    }

    /// For a broadcast an endpoint turned away and may still have kept.
    #[must_use]
    pub const fn possibly_sent(mut self) -> Self {
        if let Self::AllFailed { ref mut has_sent, .. } = self {
            *has_sent = true;
        }
        self
    }

    /// An endpoint may have read the request, but none can have acted on it.
    pub const fn is_unsent(&self) -> bool {
        match *self {
            Self::Endpoint { kind, .. } => match kind {
                FailureKind::Connect
                | FailureKind::Tls
                | FailureKind::KeyChanged
                | FailureKind::CertificateDates
                | FailureKind::RateLimited => true,
                FailureKind::Timeout
                | FailureKind::Transport
                | FailureKind::Protocol
                | FailureKind::MissingData
                | FailureKind::Unavailable
                | FailureKind::Server
                | FailureKind::Client => false,
            },
            Self::AllFailed { has_sent, .. } => !has_sent,
            Self::RateLimited { .. }
            | Self::PassedOver { .. }
            | Self::WrongNetwork { .. }
            | Self::NoEndpoints { .. }
            | Self::NoneReady { .. } => true,
            Self::Timeout { .. }
            | Self::Protocol { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::Rpc { .. }
            | Self::InvalidUrl { .. }
            | Self::Config { .. } => false,
        }
    }

    /// An endpoint answered, so it can still answer something else.
    pub fn has_answer(&self) -> bool {
        let is_answer = |kind: FailureKind| {
            !kind.is_unreachable()
                && !matches!(kind, FailureKind::RateLimited | FailureKind::Unavailable)
        };
        match *self {
            Self::AllFailed { ref attempts, .. } => {
                attempts.iter().any(|attempt| is_answer(attempt.kind))
            }
            Self::Endpoint { kind, .. } => is_answer(kind),
            Self::Protocol { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::Rpc { .. }
            | Self::PassedOver { .. } => true,
            Self::Timeout { .. }
            | Self::RateLimited { .. }
            | Self::WrongNetwork { .. }
            | Self::NoEndpoints { .. }
            | Self::NoneReady { .. }
            | Self::InvalidUrl { .. }
            | Self::Config { .. } => false,
        }
    }

    pub const fn label(&self) -> Option<&EndpointLabel> {
        match self {
            Self::Endpoint { endpoint, .. }
            | Self::Timeout { endpoint, .. }
            | Self::Protocol { endpoint, .. }
            | Self::TooLarge { endpoint, .. }
            | Self::Status { endpoint, .. }
            | Self::RateLimited { endpoint, .. }
            | Self::Rpc { endpoint, .. }
            | Self::PassedOver { endpoint, .. }
            | Self::WrongNetwork { endpoint, .. } => Some(endpoint),
            Self::NoEndpoints { .. }
            | Self::NoneReady { .. }
            | Self::AllFailed { .. }
            | Self::InvalidUrl { .. }
            | Self::Config { .. } => None,
        }
    }

    pub fn retry_after(&self) -> Option<RetryAfter> {
        match *self {
            Self::RateLimited { retry_after, .. } => retry_after,
            Self::Endpoint { ref source, .. } => {
                source.downcast_ref::<Unavailable>().and_then(|answer| answer.retry_after)
            }
            Self::Timeout { .. }
            | Self::Protocol { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::Rpc { .. }
            | Self::PassedOver { .. }
            | Self::WrongNetwork { .. }
            | Self::NoEndpoints { .. }
            | Self::NoneReady { .. }
            | Self::AllFailed { .. }
            | Self::InvalidUrl { .. }
            | Self::Config { .. } => None,
        }
    }

    pub fn source_of<E: StdError + Send + Sync + 'static>(&self) -> Option<&E> {
        match *self {
            Self::Endpoint { ref source, .. } | Self::Config { ref source, .. } => {
                source.downcast_ref::<E>()
            }
            Self::Timeout { .. }
            | Self::Protocol { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::RateLimited { .. }
            | Self::Rpc { .. }
            | Self::PassedOver { .. }
            | Self::WrongNetwork { .. }
            | Self::NoEndpoints { .. }
            | Self::NoneReady { .. }
            | Self::AllFailed { .. }
            | Self::InvalidUrl { .. } => None,
        }
    }

    pub fn into_source_of<E: StdError + Send + Sync + 'static>(self) -> Result<E, Self> {
        match self {
            Self::Endpoint { endpoint, kind, source } => match source.downcast::<E>() {
                Ok(typed) => Ok(*typed),
                Err(source) => Err(Self::Endpoint { endpoint, kind, source }),
            },
            Self::Config { context, source } => match source.downcast::<E>() {
                Ok(typed) => Ok(*typed),
                Err(source) => Err(Self::Config { context, source }),
            },
            other @ (Self::Timeout { .. }
            | Self::Protocol { .. }
            | Self::TooLarge { .. }
            | Self::Status { .. }
            | Self::RateLimited { .. }
            | Self::Rpc { .. }
            | Self::PassedOver { .. }
            | Self::WrongNetwork { .. }
            | Self::NoEndpoints { .. }
            | Self::NoneReady { .. }
            | Self::AllFailed { .. }
            | Self::InvalidUrl { .. }) => Err(other),
        }
    }
}

impl From<UrlRejection> for NetError {
    fn from(reason: UrlRejection) -> Self {
        Self::InvalidUrl { reason }
    }
}

/// The first cause of type `E`. An `io::Error` hides what it wraps from `source`, so each is opened
/// with `get_ref`.
pub(crate) fn cause_of<'a, E: StdError + 'static>(
    error: &'a (dyn StdError + 'static),
) -> Option<&'a E> {
    let mut cause = Some(error);
    while let Some(current) = cause {
        if let Some(found) = current.downcast_ref::<E>() {
            return Some(found);
        }
        cause = match current.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
            Some(wrapped) => Some(wrapped),
            None => current.source(),
        };
    }
    None
}

pub(crate) async fn within<T>(
    label: &EndpointLabel,
    budget: Duration,
    future: impl Future<Output = Result<T, NetError>>,
) -> Result<T, NetError> {
    timeout(budget, future).await.unwrap_or_else(|_| Err(NetError::timed_out(label, budget)))
}

impl From<NetError> for ChainError {
    fn from(error: NetError) -> Self {
        match error {
            NetError::AllFailed { chain, operation, attempts, .. } => {
                Self::endpoints_down(chain, operation, attempts)
            }
            NetError::NoEndpoints { chain } => {
                Self::endpoints_down(chain, "no endpoint configured", Vec::new())
            }
            NetError::NoneReady { chain, operation } => {
                Self::endpoints_down(chain, operation, Vec::new())
            }
            other @ (NetError::Endpoint { .. }
            | NetError::Timeout { .. }
            | NetError::Protocol { .. }
            | NetError::TooLarge { .. }
            | NetError::Status { .. }
            | NetError::RateLimited { .. }
            | NetError::Rpc { .. }
            | NetError::PassedOver { .. }
            | NetError::WrongNetwork { .. }) => Self::rpc(other),
            // A URL in use already passed `resolve`, so its failing is a bug. A bad proxy isn't a
            // node's answer either.
            other @ (NetError::InvalidUrl { .. } | NetError::Config { .. }) => {
                Self::internal("the network configuration", other)
            }
        }
    }
}

impl From<NetError> for BuildError {
    fn from(error: NetError) -> Self {
        Self::Failed(ChainError::from(error))
    }
}
