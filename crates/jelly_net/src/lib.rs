mod connect;
mod credentials;
mod defaults;
mod dialer;
mod endpoint;
mod error;
mod health;
mod http;
mod jsonrpc;
mod link;
mod network;
mod pacer;
mod pool;
mod probe;
mod proxy;
mod public_dns;
mod registry;
mod retry_after;
mod runtime;
mod shuffle;
mod spki;
#[cfg(feature = "test-util")]
pub mod test_util;
mod tls;
#[cfg(windows)]
mod windows_proxy;
mod ws;

pub use crate::connect::{Connect, IDENTITY_TIMEOUT, Identity, IdentityCheck, NoIdentity};
pub use crate::defaults::{DefaultEndpoint, DefaultEndpoints};
pub use crate::dialer::{Dialer, Socket};
pub use crate::endpoint::{Endpoint, EndpointOrigin, PlaintextPolicy, UrlRejection};
pub use crate::error::NetError;
#[cfg(any(test, feature = "test-util"))]
pub use crate::health::HealthEntry;
pub use crate::health::{HealthClass, HealthTracker};
pub use crate::http::{HttpClient, HttpConnector, HttpEndpoint, HttpRequest, HttpResponse};
pub use crate::jsonrpc::{
    JsonRpcBatch, JsonRpcError, JsonRpcRequest, JsonRpcResponse, json_rpc_decode, unparsed,
};
pub use crate::link::PublicLink;
pub use crate::network::{Network, PreparedProxy};
pub use crate::pacer::PacerPolicy;
pub use crate::pool::{BestAnswer, Outcome, Pool, Standing, TimeoutPolicy};
pub use crate::probe::{ProbeFailure, ProbeReport, probe, probe_reachable};
pub use crate::proxy::{RouteKind, SystemRoute};
pub use crate::registry::{EndpointRegistry, EndpointStatus};
pub use crate::retry_after::RetryAfter;
pub use crate::runtime::NetRuntime;
pub use crate::ws::{DialedSockets, Sockets, WsClient, WsConnector, WsSubscription};
