use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{EndpointLabel, SecretText};
use jelly_net::{
    BestAnswer, Endpoint, EndpointOrigin, HttpEndpoint, HttpRequest, NetError, Outcome, Pool,
    Standing,
};
use serde::{
    Deserialize,
    de::{DeserializeOwned, IgnoredAny},
};
use zeroize::Zeroizing;

use crate::broadcast;
use crate::config::CHAIN;
use crate::error::TronError;
use crate::route::{Request, Route, Wanted};
use crate::rpc::NowBlock;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

const API_KEY_HEADER: &str = "TRON-PRO-API-KEY";

const TRONGRID_HOST: &str = "api.trongrid.io";

/// What java-tron's `RateLimiterServlet` answers instead of reading a request.
const BUSY_FAULT: &str = "lack of computing resources";

fn is_trongrid(endpoint: &EndpointLabel) -> bool {
    endpoint.scheme() == "https" && endpoint.host() == TRONGRID_HOST
}

/// A full node answers 404 for the `/v1` routes.
fn indexer_standing(endpoint: &Endpoint) -> Standing {
    if is_trongrid(endpoint.label()) { Standing::Preferred } else { Standing::Excluded }
}

/// Saves `TronGrid`'s free request budget for history.
fn wallet_standing(endpoint: &Endpoint) -> Standing {
    if is_trongrid(endpoint.label()) && endpoint.origin() != EndpointOrigin::Pinned {
        Standing::Fallback
    } else {
        Standing::Preferred
    }
}

const fn classify(_error: &NetError) -> Outcome {
    Outcome::Rotate
}

const fn classify_indexer(error: &NetError) -> Outcome {
    if matches!(error, NetError::TooLarge { .. }) { Outcome::Fail } else { Outcome::Rotate }
}

/// A call answers `{}` to `Wanted::Transaction` only when an endpoint that keeps every block
/// has no such transaction.
///
/// A broadcast stops at the first endpoint that may have taken the transaction. It tries
/// `fallback` on the same endpoint only when `preferred` answers 404 or 405, since any other
/// failure leaves the outcome unknown.
#[async_trait]
pub trait TronNode: Send + Sync + fmt::Debug {
    async fn call(&self, request: &Request) -> Result<Answered, TronError>;

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError>;
}

#[derive(Debug, Clone)]
pub struct Answered {
    endpoint: EndpointLabel,
    route: Route,
    body: String,
    is_reoffer: bool,
}

impl Answered {
    pub const fn new(endpoint: EndpointLabel, route: Route, body: String) -> Self {
        Self { endpoint, route, body, is_reoffer: false }
    }

    pub(crate) const fn endpoint(&self) -> &EndpointLabel {
        &self.endpoint
    }

    /// Whether an endpoint before this one was handed the same broadcast.
    pub(crate) const fn is_reoffer(&self) -> bool {
        self.is_reoffer
    }

    fn fault(&self) -> Option<String> {
        serde_json::from_str::<Fault>(&self.body).ok()?.message()
    }

    fn is_busy(&self) -> bool {
        self.fault().is_some_and(|detail| detail.contains(BUSY_FAULT))
    }

    fn turned_away(&self) -> NetError {
        NetError::RateLimited { endpoint: self.endpoint.clone(), retry_after: None }
    }

    /// Why another endpoint should be asked. After [`NetError::PassedOver`], this answer is still
    /// one to settle for.
    fn shortfall(&self, wanted: Wanted) -> Option<NetError> {
        let detail = match self.fault() {
            Some(fault) if fault.contains(BUSY_FAULT) => return Some(self.turned_away()),
            Some(_) => "the request was refused",
            None if serde_json::from_str::<IgnoredAny>(&self.body).is_err() => {
                return Some(NetError::protocol(&self.endpoint, "the answer is not JSON"));
            }
            None => match wanted {
                Wanted::HeadSince { timestamp_millis } => {
                    let block: NowBlock = serde_json::from_str(&self.body).ok()?;
                    if block.timestamp_millis() >= timestamp_millis {
                        return None;
                    }
                    "the newest block is old"
                }
                Wanted::Transaction if self.is_empty() => "there is no such transaction",
                Wanted::Anything | Wanted::Transaction => return None,
            },
        };
        Some(NetError::passed_over(&self.endpoint, detail))
    }

    fn is_empty(&self) -> bool {
        self.body.trim() == "{}"
    }

    pub(crate) fn decode<T: DeserializeOwned>(&self) -> Result<T, TronError> {
        if let Some(detail) = self.fault() {
            return Err(TronError::Fault {
                endpoint: self.endpoint.clone(),
                route: self.route,
                detail,
            });
        }
        serde_json::from_str(&self.body).map_err(|source| TronError::Answer {
            endpoint: self.endpoint.clone(),
            route: self.route,
            line: source.line(),
            column: source.column(),
        })
    }

    pub(crate) fn unusable(&self, what: &'static str) -> TronError {
        TronError::Shape { endpoint: self.endpoint.clone(), route: self.route, what }
    }
}

/// Some gateways spell the member `error`.
#[derive(Debug, Deserialize)]
struct Fault {
    #[serde(rename = "Error", default)]
    upper: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

impl Fault {
    fn message(self) -> Option<String> {
        self.upper.or(self.error).filter(|text| !text.trim().is_empty())
    }
}

pub struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    api_key: Option<SecretText>,
}

impl fmt::Debug for PooledNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledNode")
            .field("endpoints", &self.pool.endpoints().len())
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl PooledNode {
    pub fn new(
        pool: Arc<Pool<HttpEndpoint>>,
        api_key: Option<SecretText>,
    ) -> Result<Self, TronError> {
        let chain = pool.chain();
        if chain != CHAIN {
            return Err(TronError::ForeignChain { chain });
        }
        if pool.endpoints().is_empty() {
            return Err(TronError::Net(NetError::NoEndpoints { chain }));
        }
        let api_key = api_key.filter(|key| key.with_str(|text| !text.trim().is_empty()));
        Ok(Self { pool, api_key })
    }

    async fn exchange(
        &self,
        endpoint: &HttpEndpoint,
        request: &Request,
    ) -> Result<Answered, NetError> {
        let key = self
            .api_key
            .as_ref()
            .filter(|_| is_trongrid(endpoint.label()))
            .map(|key| key.with_str(|text| Zeroizing::new(text.to_owned())));
        let key_header = key.as_deref().map(|key| (API_KEY_HEADER, key.as_str()));
        let route = request.route();
        let http = match request.body() {
            Some(body) => HttpRequest::post_json(body, REQUEST_TIMEOUT),
            None => HttpRequest::get(REQUEST_TIMEOUT),
        };
        // The only form that keeps a query already in the endpoint's URL.
        let body = endpoint
            .send_query(
                request.path(),
                request.query(),
                http.with_headers(key_header.as_slice())
                    .with_max_bytes(request.max_response_bytes()),
            )
            .await?
            .into_body()?;
        Ok(Answered::new(endpoint.label().clone(), route, body))
    }
}

#[async_trait]
impl TronNode for PooledNode {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        type Classify = fn(&NetError) -> Outcome;
        type Rank = fn(&Endpoint) -> Standing;
        let route = request.route();
        let (classify, standing): (Classify, Rank) = if route.is_indexer() {
            (classify_indexer, indexer_standing)
        } else {
            (classify, wallet_standing)
        };
        let best = BestAnswer::default();
        let called = self
            .pool
            .call_ranked(route.as_str(), classify, standing, async |endpoint: Arc<HttpEndpoint>| {
                let answer = self.exchange(&endpoint, request).await?;
                let Some(shortfall) = answer.shortfall(request.wanted()) else {
                    return Ok(answer);
                };
                let is_empty = answer.is_empty();
                // Any other node may have dropped the block.
                let can_settle_for = !is_empty || is_trongrid(endpoint.label());
                if !can_settle_for || !matches!(shortfall, NetError::PassedOver { .. }) {
                    return Err(shortfall);
                }
                Err(best.set_aside(endpoint.label(), u64::from(is_empty), answer))
            })
            .await;
        best.settle(called).map_err(TronError::Net)
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        let has_offered = AtomicBool::new(false);
        self.pool
            .broadcast_once_ranked(
                preferred.route().as_str(),
                classify,
                wallet_standing,
                async |endpoint: Arc<HttpEndpoint>| {
                    let is_reoffer = has_offered.load(Ordering::Relaxed);
                    let exchanged = match self.exchange(&endpoint, preferred).await {
                        Err(NetError::Status { status: 404 | 405, .. }) => {
                            self.exchange(&endpoint, fallback).await
                        }
                        other => other,
                    };
                    let is_unsent = exchanged.as_ref().is_err_and(NetError::is_unsent);
                    has_offered.fetch_or(!is_unsent, Ordering::Relaxed);
                    let answer = exchanged?;
                    if answer.is_busy() || broadcast::is_turned_away(&answer) {
                        return Err(answer.turned_away());
                    }
                    Ok(Answered { is_reoffer, ..answer })
                },
            )
            .await
            .map_err(TronError::Net)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, Clock, Transport, test_util::FakeClock};
    use jelly_net::{
        Connect, Identity, NetRuntime,
        test_util::{LoopbackHttp, http_pool},
    };

    use super::*;
    use crate::fixtures::answered;

    #[derive(Debug)]
    struct NeverDials;

    #[async_trait]
    impl Connect<HttpEndpoint> for NeverDials {
        async fn connect(&self, _endpoint: &Endpoint) -> Result<Arc<HttpEndpoint>, NetError> {
            Err(NetError::NoEndpoints { chain: ChainId::Tron })
        }

        async fn identify(
            &self,
            _endpoint: &Endpoint,
            _connection: &HttpEndpoint,
        ) -> Result<Identity, NetError> {
            Ok(Identity::Unchecked)
        }
    }

    fn pool(chain: ChainId, urls: &[&str]) -> Arc<Pool<HttpEndpoint>> {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
        let runtime = NetRuntime::new(clock);
        let endpoints = urls
            .iter()
            .map(|url| Endpoint::parse(chain, Transport::TronHttp, url).expect("a canonical url"))
            .collect();
        Arc::new(runtime.pool(chain, Transport::TronHttp, Arc::new(NeverDials), endpoints))
    }

    #[test]
    fn a_pool_for_another_chain_or_with_no_endpoints_is_refused_at_construction() {
        let wrong = PooledNode::new(pool(ChainId::Ethereum, &["https://node.invalid"]), None);
        assert!(matches!(wrong, Err(TronError::ForeignChain { chain: ChainId::Ethereum })));

        let empty = PooledNode::new(pool(ChainId::Tron, &[]), None);
        assert!(matches!(empty, Err(TronError::Net(NetError::NoEndpoints { .. }))));
    }

    /// An endpoint that may have taken the bytes makes a later refusal prove nothing.
    #[tokio::test]
    async fn only_an_endpoint_that_read_a_broadcast_counts_as_offered_it() {
        let turned_away = r#"{"result":false,"code":"NOT_ENOUGH_EFFECTIVE_CONNECTION"}"#;
        for (status, body, is_reoffer) in
            [("429 Too Many Requests", "{}", false), ("200 OK", turned_away, true)]
        {
            let first = LoopbackHttp::start(move |_| (status, body.to_owned())).await.unwrap();
            let second =
                LoopbackHttp::start(|_| ("200 OK", r#"{"result":true}"#.to_owned())).await.unwrap();
            let clock = Arc::new(FakeClock::default());
            let urls = [first.url(), second.url()];
            let pool = http_pool(CHAIN, Transport::TronHttp, clock, &urls);
            let node = PooledNode::new(pool, None).unwrap();
            let [preferred, fallback] =
                [Request::broadcast_hex(b"signed"), Request::broadcast_json("{}".to_owned())];
            let answer = node.broadcast(&preferred, &fallback).await.unwrap();
            assert_eq!(answer.is_reoffer(), is_reoffer, "{status}");
            assert_eq!(first.requests().len(), 1, "{status}");
        }
    }

    #[test]
    fn a_blank_api_key_is_the_same_as_none_and_never_reaches_a_debug_line() {
        let node = PooledNode::new(
            pool(ChainId::Tron, &["https://node.invalid"]),
            Some(SecretText::new(String::from("   "))),
        )
        .expect("it builds");
        assert!(node.api_key.is_none());

        let keyed = PooledNode::new(
            pool(ChainId::Tron, &["https://node.invalid"]),
            Some(SecretText::new(String::from("SECRET-KEY"))),
        )
        .expect("it builds");
        let rendered = format!("{keyed:?}");
        assert!(!rendered.contains("SECRET-KEY"), "{rendered}");
        assert!(rendered.contains("redacted"), "{rendered}");
    }

    #[test]
    fn the_api_key_goes_to_trongrid_over_tls_and_nowhere_else() {
        assert!(is_trongrid(&EndpointLabel::new("https", "api.trongrid.io", None)));
        for (scheme, host) in [
            ("http", "api.trongrid.io"),
            ("https", "tron-rpc.publicnode.com"),
            ("https", "api.trongrid.io.example"),
            ("https", "nile.trongrid.io"),
            ("http", "127.0.0.1"),
        ] {
            let endpoint = EndpointLabel::new(scheme, host, None);
            assert!(!is_trongrid(&endpoint), "{endpoint}");
        }
    }

    #[test]
    fn a_node_that_reports_a_refusal_as_http_200_is_not_read_as_an_answer() {
        let fault: Result<serde_json::Value, TronError> =
            answered(Route::Account, r#"{"Error":"class org.tron.core Exception"}"#).decode();
        let error = fault.expect_err("a fault is not an answer");
        assert!(matches!(error, TronError::Fault { route: Route::Account, .. }), "{error:?}");

        let lower: Result<serde_json::Value, TronError> =
            answered(Route::Account, r#"{"error":"bad request"}"#).decode();
        assert!(matches!(lower, Err(TronError::Fault { .. })));

        // A healthy node sends an empty `Error` for an absent row.
        let fine: serde_json::Value =
            answered(Route::Account, r#"{"Error":""}"#).decode().expect("not a fault");
        assert!(fine.is_object());
    }

    #[test]
    fn an_unreadable_answer_is_reported_by_position_and_never_quoted() {
        let error = answered(Route::NowBlock, r#"{"blockID":7}"#)
            .decode::<NowBlock>()
            .expect_err("a number is not a block id");
        let rendered = error.to_string();
        assert!(rendered.contains("line 1"), "{rendered}");
        assert!(rendered.contains("getblock"), "{rendered}");
        assert!(!rendered.contains("blockID"), "{rendered}");
    }
}
