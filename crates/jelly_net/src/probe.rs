use std::time::Duration;

use jelly_core::{Clock, EndpointLabel, FailureKind, wire_enum};
use serde::Serialize;

use crate::connect::{Connect, Identity};
use crate::endpoint::{Endpoint, UrlRejection};
use crate::error::{NetError, within};
use crate::http::{HttpClient, HttpRequest};
use crate::pool::TimeoutPolicy;
use crate::tls;

const TARGET: &str = "jelly::net::probe";

const MAX_PROBE_BYTES: usize = 64 * 1024;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum ProbeFailure {
        TimedOut => "timed_out",
        NoConnection => "no_connection",
        Tls => "tls",
        CertificateDates => "certificate_dates",
        LoginRequired => "login_required",
        Dropped => "dropped",
        HttpStatus => "http_status",
        RateLimited => "rate_limited",
        BadAnswer => "bad_answer",
        NotProbed => "not_probed",
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeReport {
    #[serde(rename_all = "camelCase")]
    Reachable {
        latency_ms: u64,
    },
    WrongNetwork,
    /// Only the user can say whether the new key is the operator's.
    #[serde(rename_all = "camelCase")]
    KeyChanged {
        spki_sha256: String,
    },
    #[serde(rename_all = "camelCase")]
    Unreachable {
        failure: ProbeFailure,
    },
}

impl ProbeReport {
    pub fn unused_transport(label: &EndpointLabel) -> Self {
        Self::from_failure(label, &UrlRejection::UnusedTransport.into())
    }

    pub fn from_failure(label: &EndpointLabel, error: &NetError) -> Self {
        tracing::info!(target: TARGET, endpoint = %label, %error, "the probe failed");
        if let Some(presented) = tls::changed_key(error) {
            return Self::KeyChanged { spki_sha256: presented.to_string() };
        }
        let failure = match *error {
            NetError::WrongNetwork { .. } => return Self::WrongNetwork,
            NetError::Endpoint { kind, .. } => match kind {
                FailureKind::Connect => ProbeFailure::NoConnection,
                FailureKind::Tls | FailureKind::KeyChanged => ProbeFailure::Tls,
                FailureKind::CertificateDates => ProbeFailure::CertificateDates,
                FailureKind::Timeout => ProbeFailure::TimedOut,
                FailureKind::Transport => ProbeFailure::Dropped,
                FailureKind::Protocol | FailureKind::MissingData => ProbeFailure::BadAnswer,
                FailureKind::RateLimited => ProbeFailure::RateLimited,
                FailureKind::Unavailable | FailureKind::Server => ProbeFailure::HttpStatus,
                FailureKind::Client => ProbeFailure::NotProbed,
            },
            NetError::Timeout { .. } => ProbeFailure::TimedOut,
            NetError::Status { status: 401, .. } => ProbeFailure::LoginRequired,
            NetError::Status { .. } => ProbeFailure::HttpStatus,
            NetError::RateLimited { .. } => ProbeFailure::RateLimited,
            NetError::Protocol { .. }
            | NetError::TooLarge { .. }
            | NetError::Rpc { .. }
            | NetError::PassedOver { .. } => ProbeFailure::BadAnswer,
            NetError::NoEndpoints { .. }
            | NetError::NoneReady { .. }
            | NetError::AllFailed { .. }
            | NetError::InvalidUrl { .. }
            | NetError::Config { .. } => ProbeFailure::NotProbed,
        };
        Self::Unreachable { failure }
    }
}

/// `connector` must be the one the endpoint's pool uses, whose budgets a probe shares.
pub async fn probe<C, K>(connector: &K, clock: &dyn Clock, endpoint: &Endpoint) -> ProbeReport
where
    C: Send + Sync,
    K: Connect<C>,
{
    let started_millis = clock.elapsed_millis();
    let run = async {
        let dial = connector.connect(endpoint);
        let connection = within(endpoint.label(), connector.connect_timeout(), dial).await?;
        connector.identify(endpoint, &connection).await
    };
    let outcome = within(endpoint.label(), attempt_budget(endpoint), run).await;
    report(endpoint, outcome, clock.elapsed_millis() - started_millis)
}

pub async fn probe_reachable(
    http: &HttpClient,
    clock: &dyn Clock,
    endpoint: &Endpoint,
) -> ProbeReport {
    let started_millis = clock.elapsed_millis();
    let request =
        HttpRequest::get().with_timeout(attempt_budget(endpoint)).with_max_bytes(MAX_PROBE_BYTES);
    let outcome = match http.send(endpoint, "", request).await {
        Ok(response) if response.status() < 500 => Ok(Identity::Unchecked),
        Ok(response) => {
            Err(NetError::Status { endpoint: endpoint.label().clone(), status: response.status() })
        }
        Err(error) => Err(error),
    };
    report(endpoint, outcome, clock.elapsed_millis() - started_millis)
}

const fn attempt_budget(endpoint: &Endpoint) -> Duration {
    TimeoutPolicy::for_transport(endpoint.transport()).per_attempt
}

fn report(
    endpoint: &Endpoint,
    outcome: Result<Identity, NetError>,
    latency_ms: u64,
) -> ProbeReport {
    match outcome {
        Ok(Identity::Confirmed { .. } | Identity::Unchecked) => {
            ProbeReport::Reachable { latency_ms }
        }
        Ok(Identity::Mismatch { expected, found }) => {
            tracing::info!(
                target: TARGET,
                endpoint = %endpoint.label(),
                %expected,
                %found,
                "the probe found another network"
            );
            ProbeReport::WrongNetwork
        }
        Err(error) => ProbeReport::from_failure(endpoint.label(), &error),
    }
}
