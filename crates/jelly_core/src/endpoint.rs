use std::fmt;
use std::net::Ipv6Addr;

use serde::{Serialize, Serializer};

use crate::chain::ChainId;
use crate::wire_enum;

/// Drops userinfo, path, and query, which can carry credentials.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointLabel {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl EndpointLabel {
    /// Cuts the path, query, and fragment before userinfo, since a query can hold an `@`.
    pub fn new(scheme: &str, after_scheme: &str, port: Option<u16>) -> Self {
        let authority = after_scheme
            .split_once(['/', '?', '#'])
            .map_or(after_scheme, |(authority, _)| authority);
        let bare = authority.rsplit_once('@').map_or(authority, |(_, rest)| rest);
        Self {
            scheme: scheme.trim().to_ascii_lowercase(),
            host: bare.trim().to_ascii_lowercase(),
            port,
        }
    }

    /// Keeps any port inside `host`, so it differs from a `new` label that names the port
    /// separately.
    pub fn from_url(url: &str) -> Self {
        let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
        Self::new(scheme, rest, None)
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }
}

impl fmt::Display for EndpointLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://", self.scheme)?;
        // Only a bare IPv6 literal gets brackets, since a `from_url` host can hold a port.
        if self.host.parse::<Ipv6Addr>().is_ok() {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        match self.port {
            Some(port) => write!(f, ":{port}"),
            None => Ok(()),
        }
    }
}

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// Never reclassify from an error message.
    pub enum FailureKind {
        Connect => "connect",
        Tls => "tls",
        /// A self-signed server presented another key than the one it was known by.
        KeyChanged => "key_changed",
        /// The certificate has expired or isn't valid yet, by this computer's clock.
        CertificateDates => "certificate_dates",
        Timeout => "timeout",
        Transport => "transport",
        Protocol => "protocol",
        MissingData => "missing_data",
        RateLimited => "rate_limited",
        Unavailable => "unavailable",
        Server => "server",
        Client => "client",
    }
}

impl FailureKind {
    pub const fn is_unreachable(self) -> bool {
        match self {
            Self::Connect
            | Self::Tls
            | Self::KeyChanged
            | Self::CertificateDates
            | Self::Timeout
            | Self::Transport => true,
            Self::Protocol
            | Self::MissingData
            | Self::RateLimited
            | Self::Unavailable
            | Self::Server
            | Self::Client => false,
        }
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointAttempt {
    #[cfg_attr(feature = "ipc", specta(type = String))]
    #[serde(serialize_with = "label_text")]
    pub endpoint: EndpointLabel,
    pub kind: FailureKind,
    /// The caller redacts it.
    #[serde(skip)]
    pub message: String,
}

impl EndpointAttempt {
    pub fn new(endpoint: EndpointLabel, kind: FailureKind, message: impl Into<String>) -> Self {
        Self { endpoint, kind, message: message.into() }
    }
}

fn label_text<S: Serializer>(label: &EndpointLabel, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(label)
}

#[derive(Clone, PartialEq, Eq)]
pub struct EndpointOverride {
    /// Canonical.
    pub url: String,
    pub is_enabled: bool,
    pub is_pinned: bool,
}

#[cfg(feature = "test-util")]
impl EndpointOverride {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), is_enabled: true, is_pinned: false }
    }
}

impl fmt::Debug for EndpointOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointOverride")
            .field("is_enabled", &self.is_enabled)
            .field("is_pinned", &self.is_pinned)
            .finish_non_exhaustive()
    }
}

/// Persisted, so it never holds a monotonic-clock value such as a quarantine deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointHealth {
    pub score_permille: u16,
    pub successes: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    pub latency_ms: Option<u64>,
    pub last_success_unix_secs: Option<i64>,
    pub last_failure_unix_secs: Option<i64>,
}

impl EndpointHealth {
    /// A stored score decays back toward this.
    pub const BASELINE_PERMILLE: u16 = 750;
}

impl Default for EndpointHealth {
    fn default() -> Self {
        Self {
            score_permille: Self::BASELINE_PERMILLE,
            successes: 0,
            failures: 0,
            consecutive_failures: 0,
            latency_ms: None,
            last_success_unix_secs: None,
            last_failure_unix_secs: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct EndpointHealthRecord {
    pub chain: ChainId,
    pub url: String,
    pub health: EndpointHealth,
}

impl fmt::Debug for EndpointHealthRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointHealthRecord")
            .field("chain", &self.chain)
            .field("label", &EndpointLabel::from_url(&self.url))
            .field("health", &self.health)
            .finish()
    }
}
