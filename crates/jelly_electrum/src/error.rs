use std::time::Duration;

use bitcoin::BlockHash;
use jelly_core::{ChainError, EndpointLabel, FailureKind, Rejection, duration_millis};
use jelly_net::{NetError, Outcome};

use crate::method::Method;
use crate::version::ProtocolVersion;

#[derive(Debug, thiserror::Error)]
pub enum ElectrumError {
    #[error(transparent)]
    Net(NetError),
    /// Nothing in flight on the socket was answered.
    #[error("{endpoint}: the connection is closed")]
    Closed { endpoint: EndpointLabel },
    #[error("{endpoint}: {method} timed out after {elapsed_millis} ms")]
    Timeout { endpoint: EndpointLabel, method: Method, elapsed_millis: u64 },
    #[error("{endpoint}: {method}: {detail}")]
    Protocol { endpoint: EndpointLabel, method: Method, detail: &'static str },
    #[error("{endpoint}: {method}: server error {code}: {message}")]
    Rpc { endpoint: EndpointLabel, method: Method, code: i64, message: String },
    #[error("{endpoint}: {method}: a batch of {requested} was answered with {received}")]
    BatchLength { endpoint: EndpointLabel, method: Method, requested: usize, received: usize },
    #[error("{endpoint}: the server offered protocol {found}, which this build cannot read")]
    UnreadableVersion { endpoint: EndpointLabel, found: String },
    #[error("{endpoint}: the server offered protocol {found}, older than the {minimum} needed")]
    VersionTooOld { endpoint: EndpointLabel, found: ProtocolVersion, minimum: ProtocolVersion },
    #[error("{endpoint}: the server offered protocol {found}, newer than the {maximum} supported")]
    VersionTooNew { endpoint: EndpointLabel, found: ProtocolVersion, maximum: ProtocolVersion },
    #[error("{endpoint}: {method} needs protocol {since} and the server negotiated {negotiated}")]
    MethodUnavailable {
        endpoint: EndpointLabel,
        method: Method,
        since: ProtocolVersion,
        negotiated: ProtocolVersion,
    },
    /// Boxed hashes keep the error under `clippy::result_large_err`.
    #[error("{endpoint}: serves block {height} as {found}, not {expected}")]
    WrongChain {
        endpoint: EndpointLabel,
        height: u32,
        expected: Box<BlockHash>,
        found: Box<BlockHash>,
    },
    #[error("{endpoint}: {rejection}")]
    Rejected { endpoint: EndpointLabel, rejection: Rejection },
}

impl ElectrumError {
    pub(crate) fn protocol(endpoint: &EndpointLabel, method: Method, detail: &'static str) -> Self {
        Self::Protocol { endpoint: endpoint.clone(), method, detail }
    }

    pub(crate) fn closed(endpoint: &EndpointLabel) -> Self {
        Self::Closed { endpoint: endpoint.clone() }
    }

    pub(crate) fn timed_out(endpoint: &EndpointLabel, method: Method, elapsed: Duration) -> Self {
        Self::Timeout {
            endpoint: endpoint.clone(),
            method,
            elapsed_millis: duration_millis(elapsed),
        }
    }

    pub const fn label(&self) -> Option<&EndpointLabel> {
        match self {
            Self::Net(net) => net.label(),
            Self::Closed { endpoint }
            | Self::Timeout { endpoint, .. }
            | Self::Protocol { endpoint, .. }
            | Self::Rpc { endpoint, .. }
            | Self::BatchLength { endpoint, .. }
            | Self::UnreadableVersion { endpoint, .. }
            | Self::VersionTooOld { endpoint, .. }
            | Self::VersionTooNew { endpoint, .. }
            | Self::MethodUnavailable { endpoint, .. }
            | Self::WrongChain { endpoint, .. }
            | Self::Rejected { endpoint, .. } => Some(endpoint),
        }
    }

    pub const fn kind(&self) -> FailureKind {
        match *self {
            Self::Net(ref net) => net.kind(),
            Self::Closed { .. } => FailureKind::Transport,
            Self::Timeout { .. } => FailureKind::Timeout,
            Self::Protocol { .. }
            | Self::Rpc { .. }
            | Self::BatchLength { .. }
            | Self::UnreadableVersion { .. }
            | Self::VersionTooOld { .. }
            | Self::VersionTooNew { .. }
            | Self::MethodUnavailable { .. }
            | Self::WrongChain { .. }
            | Self::Rejected { .. } => FailureKind::Protocol,
        }
    }

    /// [`Self::MethodUnavailable`] fails instead of rotating. Most public servers negotiate
    /// below the protocol that added the method, so rotating would penalize the whole pool.
    pub const fn outcome(&self) -> Outcome {
        match *self {
            Self::Rejected { .. } | Self::MethodUnavailable { .. } => Outcome::Fail,
            Self::Net(_)
            | Self::Closed { .. }
            | Self::Timeout { .. }
            | Self::Protocol { .. }
            | Self::Rpc { .. }
            | Self::BatchLength { .. }
            | Self::UnreadableVersion { .. }
            | Self::VersionTooOld { .. }
            | Self::VersionTooNew { .. }
            | Self::WrongChain { .. } => Outcome::Rotate,
        }
    }

    pub const fn rejection(&self) -> Option<&Rejection> {
        if let Self::Rejected { ref rejection, .. } = *self { Some(rejection) } else { None }
    }

    pub fn into_chain_error(self) -> ChainError {
        match self {
            Self::Net(net) => ChainError::from(net),
            Self::Rejected { rejection, .. } => ChainError::Rejected(rejection),
            other @ (Self::Closed { .. }
            | Self::Timeout { .. }
            | Self::Protocol { .. }
            | Self::Rpc { .. }
            | Self::BatchLength { .. }
            | Self::UnreadableVersion { .. }
            | Self::VersionTooOld { .. }
            | Self::VersionTooNew { .. }
            | Self::MethodUnavailable { .. }
            | Self::WrongChain { .. }) => ChainError::rpc(other),
        }
    }
}

impl From<ElectrumError> for NetError {
    fn from(error: ElectrumError) -> Self {
        if let ElectrumError::Net(net) = error {
            return net;
        }
        let Some(endpoint) = error.label().cloned() else {
            return Self::config("an electrum failure with no endpoint", error);
        };
        let kind = error.kind();
        Self::endpoint(&endpoint, kind, error)
    }
}

impl From<NetError> for ElectrumError {
    fn from(error: NetError) -> Self {
        error.into_source_of::<Self>().unwrap_or_else(Self::Net)
    }
}

pub fn classify(error: &NetError) -> Outcome {
    error.source_of::<ElectrumError>().map_or(Outcome::Rotate, ElectrumError::outcome)
}

/// Accepts a refusal so the typed rejection reaches the caller instead of an
/// all-endpoints-failed report.
pub fn classify_broadcast(error: &NetError) -> Outcome {
    if matches!(error.source_of::<ElectrumError>(), Some(ElectrumError::Rejected { .. })) {
        Outcome::Accept
    } else {
        Outcome::Rotate
    }
}
