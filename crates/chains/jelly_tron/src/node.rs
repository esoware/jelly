use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{EndpointLabel, RetryPolicy, SecretText};
use jelly_net::{
    BestAnswer, Endpoint, EndpointOrigin, HttpEndpoint, HttpRequest, NetError, Outcome, Pool,
    Standing,
};
use serde::{Deserialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::broadcast::BroadcastReply;
use crate::error::TronError;
use crate::route::{Request, Route, Wanted};
use crate::rpc::{ConstantCall, NowBlock, is_readable};

const MAX_REFUSAL_CHARS: usize = 300;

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

const fn classify_unbounded(error: &NetError) -> Outcome {
    if matches!(error, NetError::TooLarge { .. }) { Outcome::Fail } else { Outcome::Rotate }
}

/// Whether an endpoint refused with this HTTP status, with a reason in the body or without one.
pub(crate) fn has_status(error: &NetError, status: u16) -> bool {
    matches!(*error, NetError::Status { status: refused, .. } if refused == status)
        || matches!(*error, NetError::Rpc { code, .. } if code == i64::from(status))
}

/// `TronGrid` answers HTTP 400 for a fingerprint it doesn't take, and nothing is wrong with it.
fn classify_indexer(error: &NetError) -> Outcome {
    if has_status(error, 400) { Outcome::Fail } else { classify_unbounded(error) }
}

/// A call answers `{}` to `Wanted::Transaction` only when an endpoint that keeps every block
/// has no such transaction.
///
/// A broadcast tries `fallback` on the same endpoint only when `preferred` answers 404 or 405,
/// since any other failure leaves the outcome unknown. An endpoint that refuses the bytes can still
/// keep them and land them later, so they are refused only once every endpoint asked refuses them.
/// One that has seen them before can have refused them then, so the next is offered them too. A pin's
/// word is enough, since it is there to keep other hosts from learning of the payment.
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
    can_be_held: bool,
}

impl Answered {
    pub const fn new(endpoint: EndpointLabel, route: Route, body: String) -> Self {
        Self { endpoint, route, body, can_be_held: false }
    }

    pub(crate) const fn endpoint(&self) -> &EndpointLabel {
        &self.endpoint
    }

    /// Whether another endpoint may have taken a transaction this one refused.
    pub(crate) const fn can_be_held(&self) -> bool {
        self.can_be_held
    }

    fn fault(&self) -> Option<String> {
        Fault::read(&self.body)
    }

    fn is_busy(&self) -> bool {
        self.fault().is_some_and(|detail| detail.contains(BUSY_FAULT))
    }

    fn turned_away(&self) -> NetError {
        NetError::rate_limited(&self.endpoint)
    }

    /// Another endpoint may have a better answer, and this one is still one to settle for.
    fn shortfall(&self, wanted: Wanted) -> Option<&'static str> {
        match wanted {
            Wanted::Anything if self.is_call_not_run() => Some("it did not run the contract call"),
            Wanted::Head { oldest_millis, newest_millis } => {
                let block: NowBlock = serde_json::from_str(&self.body).ok()?;
                if block.timestamp_millis() < oldest_millis {
                    Some("the newest block is old")
                } else if block.timestamp_millis() > newest_millis {
                    Some("the newest block is ahead of the clock")
                } else {
                    None
                }
            }
            Wanted::Transaction if self.is_empty() => Some("there is no such transaction"),
            Wanted::Anything | Wanted::Transaction => None,
        }
    }

    /// The newest of the heads that are too old. One ahead of the clock comes last, since its endpoint
    /// can have made it up.
    fn head_rank(&self, wanted: Wanted) -> Option<u64> {
        let Wanted::Head { newest_millis, .. } = wanted else { return None };
        let block: NowBlock = serde_json::from_str(&self.body).ok()?;
        let millis = Some(block.timestamp_millis()).filter(|millis| *millis <= newest_millis);
        Some(millis.and_then(|millis| u64::try_from(millis).ok()).unwrap_or_default())
    }

    /// java-tron ships with constant calls off, and answers such a call with HTTP 200.
    fn is_call_not_run(&self) -> bool {
        self.route == Route::ConstantContract
            && serde_json::from_str::<ConstantCall>(&self.body).is_ok_and(|call| !call.has_run())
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
    error: Option<String>,
}

impl Fault {
    fn read(body: &str) -> Option<String> {
        serde_json::from_str::<Self>(body).ok()?.message()
    }

    fn message(self) -> Option<String> {
        self.upper.or(self.error).filter(|text| !text.trim().is_empty())
    }
}

fn refusal(label: &EndpointLabel, status: u16, reason: &str) -> NetError {
    NetError::Rpc {
        endpoint: label.clone(),
        code: status.into(),
        message: reason.chars().take(MAX_REFUSAL_CHARS).collect(),
    }
}

#[derive(Debug)]
pub struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    api_key: Option<SecretText>,
}

impl PooledNode {
    pub const fn new(pool: Arc<Pool<HttpEndpoint>>, api_key: Option<SecretText>) -> Self {
        Self { pool, api_key }
    }

    fn has_another(&self, first: &EndpointLabel) -> bool {
        let mut endpoints = self.pool.endpoints().iter();
        !self.is_pinned() && endpoints.any(|endpoint| endpoint.label() != first)
    }

    fn is_pinned(&self) -> bool {
        let mut endpoints = self.pool.endpoints().iter();
        endpoints.any(|endpoint| endpoint.origin() == EndpointOrigin::Pinned)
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
        let (status, body) = endpoint
            .send_query(
                request.path(),
                request.query(),
                http.with_headers(key_header.as_slice())
                    .with_max_bytes(request.max_response_bytes()),
            )
            .await?
            .into_answer()?;
        let label = endpoint.label();
        if !(200..300).contains(&status) {
            return Err(Fault::read(&body).map_or_else(
                || NetError::Status { endpoint: label.clone(), status },
                |reason| refusal(label, status, &reason),
            ));
        }
        Ok(Answered::new(label.clone(), route, body))
    }
}

#[async_trait]
impl TronNode for PooledNode {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        let route = request.route();
        let standing = if route.is_indexer() { indexer_standing } else { wallet_standing };
        let classify = if route.is_indexer() {
            classify_indexer
        } else if matches!(route, Route::TransactionInfoById) {
            classify_unbounded
        } else {
            classify
        };
        let left_out = request.left_out().filter(|first| self.has_another(first));
        let standing = |endpoint: &Endpoint| match Some(endpoint.label()) {
            label if label == left_out => Standing::Excluded,
            label if label == request.first() => Standing::First,
            _ => standing(endpoint),
        };
        let best = BestAnswer::default();
        let called = self
            .pool
            .call_ranked(route.as_str(), classify, standing, async |endpoint: Arc<HttpEndpoint>| {
                let answer = self.exchange(&endpoint, request).await?;
                let label = endpoint.label();
                if answer.is_busy() {
                    return Err(answer.turned_away());
                }
                if let Some(reason) = answer.fault() {
                    return Err(refusal(label, 200, &reason));
                }
                if !is_readable(request, &answer.body) {
                    return Err(NetError::protocol(label, "the answer lacks what was asked for"));
                }
                let Some(detail) = answer.shortfall(request.wanted()) else {
                    return Ok(answer);
                };
                let is_empty = answer.is_empty();
                // Any other node may have dropped the block.
                if is_empty && !is_trongrid(label) {
                    return Err(NetError::passed_over(label, detail));
                }
                let rank =
                    answer.head_rank(request.wanted()).unwrap_or_else(|| u64::from(is_empty));
                Err(best.set_aside(label, rank, answer))
            })
            .await;
        best.settle(called).map_err(TronError::Net)
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        let is_pinned = self.is_pinned();
        let can_be_held = AtomicBool::new(false);
        let refusals = BestAnswer::default();
        let repeats = BestAnswer::default();
        let sent = self
            .pool
            .broadcast_once_ranked(
                preferred.route().as_str(),
                classify,
                wallet_standing,
                async |endpoint: Arc<HttpEndpoint>| {
                    let exchanged = match self.exchange(&endpoint, preferred).await {
                        Err(error) if has_status(&error, 404) || has_status(&error, 405) => {
                            self.exchange(&endpoint, fallback).await
                        }
                        other => other,
                    };
                    let answer = exchanged?;
                    if answer.is_busy() {
                        return Err(answer.turned_away());
                    }
                    let (rejection, is_held) = match BroadcastReply::read(&answer) {
                        Ok(BroadcastReply::Refused { rejection, can_be_held }) => {
                            (rejection, can_be_held)
                        }
                        Ok(BroadcastReply::Accepted { is_repeat: true, .. }) if !is_pinned => {
                            return Err(repeats.set_aside(endpoint.label(), 0, answer));
                        }
                        Ok(BroadcastReply::Accepted { .. }) | Err(_) => return Ok(answer),
                    };
                    can_be_held.fetch_or(is_held, Ordering::Relaxed);
                    if rejection.retry == RetryPolicy::TryAnotherEndpoint {
                        return Err(answer.turned_away());
                    }
                    if is_pinned {
                        return Ok(answer);
                    }
                    Err(refusals.set_aside(endpoint.label(), 0, answer))
                },
            )
            .await;
        let answered = match repeats.settle(sent) {
            Err(error) if error.is_unsent() => refusals.settle(Err(error)),
            answered => answered,
        };
        let can_be_held = can_be_held.into_inner();
        answered.map(|answer| Answered { can_be_held, ..answer }).map_err(|error| {
            TronError::Net(if can_be_held { error.possibly_sent() } else { error })
        })
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, TokenId, Transport, test_util::FakeClock};
    use jelly_net::test_util::{LoopbackHttp, ServedRequest, http_pool, http_pool_over};

    use super::*;
    use crate::client::TronClient;
    use crate::cursor::{Position, Stream};
    use crate::fixtures::{answered, body, header};
    use crate::test_util::{OWNER, RECIPIENT};
    use crate::{broadcast, raw};

    const TAKEN: &str = r#"{"result":true}"#;
    const TAPOS: &str = r#"{"result":false,"code":"TAPOS_ERROR"}"#;
    const BUSY: &str = r#"{"result":false,"code":"SERVER_BUSY"}"#;
    /// java-tron's answer when no peer takes a transaction it has put in its pool.
    const UNRELAYED: &str = r#"{"result":false,"code":"NOT_ENOUGH_EFFECTIVE_CONNECTION"}"#;
    /// java-tron notes the ID of a transaction before it judges it, and answers this from then on.
    const SEEN: &str = r#"{"result":false,"code":"DUP_TRANSACTION_ERROR"}"#;
    const THROWN: &str = r#"{"result":false,"code":"OTHER_ERROR"}"#;
    /// Stands for a connection that ended before the answer.
    const LOST: &str = "";

    #[derive(Debug, PartialEq, Eq)]
    enum Offer {
        Taken,
        /// Nobody has it.
        Refused,
        Unknown,
    }

    /// The first endpoint is the user's pin if `is_pinned`.
    async fn node_over(
        replies: &[&'static str],
        is_pinned: bool,
    ) -> (PooledNode, Vec<LoopbackHttp>) {
        let mut servers = Vec::new();
        for reply in replies {
            let reply = *reply;
            let status = if reply == LOST { "502 Bad Gateway" } else { "200 OK" };
            let server = LoopbackHttp::start(move |_| (status, reply.to_owned())).await;
            servers.push(server.expect("a loopback server"));
        }
        let endpoint = |(index, server): (usize, &LoopbackHttp)| {
            let origin =
                if is_pinned && index == 0 { EndpointOrigin::Pinned } else { EndpointOrigin::User };
            Endpoint::parse(ChainId::Tron, Transport::TronHttp, server.url())
                .expect("an endpoint url")
                .with_origin(origin)
        };
        let endpoints = servers.iter().enumerate().map(endpoint).collect();
        let clock = Arc::new(FakeClock::default());
        let pool = http_pool_over(ChainId::Tron, Transport::TronHttp, clock, endpoints);
        (PooledNode::new(pool, None), servers)
    }

    async fn offer(replies: &[&'static str], is_pinned: bool) -> (Offer, Vec<usize>) {
        let (node, servers) = node_over(replies, is_pinned).await;
        let client = TronClient::new(Arc::new(node));
        let raw_data =
            raw::transfer(&header(), &body(OWNER), &body(RECIPIENT), 1).expect("a transfer builds");
        let signed = raw::signed_bytes(&raw_data, &[7; raw::SIGNATURE_BYTES]);
        let outcome = match broadcast::deliver(&client, &signed).await {
            Ok(BroadcastReply::Accepted { .. }) => Offer::Taken,
            Ok(BroadcastReply::Refused { rejection, .. }) if rejection.retry.proves_absent() => {
                Offer::Refused
            }
            Err(error) if error.is_unsent() => Offer::Refused,
            Ok(BroadcastReply::Refused { .. }) | Err(_) => Offer::Unknown,
        };
        (outcome, servers.iter().map(|server| server.requests().len()).collect())
    }

    #[tokio::test]
    async fn a_second_opinion_comes_from_another_endpoint_unless_there_is_none_or_one_is_pinned() {
        const RECEIPT: &str = r#"{"id":"aa","blockNumber":7}"#;
        for (count, is_pinned, asked) in
            [(2, false, &[1, 1][..]), (1, false, &[2]), (2, true, &[2, 0])]
        {
            let (node, servers) = node_over(&[RECEIPT; 2][..count], is_pinned).await;
            let request = Request::transaction_info_by_id("aa");
            let first = node.call(&request).await.unwrap();
            node.call(&request.but(first.endpoint())).await.unwrap();
            let requests: Vec<usize> =
                servers.iter().map(|server| server.requests().len()).collect();
            assert_eq!(requests, asked, "{count} endpoints, pinned: {is_pinned}");
        }
    }

    #[tokio::test]
    async fn bug_a_send_is_refused_only_once_every_endpoint_asked_refuses_it() {
        for (replies, outcome, asked) in [
            (&[TAPOS, TAKEN][..], Offer::Taken, &[1, 1][..]),
            (&[TAPOS, TAPOS], Offer::Refused, &[1, 1]),
            (&[TAPOS], Offer::Refused, &[1]),
            (&[TAPOS, LOST], Offer::Unknown, &[1, 1]),
            (&[LOST, TAPOS], Offer::Unknown, &[1, 0]),
            (&[BUSY, TAPOS], Offer::Refused, &[1, 1]),
            (&[TAPOS, BUSY], Offer::Refused, &[1, 1]),
            (&[UNRELAYED, TAPOS], Offer::Unknown, &[1, 1]),
            (&[TAPOS, UNRELAYED], Offer::Unknown, &[1, 1]),
            (&[THROWN, TAPOS], Offer::Unknown, &[1, 1]),
            (&[UNRELAYED], Offer::Unknown, &[1]),
            (&[BUSY], Offer::Refused, &[1]),
            (&[BUSY, UNRELAYED], Offer::Unknown, &[1, 1]),
            (&[SEEN, TAKEN], Offer::Taken, &[1, 1]),
            (&[SEEN, SEEN], Offer::Taken, &[1, 1]),
            (&[SEEN], Offer::Taken, &[1]),
            (&[SEEN, TAPOS], Offer::Taken, &[1, 1]),
            (&[TAPOS, SEEN], Offer::Taken, &[1, 1]),
            (&[SEEN, LOST], Offer::Taken, &[1, 1]),
            (&[SEEN, THROWN], Offer::Taken, &[1, 1]),
        ] {
            assert_eq!(offer(replies, false).await, (outcome, asked.to_vec()), "{replies:?}");
        }
        let pinned = offer(&[TAPOS, TAKEN], true).await;
        assert_eq!(pinned, (Offer::Refused, vec![1, 0]), "no other host learns of the payment");
        assert_eq!(offer(&[SEEN, TAKEN], true).await, (Offer::Taken, vec![1, 0]));
    }

    #[tokio::test]
    async fn bug_an_answer_that_cannot_be_used_goes_to_the_next_endpoint() {
        const HEAD: &str = include_str!("../tests/fixtures/now_block.json");
        const PARAMETERS: &str = include_str!("../tests/fixtures/chain_parameters.json");
        const BALANCE: &str = include_str!("../tests/fixtures/constant_balance_of.json");
        const RECEIPT: &str = r#"{"id":"aa","blockNumber":7,"receipt":{"result":"SUCCESS"}}"#;
        const FAULT: &str = r#"{"Error":"class java.lang.NullPointerException : null"}"#;
        let usdt = TokenId::UsdtTrc20.contract();
        let past_the_database = HEAD.replace("85304913", "9223372036854775808");
        assert_ne!(past_the_database, HEAD);
        let account = format!(r#"{{"address":"{OWNER}","balance":7}}"#);
        let of_another = format!(r#"{{"address":"{RECIPIENT}","balance":7}}"#);
        let contract = format!(r#"{{"origin_address":"{RECIPIENT}"}}"#);
        let balance_of = || Request::balance_of(&body(OWNER), usdt);
        let measured = Request::measure_transfer(&body(OWNER), usdt, &body(RECIPIENT), 5);
        let receipt = || Request::transaction_info_by_id("aa");
        for (request, right, wrong) in [
            (Request::now_block(), HEAD, "{}"),
            (Request::now_block(), HEAD, r#"{"blockID":"00ff","block_header":{}}"#),
            (Request::now_block(), HEAD, &past_the_database),
            (Request::account(OWNER), &account, r#"{"balance":7}"#),
            (Request::account(OWNER), &account, &of_another),
            (Request::account(OWNER), &account, "<html>"),
            (Request::account(OWNER), &account, FAULT),
            (Request::account_resource(OWNER), "{}", r#"{"freeNetLimit":"600"}"#),
            (Request::chain_parameters(), PARAMETERS, r#"{"chainParameter":[]}"#),
            (balance_of(), BALANCE, r#"{"result":{"result":true}}"#),
            (measured, BALANCE, r#"{"result":{"result":true},"constant_result":["01"]}"#),
            (Request::contract(usdt), &contract, "{}"),
            (Request::transaction_by_id("aa"), r#"{"txID":"aa"}"#, r#"{"txID":"bb"}"#),
            (receipt(), RECEIPT, r#"{"id":"bb","blockNumber":7}"#),
            (receipt(), RECEIPT, r#"{"id":"aa","fee":5}"#),
            (receipt(), RECEIPT, r#"{"id":"aa","blockNumber":9223372036854775808}"#),
        ] {
            let answering = async |answer: &str| {
                let answer = answer.to_owned();
                LoopbackHttp::start(move |_| ("200 OK", answer.clone())).await.unwrap()
            };
            let (first, second) = (answering(wrong).await, answering(right).await);
            let urls = [first.url(), second.url()];
            let clock = Arc::new(FakeClock::default());
            let node =
                PooledNode::new(http_pool(ChainId::Tron, Transport::TronHttp, clock, &urls), None);
            for _ in 0..2 {
                assert_eq!(node.call(&request).await.unwrap().body, right, "{wrong}");
            }
            let asked = (first.requests().len(), second.requests().len());
            assert_eq!(asked, (1, 2), "{request:?}: the first loses its place, after {wrong}");
        }
    }

    #[test]
    fn a_page_without_a_list_is_no_page_and_one_with_an_odd_row_is() {
        for stream in Stream::ALL {
            let request = Request::history(stream, OWNER, &Position::default());
            for (body, is_page) in [
                (r#"{"success":true}"#, false),
                (r#"{"data":null}"#, false),
                (r#"{"data":[]}"#, true),
                (r#"{"data":[7]}"#, true),
            ] {
                assert_eq!(is_readable(&request, body), is_page, "{stream:?}: {body}");
            }
        }
    }

    #[tokio::test]
    async fn the_log_gets_the_reason_an_endpoint_gives_under_any_status() {
        for (status, answer, reason) in [
            ("403 Forbidden", r#"{"Error":"exceeded the allowed_rps(3)"}"#, "allowed_rps(3)"),
            ("400 Bad Request", r#"{"success":false,"error":"Invalid address"}"#, "Invalid"),
            ("200 OK", r#"{"Error":"class java.lang.Exception : null"}"#, "java.lang.Exception"),
            ("500 Internal Server Error", "<html>", "500"),
        ] {
            let server = LoopbackHttp::start(move |_| (status, answer.to_owned())).await.unwrap();
            let clock = Arc::new(FakeClock::default());
            let pool = http_pool(ChainId::Tron, Transport::TronHttp, clock, &[server.url()]);
            let node = PooledNode::new(pool, None);
            let error = node.call(&Request::account(OWNER)).await.expect_err("a refusal");
            assert!(format!("{error:?}").contains(reason), "{status}: {error:?}");
        }
    }

    #[tokio::test]
    async fn an_endpoint_without_the_hex_route_is_sent_the_json_form() {
        for status in ["404 Not Found", "405 Method Not Allowed"] {
            let server = LoopbackHttp::start(move |request| match request.path() {
                "/wallet/broadcasttransaction" => ("200 OK", r#"{"result":true}"#.to_owned()),
                _ => (status, "{}".to_owned()),
            })
            .await
            .unwrap();
            let clock = Arc::new(FakeClock::default());
            let pool = http_pool(ChainId::Tron, Transport::TronHttp, clock, &[server.url()]);
            let node = PooledNode::new(pool, None);
            let [preferred, fallback] =
                [Request::broadcast_hex(b"signed"), Request::broadcast_json("{}".to_owned())];
            let answer = node.broadcast(&preferred, &fallback).await.unwrap();
            assert_eq!(answer.body, r#"{"result":true}"#, "{status}");
            let requests = server.requests();
            let paths: Vec<&str> = requests.iter().map(ServedRequest::path).collect();
            assert_eq!(paths, [preferred.path(), fallback.path()], "{status}");
        }
    }

    #[test]
    fn an_api_key_never_reaches_a_debug_line() {
        let clock = Arc::new(FakeClock::default());
        let keyed = PooledNode::new(
            http_pool(ChainId::Tron, Transport::TronHttp, clock, &["https://node.invalid"]),
            Some(SecretText::new(String::from("SECRET-KEY"))),
        );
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
