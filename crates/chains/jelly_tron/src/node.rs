use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use jelly_core::{EndpointLabel, SecretText};
use jelly_net::{
    BestAnswer, Endpoint, EndpointOrigin, HttpEndpoint, HttpRequest, NetError, Outcome, Pool,
    Standing,
};
use parking_lot::Mutex;
use serde::{
    Deserialize,
    de::{DeserializeOwned, IgnoredAny},
};
use zeroize::Zeroizing;

use crate::abi;
use crate::broadcast::BroadcastReply;
use crate::error::TronError;
use crate::route::{MAX_RESPONSE_BYTES, Request, Route, Wanted};
use crate::rpc::{Account, ConstantCall, NowBlock, Resources, SmartContract};

const API_KEY_HEADER: &str = "TRON-PRO-API-KEY";

/// A node this far behind has stopped, and one this far ahead is wrong. A block comes every three
/// seconds.
const MAX_HEAD_GAP_MILLIS: u64 = 120_000;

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

/// A call answers `{}` to `Wanted::Transaction` only when an endpoint that keeps every block
/// has no such transaction.
///
/// A broadcast tries `fallback` on the same endpoint only when `preferred` answers 404 or 405,
/// since any other failure leaves the outcome unknown. An endpoint can keep bytes it refused, and
/// one behind the others refuses bytes they take. So all are offered them and two have to refuse
/// them, unless there is one or the user pinned it.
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
    fault: Option<String>,
}

impl Answered {
    pub fn new(endpoint: EndpointLabel, route: Route, body: String) -> Self {
        let fault = serde_json::from_str::<Fault>(&body).ok().and_then(Fault::message);
        Self { endpoint, route, body, fault }
    }

    pub(crate) fn into_endpoint(self) -> EndpointLabel {
        self.endpoint
    }

    fn is_busy(&self) -> bool {
        self.fault.as_ref().is_some_and(|detail| detail.contains(BUSY_FAULT))
    }

    fn turned_away(&self) -> NetError {
        NetError::rate_limited(&self.endpoint)
    }

    /// After [`NetError::PassedOver`], this answer is still one to settle for.
    fn shortfall(&self, request: &Request) -> Option<NetError> {
        let detail = match self.fault {
            Some(_) if self.is_busy() => return Some(self.turned_away()),
            Some(_) => "the request was refused",
            None if !self.is_readable(request) => {
                return Some(NetError::protocol(&self.endpoint, "the answer lacks what it is for"));
            }
            None => match request.wanted() {
                Wanted::HeadNear { now_millis } => {
                    let block: NowBlock = serde_json::from_str(&self.body).ok()?;
                    if block.timestamp_millis().abs_diff(now_millis) <= MAX_HEAD_GAP_MILLIS {
                        return None;
                    }
                    "the newest block is not from now"
                }
                Wanted::Transaction if self.is_empty() => "there is no such transaction",
                Wanted::Anything if self.is_call_not_run() => "it did not run the contract call",
                Wanted::Anything | Wanted::Transaction => return None,
            },
        };
        Some(NetError::passed_over(&self.endpoint, detail))
    }

    /// An error in another shape must not pass for an account without coins.
    fn is_readable(&self, request: &Request) -> bool {
        let outline = || serde_json::from_str::<Outline>(&self.body).unwrap_or_default();
        let subject = request.subject();
        match self.route {
            Route::ChainParameters => outline().parameters.first().is_some_and(Option::is_some),
            Route::Contract => {
                self.decode::<SmartContract>().is_ok_and(|contract| contract.origin().is_some())
            }
            _ if self.is_empty() => true,
            Route::NowBlock => outline().block_id.is_some(),
            Route::Account => self.decode::<Account>().is_ok_and(|account| account.is_at(subject)),
            Route::AccountResource => {
                self.decode::<Resources>().is_ok_and(|resources| resources.has_free_limit())
            }
            Route::ConstantContract => self.decode::<ConstantCall>().is_ok_and(|call| {
                let has_energy = call.energy_used() > 0 || subject != abi::TRANSFER_SIGNATURE;
                let has_answer = call.first_word().is_some() && has_energy;
                call.has_result() && (has_answer || call.failure().is_some())
            }),
            Route::TransactionById => outline().txid.as_deref() == Some(subject),
            Route::TransactionInfoById => {
                let receipt = outline();
                receipt.id.as_deref() == Some(subject) && receipt.block_number.is_some()
            }
            Route::NativeHistory | Route::TokenHistory | Route::InternalHistory => {
                outline().data.is_some()
            }
            Route::BroadcastHex | Route::BroadcastTransaction => true,
        }
    }

    fn is_call_not_run(&self) -> bool {
        self.route == Route::ConstantContract
            && serde_json::from_str::<ConstantCall>(&self.body).is_ok_and(|call| !call.has_run())
    }

    /// Among answers to settle for, the newest head or an archive's word counts most.
    fn rank(&self) -> u64 {
        let block: NowBlock = serde_json::from_str(&self.body).unwrap_or_default();
        block.timestamp_millis().unsigned_abs().max(u64::from(self.is_empty()))
    }

    fn is_empty(&self) -> bool {
        self.body.trim() == "{}"
    }

    pub(crate) fn decode<T: DeserializeOwned>(&self) -> Result<T, TronError> {
        if let Some(detail) = &self.fault {
            return Err(TronError::Fault {
                endpoint: self.endpoint.clone(),
                route: self.route,
                detail: detail.clone(),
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
    fn message(self) -> Option<String> {
        self.upper.or(self.error).filter(|text| !text.trim().is_empty())
    }
}

/// The members that tell an answer from an error in another shape. The rest can be megabytes.
#[derive(Debug, Default, Deserialize)]
struct Outline {
    #[serde(rename = "chainParameter", default)]
    parameters: Vec<Option<IgnoredAny>>,
    #[serde(rename = "blockID")]
    block_id: Option<IgnoredAny>,
    #[serde(rename = "txID")]
    txid: Option<String>,
    id: Option<String>,
    #[serde(rename = "blockNumber")]
    block_number: Option<u64>,
    data: Option<IgnoredAny>,
}

#[derive(Debug)]
pub struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    api_key: Option<SecretText>,
    /// The endpoint of the newest head, asked first since any other can be behind it.
    leader: Mutex<Option<EndpointLabel>>,
}

impl PooledNode {
    pub fn new(pool: Arc<Pool<HttpEndpoint>>, api_key: Option<SecretText>) -> Self {
        if api_key.is_some() {
            pool.lift_min_intervals();
        }
        Self { pool, api_key, leader: Mutex::default() }
    }

    /// A pin's word is enough, so no other host learns of the payment. `TronGrid` is asked about a
    /// transaction again, since no other one keeps every block.
    fn can_leave_out(&self, first: &EndpointLabel, wanted: Wanted) -> bool {
        let endpoints = self.pool.endpoints();
        let has_other = endpoints.iter().any(|endpoint| endpoint.label() != first);
        let is_pinned = endpoints.iter().any(|endpoint| {
            endpoint.label() == first && endpoint.origin() == EndpointOrigin::Pinned
        });
        has_other && !is_pinned && !(wanted == Wanted::Transaction && is_trongrid(first))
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
        let http = match request.body() {
            Some(body) => HttpRequest::post_json(body),
            None => HttpRequest::get(),
        };
        // The only form that keeps a query already in the endpoint's URL.
        let body = endpoint
            .send_query(
                request.path(),
                request.query(),
                http.with_headers(key_header.as_slice()).with_max_bytes(MAX_RESPONSE_BYTES),
            )
            .await?
            .into_body()?;
        Ok(Answered::new(endpoint.label().clone(), request.route(), body))
    }
}

#[async_trait]
impl TronNode for PooledNode {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        let route = request.route();
        let leader = self.leader.lock().clone();
        let left_out =
            request.left_out().filter(|first| self.can_leave_out(first, request.wanted()));
        let standing = |endpoint: &Endpoint| {
            if left_out == Some(endpoint.label()) {
                Standing::Excluded
            } else if route.is_indexer() {
                indexer_standing(endpoint)
            } else if leader.as_ref() == Some(endpoint.label()) {
                Standing::First
            } else {
                wallet_standing(endpoint)
            }
        };
        let is_unbounded = route.is_indexer() || matches!(route, Route::TransactionInfoById);
        let classify = if is_unbounded { classify_unbounded } else { classify };
        let best = BestAnswer::default();
        let called = self
            .pool
            .call_ranked(route.as_str(), classify, standing, async |endpoint: Arc<HttpEndpoint>| {
                let answer = self.exchange(&endpoint, request).await?;
                let Some(shortfall) = answer.shortfall(request) else {
                    return Ok(answer);
                };
                // Any other node may have dropped the block.
                let can_settle_for = !answer.is_empty() || is_trongrid(endpoint.label());
                if !can_settle_for || !matches!(shortfall, NetError::PassedOver { .. }) {
                    return Err(shortfall);
                }
                Err(best.set_aside(endpoint.label(), answer.rank(), answer))
            })
            .await;
        let answer = best.settle(called).map_err(TronError::Net)?;
        if route == Route::NowBlock {
            *self.leader.lock() = Some(answer.endpoint.clone());
        }
        Ok(answer)
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        let (refusals, repeats) = (BestAnswer::default(), BestAnswer::default());
        let refusal_count = AtomicUsize::new(0);
        let sent = self
            .pool
            .broadcast_once_ranked(
                preferred.route().as_str(),
                classify,
                wallet_standing,
                async |endpoint: Arc<HttpEndpoint>| {
                    let answer = match self.exchange(&endpoint, preferred).await {
                        Err(NetError::Status { status: 404 | 405, .. }) => {
                            self.exchange(&endpoint, fallback).await
                        }
                        other => other,
                    }?;
                    if answer.is_busy() {
                        return Err(answer.turned_away());
                    }
                    let is_pinned = endpoint.endpoint().origin() == EndpointOrigin::Pinned;
                    let rejection = match BroadcastReply::read(&answer) {
                        // It may have refused the bytes before, so the next one is offered them too.
                        Ok(BroadcastReply::Accepted { is_repeat: true, .. }) if !is_pinned => {
                            return Err(repeats.set_aside(endpoint.label(), 0, answer));
                        }
                        Ok(BroadcastReply::Refused(rejection)) => rejection,
                        Ok(BroadcastReply::Accepted { .. }) | Err(_) => return Ok(answer),
                    };
                    let is_absent = rejection.retry.proves_absent();
                    // No other host learns of a payment the user's own node refuses.
                    if is_absent && is_pinned {
                        return Ok(answer);
                    }
                    refusal_count.fetch_add(1, Ordering::Relaxed);
                    // java-tron can answer `NOT_ENOUGH_EFFECTIVE_CONNECTION` after it took the bytes
                    // into its pool, so such an answer has the last word.
                    Err(refusals.set_aside(endpoint.label(), u64::from(!is_absent), answer))
                },
            )
            .await;
        let is_lone = refusal_count.into_inner() == 1 && self.pool.endpoints().len() > 1;
        match repeats.settle(sent) {
            Err(NetError::AllFailed { chain, operation, attempts, .. }) if is_lone => {
                Err(NetError::AllFailed { chain, operation, attempts, has_sent: true })
            }
            Err(error) if error.is_unsent() => refusals.settle(Err(error)),
            sent => sent,
        }
        .map_err(TronError::Net)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, TokenId, Transport, test_util::FakeClock};
    use jelly_net::test_util::{LoopbackHttp, ServedRequest, http_pool, http_pool_over};
    use serde_json::Value;

    use super::*;
    use crate::client::TronClient;
    use crate::cursor::Stream;
    use crate::fixtures::{answered, body, header};
    use crate::history::Page;
    use crate::route::Order;
    use crate::test_util::{OWNER, RECIPIENT};
    use crate::{broadcast, raw};

    /// The first of them is the user's pin if `is_pinned`.
    async fn serving(answers: &[&'static str], is_pinned: bool) -> (PooledNode, Vec<LoopbackHttp>) {
        let mut servers = Vec::new();
        let mut endpoints = Vec::new();
        for &answer in answers {
            let status = if answer.is_empty() { "502 Bad Gateway" } else { "200 OK" };
            let server = LoopbackHttp::start(move |_| (status, answer.to_owned())).await.unwrap();
            let is_pin = is_pinned && servers.is_empty();
            let origin = if is_pin { EndpointOrigin::Pinned } else { EndpointOrigin::User };
            let endpoint = Endpoint::parse(ChainId::Tron, Transport::TronHttp, server.url());
            endpoints.push(endpoint.unwrap().with_origin(origin));
            servers.push(server);
        }
        let clock = Arc::new(FakeClock::default());
        let pool = http_pool_over(ChainId::Tron, Transport::TronHttp, clock, endpoints);
        (PooledNode::new(pool, None), servers)
    }

    #[tokio::test]
    async fn bug_a_send_is_refused_only_once_every_endpoint_refuses_it() {
        const TAKEN: &str = r#"{"result":true}"#;
        const STALE: &str = r#"{"result":false,"code":"TAPOS_ERROR"}"#;
        const UNRELAYED: &str = r#"{"result":false,"code":"NOT_ENOUGH_EFFECTIVE_CONNECTION"}"#;
        const BUSY: &str = r#"{"Error":"lack of computing resources"}"#;
        const LOST: &str = "";
        for (answers, is_pinned, last_word) in [
            ([STALE, TAKEN], false, Some(TAKEN)),
            ([STALE, STALE], false, Some(STALE)),
            ([STALE, LOST], false, None),
            ([STALE, BUSY], false, None),
            ([UNRELAYED, STALE], false, Some(UNRELAYED)),
            ([STALE, UNRELAYED], false, Some(UNRELAYED)),
            ([STALE, TAKEN], true, Some(STALE)),
        ] {
            let (node, _servers) = serving(&answers, is_pinned).await;
            let [preferred, fallback] =
                [Request::broadcast_hex(b"signed"), Request::broadcast_json("{}".to_owned())];
            let answer = node.broadcast(&preferred, &fallback).await;
            if let Err(TronError::Net(error)) = &answer {
                assert!(!error.is_unsent(), "the one that refused it can have it: {answers:?}");
            }
            assert_eq!(answer.ok().map(|answer| answer.body).as_deref(), last_word, "{answers:?}");
        }
    }

    #[tokio::test]
    async fn a_second_opinion_comes_from_another_endpoint_unless_there_is_none_or_one_is_pinned() {
        const RECEIPT: &str = r#"{"id":"aa","blockNumber":7}"#;
        for (count, is_pinned, asked) in
            [(2, false, &[1, 1][..]), (1, false, &[2]), (2, true, &[2, 0])]
        {
            let (node, servers) = serving(&[RECEIPT; 2][..count], is_pinned).await;
            let request = Request::transaction_info_by_id("aa");
            let first = node.call(&request).await.unwrap();
            node.call(&request.but(Some(&first.endpoint))).await.unwrap();
            let requests: Vec<usize> =
                servers.iter().map(|server| server.requests().len()).collect();
            assert_eq!(requests, asked, "{count} endpoints, pinned: {is_pinned}");
        }
    }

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

    async fn offer(replies: &[&'static str], is_pinned: bool) -> (Offer, Vec<usize>) {
        let (node, servers) = serving(replies, is_pinned).await;
        let client = TronClient::new(Arc::new(node));
        let raw_data =
            raw::transfer(&header(), &body(OWNER), &body(RECIPIENT), 1).expect("a transfer builds");
        let signed = raw::signed_bytes(&raw_data, &[7; raw::SIGNATURE_BYTES]);
        let outcome = match broadcast::deliver(&client, &signed).await {
            Ok(BroadcastReply::Accepted { .. }) => Offer::Taken,
            Ok(BroadcastReply::Refused(rejection)) if rejection.retry.proves_absent() => {
                Offer::Refused
            }
            Err(TronError::Net(error)) if error.is_unsent() => Offer::Refused,
            Ok(BroadcastReply::Refused(_)) | Err(_) => Offer::Unknown,
        };
        (outcome, servers.iter().map(|server| server.requests().len()).collect())
    }

    #[tokio::test]
    async fn bug_a_send_is_refused_only_once_every_endpoint_asked_refuses_it() {
        for (replies, outcome, asked) in [
            (&[TAPOS, TAKEN][..], Offer::Taken, &[1, 1][..]),
            (&[TAPOS, TAPOS], Offer::Refused, &[1, 1]),
            (&[TAPOS], Offer::Refused, &[1]),
            (&[TAPOS, LOST], Offer::Unknown, &[1, 1]),
            (&[LOST, TAPOS], Offer::Unknown, &[1, 0]),
            (&[UNRELAYED, TAPOS], Offer::Unknown, &[1, 1]),
            (&[TAPOS, UNRELAYED], Offer::Unknown, &[1, 1]),
            (&[THROWN, TAPOS], Offer::Unknown, &[1, 1]),
            (&[UNRELAYED], Offer::Unknown, &[1]),
            (&[BUSY, TAPOS], Offer::Unknown, &[1, 1]),
            (&[BUSY], Offer::Unknown, &[1]),
            (&[BUSY, UNRELAYED], Offer::Unknown, &[1, 1]),
            (&[SEEN, TAKEN], Offer::Taken, &[1, 1]),
            (&[SEEN, LOST], Offer::Taken, &[1, 1]),
            (&[SEEN, TAPOS, TAPOS], Offer::Taken, &[1, 1, 1]),
            (&[SEEN], Offer::Taken, &[1]),
            (&[TAPOS, SEEN], Offer::Taken, &[1, 1]),
        ] {
            assert_eq!(offer(replies, false).await, (outcome, asked.to_vec()), "{replies:?}");
        }
        let pinned = offer(&[TAPOS, TAKEN], true).await;
        assert_eq!(pinned, (Offer::Refused, vec![1, 0]), "no other host learns of the payment");
        let pinned = offer(&[SEEN, TAKEN], true).await;
        assert_eq!(pinned, (Offer::Taken, vec![1, 0]), "nor of one it has seen");
    }

    #[tokio::test]
    async fn bug_an_answer_that_cannot_be_used_goes_to_the_next_endpoint() {
        const HEAD: &str = include_str!("../tests/fixtures/now_block.json");
        const PARAMETERS: &str = include_str!("../tests/fixtures/chain_parameters.json");
        const RESOURCES: &str = include_str!("../tests/fixtures/account_resource.json");
        const BALANCE: &str = include_str!("../tests/fixtures/constant_balance_of.json");
        const RECEIPT: &str = r#"{"id":"aa","blockNumber":7,"receipt":{"result":"SUCCESS"}}"#;
        const FAULT: &str = r#"{"Error":"class java.lang.NullPointerException : null"}"#;
        const NO_KEY: &str = r#"{"success":false,"message":"no key"}"#;
        let usdt = TokenId::UsdtTrc20.contract();
        let account = format!(r#"{{"address":"{OWNER}","balance":7}}"#);
        let of_another = format!(r#"{{"address":"{RECIPIENT}","balance":7}}"#);
        let in_text = format!(r#"{{"address":"{OWNER}","balance":"7"}}"#);
        let contract = format!(r#"{{"origin_address":"{RECIPIENT}"}}"#);
        let balance_of = || Request::balance_of(&body(OWNER), usdt);
        let measured = Request::measure_transfer(&body(OWNER), usdt, &body(RECIPIENT), 5);
        let receipt = || Request::transaction_info_by_id("aa");
        let head =
            || Request::now_block().wanting(Wanted::HeadNear { now_millis: 1_786_585_800_000 });
        let a_day_ahead = HEAD.replace("1786585806000", "1786672206000");
        assert_ne!(a_day_ahead, HEAD);
        for (request, right, wrong) in [
            (head(), HEAD, "{}"),
            (head(), HEAD, r#"{"blockID":"00ff","block_header":{}}"#),
            (head(), HEAD, &a_day_ahead),
            (Request::account(OWNER), &account, r#"{"balance":7}"#),
            (Request::account(OWNER), &account, &of_another),
            (Request::account(OWNER), &account, &in_text),
            (Request::account(OWNER), &account, "<html>"),
            (Request::account(OWNER), &account, FAULT),
            (Request::account_resource(OWNER), RESOURCES, NO_KEY),
            (Request::account_resource(OWNER), "{}", r#"{"freeNetLimit":"600"}"#),
            (Request::account_resource(OWNER), "{}", r#"{"freeNetLimit":600,"NetLimit":"5"}"#),
            (Request::chain_parameters(), PARAMETERS, NO_KEY),
            (Request::chain_parameters(), PARAMETERS, r#"{"chainParameter":[]}"#),
            (balance_of(), BALANCE, NO_KEY),
            (balance_of(), BALANCE, r#"{"result":{"result":true}}"#),
            (measured, BALANCE, r#"{"result":{"result":true},"constant_result":["01"]}"#),
            (Request::contract(usdt), &contract, NO_KEY),
            (Request::contract(usdt), &contract, "{}"),
            (Request::transaction_by_id("aa"), r#"{"txID":"aa"}"#, NO_KEY),
            (Request::transaction_by_id("aa"), r#"{"txID":"aa"}"#, r#"{"txID":"bb"}"#),
            (receipt(), RECEIPT, NO_KEY),
            (receipt(), RECEIPT, r#"{"id":"bb","blockNumber":7}"#),
            (receipt(), RECEIPT, r#"{"id":"aa","fee":5}"#),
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
            let request = Request::history(stream, OWNER, Order::NewestFirst, 1, None);
            for (body, is_page) in [
                (r#"{"success":true}"#, false),
                (r#"{"data":null}"#, false),
                (r#"{"data":[]}"#, true),
                (r#"{"data":[7]}"#, true),
            ] {
                let answer = answered(stream.route(), body);
                let is_read = answer.is_readable(&request) && answer.decode::<Page>().is_ok();
                assert_eq!(is_read, is_page, "{stream:?}: {body}");
            }
        }
    }

    #[tokio::test]
    async fn bug_an_error_in_another_shape_is_not_taken_for_an_account_without_coins() {
        const ACCOUNT: &str = r#"{"address":"TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp","balance":7}"#;
        let (node, servers) =
            serving(&[r#"{"success":false,"message":"no key"}"#, ACCOUNT], false).await;
        for _ in 0..2 {
            let answer = node.call(&Request::account("TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp")).await;
            assert_eq!(answer.unwrap().body, ACCOUNT);
        }
        assert_eq!(servers[0].requests().len(), 1, "and its endpoint loses its place");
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
        let fault: Result<Value, TronError> =
            answered(Route::Account, r#"{"Error":"class org.tron.core Exception"}"#).decode();
        let error = fault.expect_err("a fault is not an answer");
        assert!(matches!(error, TronError::Fault { route: Route::Account, .. }), "{error:?}");

        let lower: Result<Value, TronError> =
            answered(Route::Account, r#"{"error":"bad request"}"#).decode();
        assert!(matches!(lower, Err(TronError::Fault { .. })));

        // A healthy node sends an empty `Error` for an absent row.
        let fine: Value =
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
