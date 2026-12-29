use std::collections::HashMap;
use std::fmt;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel, FailureKind};
use jelly_net::{
    Endpoint, EndpointOrigin, HttpEndpoint, HttpRequest, JsonRpcBatch, JsonRpcRequest, NetError,
    Pool, Standing, unparsed,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::{RawValue, to_raw_value};

use crate::broadcast::BroadcastReply;
use crate::error::{self, ANCHOR_NOT_FOUND, INVALID_REQUEST, NODE_UNHEALTHY, PARSE_ERROR};
use crate::method::Method;
use crate::rpc::{
    BlockhashInfo, Commitment, CommitmentQuery, Contextual, EpochInfo, PrioritizationFee,
    RawAccount, SignatureRow, SignatureStatus, Simulation, TransactionRow,
};

const TARGET: &str = "jelly::solana::node";
const MISSHAPEN: &str = "the result is not the shape that was asked for";

/// Agave reports its local ledger's first slot while its long-term storage fails, so an archive
/// can pass for a pruned node for a while.
const PRUNED_RECHECK: Duration = Duration::from_secs(600);
const SINGLES_RECHECK: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub struct RpcCall {
    method: Method,
    params: Box<RawValue>,
    least_expiry_height: u64,
}

impl RpcCall {
    /// `params` is the whole positional list, usually a tuple.
    pub(crate) fn new<P: Serialize>(method: Method, params: &P) -> Self {
        let params = to_raw_value(params).expect("rpc parameters are plain json values");
        Self { method, params, least_expiry_height: 0 }
    }

    /// A node behind the network hands out a blockhash that is already dead at `block_height`.
    pub(crate) fn blockhash(commitment: Commitment, block_height: u64) -> Self {
        let query = (CommitmentQuery { commitment, min_context_slot: None },);
        Self { least_expiry_height: block_height, ..Self::new(Method::GetLatestBlockhash, &query) }
    }

    pub const fn method(&self) -> Method {
        self.method
    }

    pub fn params(&self) -> &RawValue {
        &self.params
    }
}

#[derive(Debug, Clone)]
pub struct Answered {
    endpoint: EndpointLabel,
    results: Vec<(EndpointLabel, Box<RawValue>)>,
}

impl Answered {
    pub fn new(endpoint: EndpointLabel, results: Vec<Box<RawValue>>) -> Self {
        let results = results.into_iter().map(|result| (endpoint.clone(), result)).collect();
        Self { endpoint, results }
    }

    pub(crate) const fn endpoint(&self) -> &EndpointLabel {
        &self.endpoint
    }

    pub(crate) fn decode<T: DeserializeOwned>(&self) -> Result<T, NetError> {
        self.decode_at(0)
    }

    pub(crate) fn decode_at<T: DeserializeOwned>(&self, index: usize) -> Result<T, NetError> {
        let missing =
            || NetError::protocol(&self.endpoint, "a batch answered with too few results");
        let (endpoint, raw) = self.results.get(index).ok_or_else(missing)?;
        serde_json::from_str(raw.get()).map_err(|source| unparsed(endpoint, &source, MISSHAPEN))
    }

    /// False only after a batch fell back to single calls, since each fails over on its own.
    pub(crate) fn is_same_endpoint(&self, first: usize, second: usize) -> bool {
        self.results
            .get(first)
            .zip(self.results.get(second))
            .is_some_and(|((first, _), (second, _))| first == second)
    }
}

/// `call` tries endpoints until one answers, `batch` keeps call order, and `broadcast` tries
/// one endpoint only, so a transport failure leaves the outcome unknown.
///
/// A refused `getFirstAvailableBlock` answers `null`, in a batch too. So does a signature page
/// whose `before` the endpoint's ledger doesn't hold.
#[async_trait]
pub trait SolanaNode: Send + Sync + fmt::Debug {
    async fn call(&self, call: &RpcCall) -> Result<Answered, NetError>;

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, NetError>;

    /// Like `batch`, but one endpoint answers every call, and the calls fail over together.
    async fn batch_from_one(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        self.batch(calls).await
    }

    /// Keeps call order, and only a node that reports a ledger back to slot zero just before the
    /// read answers. Any other node reads an old transaction as one that doesn't exist.
    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError>;

    async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, NetError>;
}

#[derive(Debug, Clone, Copy)]
enum Ledger {
    Whole,
    Pruned { recheck_at: Deadline },
}

pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    clock: Arc<dyn Clock>,
    next_id: AtomicU64,
    /// Endpoints that refused a batch and then took a call alone, and when to try a batch again.
    singles: Mutex<HashMap<EndpointLabel, Deadline>>,
    /// Covers only the endpoints asked for an archive read.
    ledgers: Mutex<HashMap<EndpointLabel, Ledger>>,
    /// Took the last broadcast.
    last_taker: Mutex<Option<EndpointLabel>>,
}

impl fmt::Debug for PooledNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledNode")
            .field("chain", &self.pool.chain())
            .field("endpoints", &self.pool.endpoints().len())
            .finish_non_exhaustive()
    }
}

impl PooledNode {
    pub(crate) fn new(pool: Arc<Pool<HttpEndpoint>>, clock: Arc<dyn Clock>) -> Self {
        Self {
            pool,
            clock,
            next_id: AtomicU64::new(1),
            singles: Mutex::default(),
            ledgers: Mutex::default(),
            last_taker: Mutex::default(),
        }
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn document(&self, call: &RpcCall) -> Result<JsonRpcRequest, NetError> {
        JsonRpcRequest::new(self.next_id(), call.method().as_str(), &call.params())
    }

    async fn one(&self, call: &RpcCall) -> Result<Answered, NetError> {
        let method = call.method();
        let request = self.document(call)?;
        self.pool
            .call(method.as_str(), error::classify, move |endpoint: Arc<HttpEndpoint>| {
                let request = request.clone();
                async move {
                    let answer = endpoint.rpc(&request, None).await;
                    let result = usable(endpoint.label(), call, answer)?;
                    Ok(Answered::new(endpoint.label().clone(), vec![result]))
                }
            })
            .await
    }

    async fn sequentially(&self, first: &RpcCall, rest: &[RpcCall]) -> Result<Answered, NetError> {
        let mut answered = self.one(first).await?;
        for call in rest {
            answered.results.extend(self.one(call).await?.results);
        }
        Ok(answered)
    }
}

#[async_trait]
impl SolanaNode for PooledNode {
    async fn call(&self, call: &RpcCall) -> Result<Answered, NetError> {
        self.one(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        let (first, rest) = calls.split_first().expect("a batch carries at least one call");
        if rest.is_empty() {
            return self.one(first).await;
        }
        // `jelly_net` matches answers to ids, reorders them, and checks the count.
        match self.batch_from_one(calls).await {
            Err(error) if should_retry_singly(&error) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "no endpoint answered a batch, so each call goes out alone"
                );
                self.sequentially(first, rest).await
            }
            answered => answered,
        }
    }

    async fn batch_from_one(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        let method = calls.first().expect("a batch carries at least one call").method();
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let (singles, clock) = (&self.singles, self.clock.as_ref());
        self.pool
            .call(method.as_str(), error::classify, move |endpoint: Arc<HttpEndpoint>| {
                let items = items.clone();
                async move { answer_on(&endpoint, calls, &items, singles, clock).await }
            })
            .await
    }

    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        let method = calls.first().expect("an archive read carries at least one call").method();
        let first_block = self.document(&RpcCall::new(Method::GetFirstAvailableBlock, &[(); 0]))?;
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let singles = &self.singles;
        let clock = self.clock.as_ref();
        let ledgers = &self.ledgers;
        let standing = |endpoint: &Endpoint| match ledgers.lock().get(endpoint.label()) {
            Some(Ledger::Whole) => Standing::Preferred,
            Some(Ledger::Pruned { recheck_at }) if !recheck_at.is_expired(clock) => {
                Standing::Excluded
            }
            Some(Ledger::Pruned { .. }) | None => Standing::Fallback,
        };
        self.pool
            .call_ranked(method.as_str(), error::classify, standing, move |endpoint| {
                let (first_block, items) = (first_block.clone(), items.clone());
                async move {
                    let label = endpoint.label().clone();
                    let first_slot: u64 = endpoint.rpc(&first_block, None).await?;
                    if first_slot > 0 {
                        let recheck_at = clock.deadline_in(PRUNED_RECHECK);
                        ledgers.lock().insert(label.clone(), Ledger::Pruned { recheck_at });
                        return Err(NetError::passed_over(
                            &label,
                            "it does not keep the whole ledger",
                        ));
                    }
                    ledgers.lock().insert(label, Ledger::Whole);
                    answer_on(&endpoint, calls, &items, singles, clock).await
                }
            })
            .await
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, NetError> {
        let request = self.document(call)?;
        let last_taker = self.last_taker.lock().clone();
        // A node retries what it took by itself, so a resend helps only at another. A pin keeps
        // the other hosts from learning of the payment.
        let standing = |endpoint: &Endpoint| {
            if last_taker.as_ref() == Some(endpoint.label())
                && endpoint.origin() != EndpointOrigin::Pinned
            {
                Standing::Fallback
            } else {
                Standing::Preferred
            }
        };
        self.pool
            .broadcast_once_ranked(
                Method::SendTransaction.as_str(),
                error::classify,
                standing,
                move |endpoint: Arc<HttpEndpoint>| {
                    let request = request.clone();
                    async move {
                        let label = endpoint.label();
                        let body = endpoint
                            .send("", HttpRequest::post_json(request.as_str()))
                            .await?
                            .into_body()?;
                        let reply = match BroadcastReply::read(label, &body) {
                            // Agave checks its health before it forwards anything.
                            Err(NetError::Rpc { code: NODE_UNHEALTHY, .. }) => {
                                return Err(NetError::passed_over(label, "it is behind"));
                            }
                            reply => reply?,
                        };
                        *self.last_taker.lock() = Some(label.clone());
                        Ok(reply)
                    }
                },
            )
            .await
    }
}

/// Checked while the pool can still pass over the endpoint.
fn usable(
    endpoint: &EndpointLabel,
    call: &RpcCall,
    answer: Result<Box<RawValue>, NetError>,
) -> Result<Box<RawValue>, NetError> {
    let method = call.method();
    let result = match (method, answer) {
        (Method::GetFirstAvailableBlock, Err(NetError::Rpc { .. }))
        | (Method::GetSignaturesForAddress, Err(NetError::Rpc { code: ANCHOR_NOT_FOUND, .. })) => {
            return Ok(RawValue::NULL.to_owned());
        }
        (_, answer) => answer?,
    };
    check_shape(method, &result).map_err(|source| unparsed(endpoint, &source, MISSHAPEN))?;
    let is_dead = method == Method::GetLatestBlockhash
        && serde_json::from_str::<Contextual<BlockhashInfo>>(result.get())
            .is_ok_and(|read| read.value.last_valid_block_height < call.least_expiry_height);
    if is_dead {
        return Err(NetError::passed_over(endpoint, "its newest blockhash has already expired"));
    }
    Ok(result)
}

fn check_shape(method: Method, result: &RawValue) -> serde_json::Result<()> {
    fn reads<T: DeserializeOwned>(result: &RawValue) -> serde_json::Result<()> {
        serde_json::from_str::<T>(result.get()).map(drop)
    }
    match method {
        Method::GetGenesisHash | Method::SendTransaction => reads::<String>(result),
        Method::GetFirstAvailableBlock => reads::<Option<u64>>(result),
        Method::GetEpochInfo => reads::<EpochInfo>(result),
        Method::GetMinimumBalanceForRentExemption => reads::<u64>(result),
        Method::GetBalance => reads::<Contextual<u64>>(result),
        Method::GetAccountInfo => reads::<Contextual<Option<RawAccount>>>(result),
        Method::GetLatestBlockhash => reads::<Contextual<BlockhashInfo>>(result),
        Method::GetRecentPrioritizationFees => reads::<Vec<PrioritizationFee>>(result),
        Method::GetSignaturesForAddress => reads::<Vec<SignatureRow>>(result),
        Method::GetSignatureStatuses => reads::<Contextual<Vec<Option<SignatureStatus>>>>(result),
        Method::GetTransaction => reads::<Option<TransactionRow>>(result),
        Method::SimulateTransaction => reads::<Contextual<Simulation>>(result),
    }
}

/// A call's own error fails them all.
async fn answer_on(
    endpoint: &HttpEndpoint,
    calls: &[RpcCall],
    items: &[JsonRpcRequest],
    singles: &Mutex<HashMap<EndpointLabel, Deadline>>,
    clock: &dyn Clock,
) -> Result<Answered, NetError> {
    let retry_at = singles.lock().get(endpoint.label()).copied();
    let is_one_at_a_time = items.len() < 2 || retry_at.is_some_and(|at| !at.is_expired(clock));
    let answers = if is_one_at_a_time {
        answer_each(endpoint, items).await?
    } else {
        match endpoint.rpc_batch(&JsonRpcBatch::new(items), None).await {
            // The official endpoint answers any batch of two or more as rate limited, however
            // idle the caller was, and takes the same calls one at a time. A real limit refuses
            // the single call too.
            Err(
                NetError::RateLimited { .. }
                | NetError::Status { status: 413, .. }
                | NetError::Rpc { code: PARSE_ERROR | INVALID_REQUEST, .. },
            ) => {
                let (first, rest) = items.split_first().expect("a batch carries at least one call");
                let mut answers = answer_each(endpoint, from_ref(first)).await?;
                singles.lock().insert(endpoint.label().clone(), clock.deadline_in(SINGLES_RECHECK));
                answers.extend(answer_each(endpoint, rest).await?);
                answers
            }
            answered => answered?,
        }
    };
    let results = calls
        .iter()
        .zip(answers)
        .map(|(call, answer)| usable(endpoint.label(), call, answer))
        .collect::<Result<_, _>>()?;
    Ok(Answered::new(endpoint.label().clone(), results))
}

/// A call's own error stays with its answer, as in a batch.
async fn answer_each(
    endpoint: &HttpEndpoint,
    items: &[JsonRpcRequest],
) -> Result<Vec<Result<Box<RawValue>, NetError>>, NetError> {
    let mut answers = Vec::with_capacity(items.len());
    for item in items {
        answers.push(match endpoint.rpc::<Box<RawValue>>(item, None).await {
            Err(error @ NetError::Rpc { .. }) => Err(error),
            answer => Ok(answer?),
        });
    }
    Ok(answers)
}

/// Some gateways ignore batches but answer single calls, which looks like a timeout. So does a
/// network that came back, so nothing remembers it.
fn should_retry_singly(error: &NetError) -> bool {
    matches!(
        *error,
        NetError::AllFailed { ref attempts, .. }
            if attempts.iter().any(|attempt| {
                matches!(attempt.kind, FailureKind::Timeout | FailureKind::Protocol)
            })
    )
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        ChainAdapter as _, ChainId, CursorBytes, CursorScope, CursorStore as _, EndpointAttempt,
        ScanStream, SystemClock, Transport,
        test_util::{FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder, endpoint},
    };
    use jelly_net::test_util::{LoopbackHttp, http_pool};
    use serde_json::{Value, json};

    use super::*;
    use crate::adapter::SolanaAdapter;
    use crate::client::{SolanaClient, Source};
    use crate::config::SolanaConfig;
    use crate::cursor::{SignatureCursor, Walk};
    use crate::fixtures::OWNER;
    use crate::route::Route;

    /// Building a pool opens no socket, so nothing is identified.
    fn pool(urls: &[&str]) -> Arc<Pool<HttpEndpoint>> {
        http_pool(ChainId::Solana, Transport::HttpJsonrpc, Arc::new(SystemClock), urls)
    }

    fn node(urls: &[&str]) -> PooledNode {
        PooledNode::new(pool(urls), Arc::new(SystemClock))
    }

    async fn archive_read(node: &PooledNode) -> NetError {
        let read = RpcCall::new(Method::GetTransaction, &("sig",));
        node.archive(&[read]).await.expect_err("no endpoint serves the read")
    }

    fn attempted(error: &NetError) -> Vec<String> {
        let NetError::AllFailed { attempts, .. } = error else {
            panic!("an exhausted walk reports its attempts: {error:?}");
        };
        attempts.iter().map(|attempt| attempt.endpoint.to_string()).collect()
    }

    #[tokio::test]
    async fn an_archive_read_passes_over_an_endpoint_known_to_be_pruned() {
        let pruned = serving(&[(Method::GetFirstAvailableBlock, "1000")]).await;
        let archive = serving(&[(Method::GetFirstAvailableBlock, "0")]).await;
        let node = node(&[pruned.url(), archive.url()]);

        let first = archive_read(&node).await;
        assert_eq!(attempted(&first), [pruned.url(), archive.url()]);
        let second = archive_read(&node).await;
        assert_eq!(attempted(&second), [archive.url()], "the pruned endpoint is not walked");
        assert_eq!(pruned.requests().len(), 1, "only its first block was asked");
    }

    #[tokio::test]
    async fn an_archive_read_sends_nothing_once_every_endpoint_is_known_to_be_pruned() {
        let pruned = serving(&[(Method::GetFirstAvailableBlock, "1000")]).await;
        let clock = Arc::new(FakeClock::default());
        let node = PooledNode::new(pool(&[pruned.url()]), Arc::<FakeClock>::clone(&clock));

        assert_eq!(attempted(&archive_read(&node).await), [pruned.url()]);
        let error = archive_read(&node).await;
        assert!(matches!(error, NetError::NoEndpoints { .. }), "{error:?}");
        assert_eq!(pruned.requests().len(), 1, "only the first read asked it");

        clock.advance(PRUNED_RECHECK);
        assert_eq!(attempted(&archive_read(&node).await), [pruned.url()]);
        assert_eq!(pruned.requests().len(), 2, "it may have been an archive all along");
    }

    /// Answers one call at a time, and refuses any method not in `results`.
    async fn serving(results: &'static [(Method, &'static str)]) -> LoopbackHttp {
        refusing_batches("429 Too Many Requests", results).await
    }

    async fn refusing_batches(
        status: &'static str,
        results: &'static [(Method, &'static str)],
    ) -> LoopbackHttp {
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            if call.is_array() {
                return (status, String::from("{}"));
            }
            let served = results.iter().find(|(method, _)| call["method"] == method.as_str());
            match served {
                Some((_, result)) => {
                    let id = &call["id"];
                    ("200 OK", format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#))
                }
                None => ("429 Too Many Requests", String::from("{}")),
            }
        })
        .await
        .expect("a loopback server")
    }

    async fn answering(
        answer: impl Fn(&str, &Value) -> Result<Value, i64> + Send + Sync + 'static,
    ) -> LoopbackHttp {
        LoopbackHttp::json_rpc(move |method, params| {
            answer(method, params).map_err(|code| (code, "refused"))
        })
        .await
        .expect("a loopback server")
    }

    #[tokio::test]
    async fn an_endpoint_that_refuses_only_batches_answers_one_call_at_a_time() {
        let official = serving(&[
            (Method::GetMinimumBalanceForRentExemption, "0"),
            (Method::GetFirstAvailableBlock, "0"),
        ])
        .await;
        let clock = Arc::new(FakeClock::default());
        let node = PooledNode::new(pool(&[official.url()]), Arc::<FakeClock>::clone(&clock));
        let calls = [rent_call(), rent_call(), rent_call()];

        assert_eq!(node.batch(&calls).await.unwrap().results.len(), 3);
        assert_eq!(official.requests().len(), 4, "the batch, then each call");
        assert_eq!(node.batch(&calls).await.unwrap().results.len(), 3);
        assert_eq!(node.archive(&calls).await.unwrap().results.len(), 3);
        assert_eq!(official.requests().len(), 11, "no second batch, and one first block");
        clock.advance(SINGLES_RECHECK);
        node.batch(&calls).await.unwrap();
        assert_eq!(official.requests().len(), 15, "a batch again, in case it was only busy");
    }

    #[tokio::test]
    async fn an_endpoint_over_its_limit_is_not_taken_for_one_that_refuses_batches() {
        let busy = serving(&[]).await;
        let node = node(&[busy.url()]);
        node.batch(&[rent_call(), rent_call()]).await.unwrap_err();
        assert!(node.singles.lock().is_empty());
    }

    impl PooledNode {
        fn take_no_batches(&self) {
            let labels = self.pool.endpoints().iter().map(|endpoint| endpoint.label().clone());
            self.singles.lock().extend(labels.map(|label| (label, Deadline::NEVER)));
        }
    }

    #[tokio::test]
    async fn a_first_block_from_another_node_does_not_end_a_history() {
        let garbling_all_but = |served: Method, result: &'static str| {
            LoopbackHttp::start(move |request| {
                let call: Value = serde_json::from_str(&request.body).expect("a json request");
                let body = if call["method"] == served.as_str() {
                    format!(r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#, call["id"])
                } else {
                    String::from("{}")
                };
                ("200 OK", body)
            })
        };
        let pruned = garbling_all_but(Method::GetSignaturesForAddress, "[]").await.unwrap();
        let archive = garbling_all_but(Method::GetFirstAvailableBlock, "0").await.unwrap();
        let node = node(&[pruned.url(), archive.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());

        let config = SolanaConfig::default();
        let mut walk = Walk::new(SignatureCursor::default(), &config, 10_000_000);
        let request = walk.next_page().expect("a first page");
        let pages = client.signature_pages(&[("address", request)], 0, Source::Any).await.unwrap();
        assert_eq!(archive.requests().len(), 2, "the second call failed over");
        for page in pages {
            walk.accept(page);
        }
        assert!(!walk.finish(0, false).is_complete());
    }

    #[tokio::test]
    async fn an_endpoint_that_refuses_the_first_block_still_serves_its_signature_pages() {
        let cases = [(true, 1), (false, 2)];
        for (code, (is_batching, asked)) in [-32601, -32600, -32602, -32005]
            .into_iter()
            .flat_map(|code| cases.map(|case| (code, case)))
        {
            let server = answering(move |method, _| {
                if method == Method::GetFirstAvailableBlock.as_str() {
                    Err(code)
                } else {
                    Ok(json!([]))
                }
            })
            .await;
            let node = node(&[server.url()]);
            if !is_batching {
                node.take_no_batches();
            }
            let config = SolanaConfig::default();
            let client = SolanaClient::new(Arc::new(node), &config);

            let mut walk = Walk::new(SignatureCursor::default(), &config, 10_000_000);
            let request = walk.next_page().expect("a first page");
            let pages =
                client.signature_pages(&[("address", request)], 0, Source::Any).await.unwrap();
            let requests = server.requests().len();
            let case = format!("code {code}, batching: {is_batching}");
            assert_eq!(requests, asked, "{case}");
            for page in pages {
                walk.accept(page);
            }
            assert!(!walk.finish(0, false).is_complete(), "{case}: no first block ends no history");
        }
    }

    /// Agave without long-term storage refuses a `before` its ledger no longer holds with `-32020`.
    #[tokio::test]
    async fn bug_a_backfill_anchor_the_node_has_pruned_does_not_hold_back_newer_history() {
        const TRANSACTION: &str = include_str!("../tests/fixtures/tx_native_transfer.json");
        let server = answering(|method, params| match method {
            "getEpochInfo" => Ok(json!({ "absoluteSlot": 10_000_000, "blockHeight": 9_000_000 })),
            "getFirstAvailableBlock" => Ok(json!(9_500_000)),
            "getBalance" => Ok(json!({ "value": 0 })),
            "getAccountInfo" => Ok(json!({ "value": null })),
            "getTransaction" => Ok(serde_json::from_str(TRANSACTION).expect("a transaction")),
            "getSignaturesForAddress" if params[1]["before"] == "pruned" => Err(-32020),
            "getSignaturesForAddress" if params[0] == OWNER.to_string() => {
                Ok(json!([{ "signature": "newer", "slot": 9_999_999 }]))
            }
            _ => Ok(json!([])),
        })
        .await;
        let half_read = json!({ "version": 2, "scan": {
            "newest": "read",
            "backfillBefore": "pruned",
            "throughSlot": 9_600_000,
            "backfillComplete": false,
        } });
        let cursors = Arc::new(MemoryCursorStore::new());
        cursors
            .advance(
                CursorScope::Address(7),
                ScanStream::SolanaSignatures,
                CursorBytes::new(half_read.to_string().into_bytes()),
            )
            .await
            .unwrap();
        let node = node(&[server.url()]);
        let adapter = SolanaAdapter::new(
            Arc::new(node),
            cursors,
            Arc::new(SystemClock),
            Vec::new(),
            None,
            SolanaConfig::default(),
        );
        let owner = WatchedAddressBuilder::new(7, ChainId::Solana, &OWNER.to_string()).build();
        adapter.set_watch_set(&[owner]).await.unwrap();

        let events = FakeEventSink::new();
        let outcome = adapter.sync(Deadline::NEVER, &events).await;
        let recorded: Vec<String> =
            events.records().iter().map(|record| record.txid.value().to_owned()).collect();
        assert_eq!(recorded, ["newer"], "only older history waits for an archive: {outcome:?}");
    }

    #[tokio::test]
    async fn bug_an_endpoint_whose_answer_cannot_be_read_is_passed_over_for_the_next() {
        let broken = answering(|_, _| Ok(Value::Null)).await;
        let working = answering(|_, _| Ok(json!({ "absoluteSlot": 7, "blockHeight": 6 }))).await;
        let node = node(&[broken.url(), working.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let tip = client.tip(Commitment::Confirmed, 0).await;
        assert!(
            tip.as_ref().is_ok_and(|tip| tip.slot == 7),
            "a slot of null is no answer, and the next endpoint has one: {tip:?}"
        );
    }

    #[tokio::test]
    async fn bug_a_blockhash_the_wallet_has_already_seen_expire_is_asked_of_the_next_endpoint() {
        const BLOCK_HEIGHT: u64 = 1_000;
        let handing_out = |expiry_height: u64| {
            answering(move |method, _| {
                Ok(match method {
                    "getLatestBlockhash" => json!({ "context": { "slot": 1 }, "value": {
                        "blockhash": "HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA",
                        "lastValidBlockHeight": expiry_height,
                    } }),
                    "getBalance" => json!({ "context": { "slot": 1 }, "value": 0 }),
                    _ => json!({ "context": { "slot": 1 }, "value": null }),
                })
            })
        };
        let route = Route::native(OWNER, OWNER);
        for is_batching in [true, false] {
            let behind = handing_out(BLOCK_HEIGHT - 1).await;
            let current = handing_out(BLOCK_HEIGHT + 150).await;
            let read = async |urls: &[&str]| {
                let node = node(urls);
                if !is_batching {
                    node.take_no_batches();
                }
                let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
                client.build_reads(&route, BLOCK_HEIGHT, &[]).await
            };

            let reads = read(&[behind.url(), current.url()]).await;
            assert!(
                reads.as_ref().is_ok_and(|reads| {
                    reads.blockhash.last_valid_block_height == BLOCK_HEIGHT + 150
                }),
                "batching: {is_batching}, the second endpoint has a live one: {reads:?}"
            );
            let reads = read(&[behind.url()]).await;
            assert!(reads.is_err(), "a payment on a dead blockhash can never land: {reads:?}");
        }
    }

    #[tokio::test]
    async fn bug_a_batch_refused_with_http_413_is_sent_one_call_at_a_time() {
        let server = refusing_batches(
            "413 Payload Too Large",
            &[(Method::GetMinimumBalanceForRentExemption, "7")],
        )
        .await;
        let node = node(&[server.url()]);
        let answered = node.batch(&[rent_call(), rent_call()]).await;
        assert!(
            answered.as_ref().is_ok_and(|answered| answered.results.len() == 2),
            "the endpoint answers each call alone, and refuses the same batch in every pass: \
             {answered:?}"
        );
    }

    #[tokio::test]
    async fn an_archive_that_stops_reaching_slot_zero_answers_no_more_reads() {
        let first_slot = Arc::new(AtomicU64::new(0));
        let reported = Arc::clone(&first_slot);
        let server = LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let result = if call["method"] == Method::GetFirstAvailableBlock.as_str() {
                json!(reported.load(Ordering::SeqCst))
            } else {
                Value::Null
            };
            ("200 OK", json!({ "jsonrpc": "2.0", "id": call["id"], "result": result }).to_string())
        })
        .await
        .expect("a loopback server");
        let node = node(&[server.url()]);

        node.archive(&[RpcCall::new(Method::GetTransaction, &("sig",))]).await.unwrap();
        first_slot.store(1_000, Ordering::SeqCst);
        assert_eq!(attempted(&archive_read(&node).await), [server.url()]);
        let asked: Vec<String> = server
            .requests()
            .iter()
            .map(|request| {
                let call: Value = serde_json::from_str(&request.body).expect("a json request");
                call["method"].as_str().expect("a method").to_owned()
            })
            .collect();
        assert_eq!(asked, ["getFirstAvailableBlock", "getTransaction", "getFirstAvailableBlock"]);
    }

    /// Agave's code for a node that hasn't reached the slot a read is for.
    #[tokio::test]
    async fn bug_a_node_behind_the_slot_a_read_is_for_is_passed_over_for_the_next() {
        let behind = answering(|_, _| Err(-32016)).await;
        let current = answering(|_, _| Ok(json!({ "context": { "slot": 9 }, "value": 7 }))).await;
        let node = node(&[behind.url(), current.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let holdings = client.holdings(&[OWNER], &[], 9).await.unwrap();
        assert_eq!(holdings[0].lamports, 7);
        let asked = &behind.requests()[0].body;
        assert!(asked.contains(r#""minContextSlot":9"#), "{asked}");
    }

    #[tokio::test]
    async fn bug_a_node_that_is_behind_passes_the_broadcast_on_and_a_resend_goes_to_another() {
        let taking = || answering(|_, _| Ok(json!("sig")));
        let servers = [answering(|_, _| Err(-32005)).await, taking().await, taking().await];
        let node = node(&servers.each_ref().map(LoopbackHttp::url));
        let call = RpcCall::new(Method::SendTransaction, &("bytes",));
        for asked in [[1, 1, 0], [2, 1, 1]] {
            let reply = node.broadcast(&call).await.unwrap();
            assert!(matches!(reply, BroadcastReply::Accepted { .. }), "{reply:?}");
            assert_eq!(servers.each_ref().map(|server| server.requests().len()), asked);
        }
    }

    fn answered(results: &[&str]) -> Answered {
        Answered::new(
            endpoint(),
            results
                .iter()
                .map(|text| RawValue::from_string((*text).to_owned()).expect("valid json"))
                .collect(),
        )
    }

    fn rent_call() -> RpcCall {
        RpcCall::new(Method::GetMinimumBalanceForRentExemption, &(0,))
    }

    #[test]
    fn a_call_serializes_its_parameter_list_and_keeps_its_method() {
        let call = RpcCall::new(
            Method::GetBalance,
            &(
                "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
                CommitmentQuery { commitment: Commitment::Confirmed, min_context_slot: None },
            ),
        );
        assert_eq!(call.method(), Method::GetBalance);
        assert_eq!(
            call.params().get(),
            r#"["9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",{"commitment":"confirmed"}]"#
        );
        assert_eq!(rent_call().params().get(), "[0]");
    }

    #[test]
    fn an_answer_decodes_by_position_and_names_the_endpoint_when_it_cannot() {
        let batch = answered(&["7", "null", "{\"nope\":1}"]);
        assert_eq!(batch.decode_at::<u64>(0).expect("a slot"), 7);
        assert_eq!(batch.decode_at::<Option<u64>>(1).expect("null"), None);

        let error = batch.decode_at::<u64>(2).expect_err("an object is not a slot number");
        let rendered = error.to_string();
        assert!(rendered.contains("node.invalid"), "{rendered}");
        assert!(!rendered.contains("nope"), "{rendered}");
        batch.decode_at::<u64>(9).expect_err("out of range");
    }

    fn failed(kind: FailureKind) -> NetError {
        NetError::AllFailed {
            chain: ChainId::Solana,
            operation: "getBalance",
            attempts: vec![EndpointAttempt::new(endpoint(), kind, String::from("no answer"))],
            has_sent: true,
        }
    }

    #[test]
    fn a_rate_limit_does_not_retry_the_batch_as_single_calls() {
        assert!(!should_retry_singly(&failed(FailureKind::RateLimited)));
    }

    #[test]
    fn a_timeout_shaped_failure_earns_a_single_call_retry() {
        assert!(should_retry_singly(&failed(FailureKind::Timeout)));
        assert!(!should_retry_singly(&failed(FailureKind::Connect)));
    }
}
