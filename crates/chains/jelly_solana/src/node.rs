use std::collections::HashMap;
use std::fmt;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel, FailureKind, RetryPolicy};
use jelly_net::{
    Endpoint, EndpointOrigin, HttpEndpoint, HttpRequest, JsonRpcBatch, JsonRpcRequest, NetError,
    Pool, Standing, unparsed,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::{RawValue, to_raw_value};

use crate::broadcast::BroadcastReply;
use crate::error::{
    self, ANCHOR_NOT_FOUND, INVALID_REQUEST, MIN_CONTEXT_SLOT_NOT_REACHED, NODE_UNHEALTHY,
    PARSE_ERROR,
};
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
    /// The endpoint whose word this call checks. Only a pool with no other asks it again.
    checked: Option<EndpointLabel>,
}

impl RpcCall {
    /// `params` is the whole positional list, usually a tuple.
    pub(crate) fn new<P: Serialize>(method: Method, params: &P) -> Self {
        let params = to_raw_value(params).expect("rpc parameters are plain json values");
        Self { method, params, least_expiry_height: 0, checked: None }
    }

    /// A node behind the network hands out a blockhash that is already dead at `block_height`.
    pub(crate) fn blockhash(commitment: Commitment, block_height: u64) -> Self {
        let query = (CommitmentQuery { commitment, min_context_slot: None },);
        Self { least_expiry_height: block_height, ..Self::new(Method::GetLatestBlockhash, &query) }
    }

    pub(crate) fn checking(self, endpoint: Option<&EndpointLabel>) -> Self {
        Self { checked: endpoint.cloned(), ..self }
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

/// `call` tries endpoints until one answers, and `batch` keeps call order.
///
/// `broadcast` stops at the first endpoint that takes the bytes or may have them, so a transport
/// failure leaves the outcome unknown. One that refuses them can still land them later, so a second
/// one has to refuse them too, if there is one.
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
    /// Which endpoint last took each payment, by its bytes.
    last_takers: Mutex<HashMap<String, EndpointLabel>>,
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
            last_takers: Mutex::default(),
        }
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// A pin is asked alone, since it keeps other hosts from learning of a payment.
    fn has_another(&self, endpoint: &EndpointLabel) -> bool {
        let mut endpoints = self.pool.endpoints().iter();
        endpoints.clone().all(|other| other.origin() != EndpointOrigin::Pinned)
            && endpoints.any(|other| other.label() != endpoint)
    }

    fn standing(&self, call: &RpcCall, endpoint: &Endpoint) -> Standing {
        let is_checked = call.checked.as_ref() == Some(endpoint.label());
        if is_checked && self.has_another(endpoint.label()) {
            Standing::Excluded
        } else {
            Standing::Preferred
        }
    }

    fn document(&self, call: &RpcCall) -> Result<JsonRpcRequest, NetError> {
        JsonRpcRequest::new(self.next_id(), call.method().as_str(), &call.params())
    }

    async fn one(&self, call: &RpcCall) -> Result<Answered, NetError> {
        let method = call.method();
        let request = self.document(call)?;
        let standing = |endpoint: &Endpoint| self.standing(call, endpoint);
        self.pool
            .call_ranked(method.as_str(), error::classify, standing, move |endpoint| {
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
        let first = calls.first().expect("a batch carries at least one call");
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let (singles, clock) = (&self.singles, self.clock.as_ref());
        let standing = |endpoint: &Endpoint| self.standing(first, endpoint);
        self.pool
            .call_ranked(first.method().as_str(), error::classify, standing, move |endpoint| {
                let items = items.clone();
                async move { answer_on(&endpoint, calls, &items, singles, clock).await }
            })
            .await
    }

    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        let first = calls.first().expect("an archive read carries at least one call");
        let first_block = self.document(&RpcCall::new(Method::GetFirstAvailableBlock, &[(); 0]))?;
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let singles = &self.singles;
        let clock = self.clock.as_ref();
        let ledgers = &self.ledgers;
        let standing = |endpoint: &Endpoint| match ledgers.lock().get(endpoint.label()) {
            _ if self.standing(first, endpoint) == Standing::Excluded => Standing::Excluded,
            Some(Ledger::Whole) => Standing::Preferred,
            Some(Ledger::Pruned { recheck_at }) if !recheck_at.is_expired(clock) => {
                Standing::Excluded
            }
            Some(Ledger::Pruned { .. }) | None => Standing::Fallback,
        };
        self.pool
            .call_ranked(first.method().as_str(), error::classify, standing, move |endpoint| {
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
        // The options after the bytes differ between a first attempt and a resend.
        let bytes = call.params().get().split('"').nth(1).unwrap_or_default();
        let last_taker = self.last_takers.lock().get(bytes).cloned();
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
        let has_refused = &AtomicBool::new(false);
        let behind = &Mutex::new(Vec::new());
        let mut sent = self
            .pool
            .broadcast_once_ranked(
                Method::SendTransaction.as_str(),
                error::classify,
                standing,
                |endpoint: Arc<HttpEndpoint>| {
                    let request = request.clone();
                    async move {
                        let label = endpoint.label();
                        let body = endpoint
                            .send("", HttpRequest::post_json(request.as_str()))
                            .await?
                            .into_body()?;
                        match BroadcastReply::read(label, &body) {
                            // Agave checks its health before it forwards anything.
                            Err(NetError::Rpc { code: NODE_UNHEALTHY, .. }) => {
                                behind.lock().push(label.clone());
                                Err(NetError::passed_over(label, "it is behind"))
                            }
                            Ok(BroadcastReply::Refused(rejection))
                                if rejection.retry != RetryPolicy::AlreadyLanded
                                    && self.has_another(label)
                                    && !has_refused.swap(true, Ordering::Relaxed) =>
                            {
                                Err(NetError::set_aside(label, "it refused the transaction"))
                            }
                            reply => {
                                self.last_takers.lock().insert(bytes.to_owned(), label.clone());
                                reply
                            }
                        }
                    }
                },
            )
            .await;
        if let Err(NetError::AllFailed { has_sent, .. }) = &mut sent {
            *has_sent |= has_refused.load(Ordering::Relaxed)
                || matches!(behind.lock().as_slice(), [only] if self.has_another(only));
        }
        sent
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
        (Method::GetTransaction, Err(NetError::Rpc { code: MIN_CONTEXT_SLOT_NOT_REACHED, .. })) => {
            return Err(NetError::set_aside(endpoint, "it is behind"));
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
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use jelly_core::{
        Amount, ChainAdapter as _, ChainError, ChainId, CursorBytes, CursorScope, CursorStore as _,
        EndpointAttempt, KeyKind, RawTx, RejectionKind, ScanStream, SignedTx, SystemClock,
        Transport, TxId, TxOutcome,
        test_util::{
            FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
            balances, endpoint, key_material,
        },
    };
    use jelly_net::test_util::{LoopbackHttp, http_pool, http_pool_over};
    use serde_json::{Value, json};

    use super::*;
    use crate::adapter::SolanaAdapter;
    use crate::client::{SolanaClient, Source, Tip};
    use crate::config::{NATIVE, SolanaConfig};
    use crate::cursor::{SignatureCursor, Walk};
    use crate::error::PREFLIGHT_FAILED;
    use crate::fixtures::{OWNER, PEER, tracked};
    use crate::route::Route;
    use crate::state::States;
    use crate::sync::{self, PassInputs};
    use crate::watched;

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

    #[tokio::test]
    async fn an_endpoint_that_refuses_batches_is_offered_one_again_later() {
        for status in ["429 Too Many Requests", "413 Payload Too Large"] {
            let server =
                refusing_batches(status, &[(Method::GetMinimumBalanceForRentExemption, "7")]).await;
            let clock = Arc::new(FakeClock::default());
            let node = PooledNode::new(pool(&[server.url()]), Arc::<FakeClock>::clone(&clock));
            let calls = [rent_call(), rent_call()];
            for asked in [3, 5] {
                node.batch(&calls).await.unwrap();
                assert_eq!(server.requests().len(), asked, "{status}");
            }
            clock.advance(SINGLES_RECHECK);
            node.batch(&calls).await.unwrap();
            assert_eq!(server.requests().len(), 8, "{status}");
        }
    }

    #[tokio::test]
    async fn a_batch_refused_as_a_document_is_sent_one_call_at_a_time() {
        for (code, is_for_each_call) in
            [(-32700, false), (-32600, false), (-32700, true), (-32600, true)]
        {
            let server = LoopbackHttp::start(move |request| {
                let asked: Value = serde_json::from_str(&request.body).expect("a json request");
                let refuse = |id: &Value| {
                    let error = json!({ "code": code, "message": "no batches" });
                    json!({ "jsonrpc": "2.0", "id": id, "error": error })
                };
                let body = match asked.as_array() {
                    Some(calls) if is_for_each_call => {
                        calls.iter().map(|call| refuse(&call["id"])).collect()
                    }
                    Some(_) => refuse(&Value::Null),
                    None => json!({ "jsonrpc": "2.0", "id": asked["id"], "result": 7 }),
                };
                ("200 OK", body.to_string())
            })
            .await
            .expect("a loopback server");
            let node = node(&[server.url()]);
            for asked in [3, 5] {
                let answered = node.batch(&[rent_call(), rent_call()]).await.unwrap();
                assert_eq!(answered.results.len(), 2, "{code}, each: {is_for_each_call}");
                if !is_for_each_call {
                    assert_eq!(server.requests().len(), asked, "{code}");
                }
            }
        }
    }

    /// Hosts answer this for a missing key, which says nothing about the request.
    #[tokio::test]
    async fn bug_a_host_that_calls_a_valid_request_invalid_is_passed_over_for_the_next() {
        for status in ["200 OK", "401 Unauthorized", "403 Forbidden"] {
            for code in [-32600, -32700] {
                let refusing = LoopbackHttp::start(move |_| {
                    let error = json!({ "code": code, "message": "Must be authenticated!" });
                    (status, json!({ "jsonrpc": "2.0", "id": 1, "error": error }).to_string())
                })
                .await
                .expect("a loopback server");
                let working = serving(&[(Method::GetMinimumBalanceForRentExemption, "7")]).await;
                let node = node(&[refusing.url(), working.url()]);
                node.take_no_batches();
                node.call(&rent_call()).await.expect("the second endpoint answers");
                assert_eq!(refusing.requests().len(), 1, "{status}, {code}");
                node.call(&rent_call()).await.expect("the second endpoint answers");
                assert_eq!(refusing.requests().len(), 1, "{status}, {code}: it lost its place");
                node.singles.lock().clear();
                node.batch(&[rent_call(), rent_call()]).await.expect("one at a time");
            }
        }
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
        let half_read = json!({ "version": 3, "scan": {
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
    async fn bug_a_page_start_no_archive_knows_holds_back_only_its_own_history() {
        let archive = answering(|method, params| match method {
            "getFirstAvailableBlock" => Ok(json!(0)),
            _ if params[1]["before"] == "lost" => Err(-32020),
            _ => Ok(json!([])),
        })
        .await;
        let config = SolanaConfig::default();
        let client = SolanaClient::new(Arc::new(node(&[archive.url()])), &config);
        let mut walks = ["lost", "known"].map(|before| {
            let cursor = SignatureCursor {
                backfill_before: Some(before.to_owned()),
                should_ask_archive: true,
                ..SignatureCursor::default()
            };
            Walk::new(cursor, &config, 10_000_000)
        });
        let requests = walks.each_ref().map(|walk| ("address", walk.next_page().unwrap()));
        let pages = client.signature_pages(&requests, 0, Source::Archive).await.unwrap();
        for (walk, page) in walks.iter_mut().zip(pages) {
            walk.accept(page);
        }
        assert_eq!(walks.map(|walk| walk.finish(0, false).is_complete()), [false, true]);
    }

    #[tokio::test]
    async fn bug_an_endpoint_whose_answer_cannot_be_read_is_passed_over_for_the_next() {
        let broken = answering(|_, _| Ok(Value::Null)).await;
        let working = answering(|_, _| Ok(json!({ "absoluteSlot": 7, "blockHeight": 6 }))).await;
        let node = node(&[broken.url(), working.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let tip = client.tip(Commitment::Confirmed, 0, None).await;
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

    #[tokio::test]
    async fn a_missing_status_is_judged_by_how_far_the_endpoint_that_reported_it_has_come() {
        const NO_STATUS: &str = r#"{"context":{"slot":7},"value":[null]}"#;
        let ahead = serving(&[]).await;
        let behind = serving(&[(Method::GetSignatureStatuses, NO_STATUS)]).await;
        let node = node(&[ahead.url(), behind.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        for (slot, block_height) in [(7, 300), (8, 0)] {
            let tip = Tip { slot, block_height: 300 };
            let readings = client.statuses(&["signature"], tip, None).await.unwrap();
            assert_eq!((readings.len(), readings[0].block_height), (1, block_height), "{slot}");
        }
    }

    /// Two nodes behind one name, and only the first keeps the whole ledger.
    #[tokio::test]
    async fn bug_a_first_slot_from_another_node_does_not_vouch_for_a_listing() {
        let first_slot = AtomicU64::new(0);
        let server = answering(move |method, _| match method {
            "getFirstAvailableBlock" => Ok(json!(first_slot.fetch_add(500, Ordering::SeqCst))),
            "getEpochInfo" => Ok(json!({ "absoluteSlot": 1_000, "blockHeight": 1_000 })),
            _ => Ok(json!([])),
        })
        .await;
        let node = node(&[server.url()]);
        node.take_no_batches();
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let tip = Tip { slot: 1_000, block_height: 1_000 };
        let listing = client.listing(&tracked("sig", 7), tip, Source::Any, None).await.unwrap();
        assert_eq!(listing.first_slot, Some(500));
    }

    /// Agave refuses such a read with -32016.
    fn is_ahead_of(slot: u64, params: &Value) -> bool {
        let query = params.as_array().and_then(|params| params.last());
        let wanted = query.and_then(|query| query["minContextSlot"].as_u64());
        wanted.is_some_and(|wanted| wanted > slot)
    }

    /// What one node knows, shared with the test that moves it on.
    #[derive(Debug)]
    struct View {
        slot: AtomicU64,
        lamports: AtomicU64,
    }

    impl View {
        const fn new(slot: u64, lamports: u64) -> Self {
            Self { slot: AtomicU64::new(slot), lamports: AtomicU64::new(lamports) }
        }

        /// Serves a wallet without history, and refuses a read for a slot past its own.
        async fn serve(self: &Arc<Self>) -> LoopbackHttp {
            let view = Arc::clone(self);
            answering(move |method, params| {
                let slot = view.slot.load(Ordering::SeqCst);
                if is_ahead_of(slot, params) {
                    return Err(-32016);
                }
                let value = |value: Value| json!({ "context": { "slot": slot }, "value": value });
                Ok(match method {
                    "getEpochInfo" => json!({ "absoluteSlot": slot, "blockHeight": slot / 2 }),
                    "getFirstAvailableBlock" => json!(0),
                    "getBalance" => value(json!(view.lamports.load(Ordering::SeqCst))),
                    "getAccountInfo" => value(Value::Null),
                    _ => json!([]),
                })
            })
            .await
        }
    }

    #[tokio::test]
    async fn bug_a_balance_from_a_node_behind_the_tip_is_asked_of_the_next_endpoint() {
        let (behind, current) = (Arc::new(View::new(900, 1)), Arc::new(View::new(1_000, 2)));
        let servers = [behind.serve().await, current.serve().await];
        let node = node(&servers.each_ref().map(LoopbackHttp::url));
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        for (least_slot, lamports) in [(900, 1), (901, 2)] {
            let holdings = client.holdings(&[OWNER], &[], least_slot).await.unwrap();
            assert_eq!(holdings[0].lamports, lamports, "a read for slot {least_slot}");
        }
        client.holdings(&[OWNER], &[], 1_001).await.unwrap_err();
    }

    #[tokio::test]
    async fn bug_an_account_and_a_transaction_come_from_no_endpoint_that_is_behind_them() {
        const TRANSACTION: &str = include_str!("../tests/fixtures/tx_native_transfer.json");
        let at = |slot: u64, account: Value, transaction: Value| {
            answering(move |method, params| {
                if is_ahead_of(slot, params) {
                    return Err(-32016);
                }
                Ok(match method {
                    "getTransaction" => transaction.clone(),
                    _ => json!({ "context": { "slot": slot }, "value": account }),
                })
            })
        };
        let account = json!({ "owner": OWNER.to_string(), "data": ["", "base64"] });
        let transaction = serde_json::from_str(TRANSACTION).expect("a transaction");
        let behind = at(900, Value::Null, Value::Null).await;
        let current = at(1_000, account, transaction).await;
        let node = node(&[behind.url(), current.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let row = |slot| SignatureRow { signature: String::from("sig"), slot };
        for (slot, is_found) in [(900, false), (901, true)] {
            let accounts = client.accounts(&[OWNER], Some(slot)).await.unwrap();
            assert_eq!(accounts[0].is_some(), is_found, "at {slot}");
            let transaction = client.transaction(&row(slot), Source::Any).await.unwrap();
            assert_eq!(transaction.is_some(), is_found, "in {slot}");
        }
        client.accounts(&[OWNER], Some(1_001)).await.unwrap_err();
        let newer = client.transaction(&row(1_001), Source::Any).await.unwrap();
        assert!(newer.is_none(), "no endpoint has it yet, which is no failure");
    }

    fn adapter_over(
        node: PooledNode,
        clock: &Arc<FakeClock>,
        cursors: Arc<MemoryCursorStore>,
    ) -> SolanaAdapter {
        let clock = Arc::<FakeClock>::clone(clock);
        let config = SolanaConfig::default();
        SolanaAdapter::new(Arc::new(node), cursors, clock, Vec::new(), None, config)
    }

    /// Runs a pass and gives the balance it reported.
    async fn balance_of_a_pass(adapter: &SolanaAdapter) -> Amount {
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.expect("a pass");
        let balances = balances(&events.drain());
        balances.iter().find(|(_, asset, _)| *asset == NATIVE).expect("a SOL balance").2
    }

    #[tokio::test]
    async fn bug_a_node_that_stopped_is_passed_over_for_one_that_goes_on() {
        let (stopped, current) = (Arc::new(View::new(10_000, 1)), Arc::new(View::new(10_000, 1)));
        let clock = Arc::new(FakeClock::default());
        let (first, second) = (stopped.serve().await, current.serve().await);
        let pool_clock = Arc::<FakeClock>::clone(&clock);
        let urls = [first.url(), second.url()];
        let pool = http_pool(ChainId::Solana, Transport::HttpJsonrpc, pool_clock, &urls);
        let node = PooledNode::new(pool, Arc::<FakeClock>::clone(&clock));
        let adapter = adapter_over(node, &clock, Arc::default());
        let owner = WatchedAddressBuilder::new(7, ChainId::Solana, &OWNER.to_string()).build();
        adapter.set_watch_set(&[owner]).await.unwrap();
        assert_eq!(balance_of_a_pass(&adapter).await, Amount::from(1_u64));

        current.slot.store(10_300, Ordering::SeqCst);
        current.lamports.store(2, Ordering::SeqCst);
        clock.advance(Duration::from_secs(30));
        assert_eq!(balance_of_a_pass(&adapter).await, Amount::from(1_u64), "slots can be skipped");
        clock.advance(Duration::from_secs(30));
        for _ in 0..2 {
            assert_eq!(balance_of_a_pass(&adapter).await, Amount::from(2_u64));
        }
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

    /// Both bodies are Agave's, from `test_rpc_send_transaction_preflight`.
    #[tokio::test]
    async fn bug_a_node_that_is_behind_passes_the_broadcast_on() {
        const UNHEALTHY: &str = r#"{"jsonrpc":"2.0","error":{"code":-32005,"message":"Node is behind by 42 slots","data":{"numSlotsBehind":42}},"id":1}"#;
        const STALE: &str = r#"{"jsonrpc":"2.0","error":{"code":-32002,"message":"Transaction simulation failed: Blockhash not found","data":{"accounts":null,"err":"BlockhashNotFound","fee":null,"innerInstructions":null,"loadedAccountsDataSize":0,"loadedAddresses":null,"logs":[],"postBalances":null,"postTokenBalances":null,"preBalances":null,"preTokenBalances":null,"replacementBlockhash":null,"returnData":null,"unitsConsumed":0}},"id":1}"#;
        const ACCEPTED: &str = r#"{"jsonrpc":"2.0","result":"sig","id":1}"#;
        let replying = async |body: &'static str| {
            LoopbackHttp::start(move |_| ("200 OK", body.to_owned())).await.expect("a server")
        };
        let call = RpcCall::new(Method::SendTransaction, &("bytes",));

        let (behind, current) = (replying(UNHEALTHY).await, replying(ACCEPTED).await);
        let reply = node(&[behind.url(), current.url()]).broadcast(&call).await.unwrap();
        assert!(matches!(reply, BroadcastReply::Accepted { .. }), "{reply:?}");
        assert_eq!(current.requests()[0].body, behind.requests()[0].body, "the same bytes");

        let error = node(&[behind.url()]).broadcast(&call).await.unwrap_err();
        assert!(matches!(error, NetError::AllFailed { .. }), "{error:?}");

        let stale = replying(STALE).await;
        let reply = node(&[stale.url()]).broadcast(&call).await.unwrap();
        let BroadcastReply::Refused(rejection) = reply else { panic!("{reply:?}") };
        assert_eq!(rejection.kind, RejectionKind::StaleReference);
    }

    /// The first endpoint is the user's pin if `is_pinned`.
    fn node_over(
        servers: &[&LoopbackHttp],
        is_pinned: bool,
        pool_clock: Arc<dyn Clock>,
        clock: Arc<dyn Clock>,
    ) -> PooledNode {
        let endpoint = |(index, server): (usize, &&LoopbackHttp)| {
            let origin =
                if is_pinned && index == 0 { EndpointOrigin::Pinned } else { EndpointOrigin::User };
            Endpoint::parse(ChainId::Solana, Transport::HttpJsonrpc, server.url())
                .expect("an endpoint url")
                .with_origin(origin)
        };
        let endpoints = servers.iter().enumerate().map(endpoint).collect();
        let pool = http_pool_over(ChainId::Solana, Transport::HttpJsonrpc, pool_clock, endpoints);
        PooledNode::new(pool, clock)
    }

    #[tokio::test]
    async fn a_resend_goes_to_an_endpoint_that_has_not_had_the_payment() {
        for (is_pinned, asked) in [(false, [2, 1]), (true, [3, 0])] {
            let servers = [
                answering(|_, _| Ok(json!("sig"))).await,
                answering(|_, _| Ok(json!("sig"))).await,
            ];
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            let node = node_over(&servers.each_ref(), is_pinned, Arc::clone(&clock), clock);
            let call = RpcCall::new(Method::SendTransaction, &("bytes",));
            for _ in 0..3 {
                let reply = node.broadcast(&call).await.unwrap();
                assert!(matches!(reply, BroadcastReply::Accepted { .. }), "{reply:?}");
            }
            let requests = servers.map(|server| server.requests().len());
            assert_eq!(requests, asked, "pinned: {is_pinned}");
        }
    }

    #[tokio::test]
    async fn bug_each_of_two_payments_is_resent_to_the_endpoint_that_has_not_had_it() {
        let taking = || answering(|_, _| Ok(json!("sig")));
        let servers = [taking().await, taking().await];
        let node = node(&servers.each_ref().map(LoopbackHttp::url));
        for skips_preflight in [false, true, true] {
            for bytes in ["one", "two"] {
                let options = json!({ "skipPreflight": skips_preflight });
                let call = RpcCall::new(Method::SendTransaction, &(bytes, options));
                node.broadcast(&call).await.unwrap();
            }
        }
        for server in servers {
            let requests = server.requests();
            for bytes in ["one", "two"] {
                assert!(requests.iter().any(|request| request.body.contains(bytes)), "{bytes}");
            }
        }
    }

    /// The owner whose key is 32 bytes of 7.
    const SENDER: &str = "GmaDrppBC7P5ARKV8g3djiwP89vz1jLK23V2GBjuAEGB";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Reply {
        Taken,
        Refused,
        Garbled,
    }

    /// What one endpoint says about a payment.
    #[derive(Debug, Clone)]
    struct Word {
        reply: Reply,
        block_height: u64,
        status: Value,
        listed: Value,
        is_down: bool,
    }

    impl Word {
        const HEIGHT: u64 = 100_000;

        const fn new(reply: Reply) -> Self {
            Self {
                reply,
                block_height: Self::HEIGHT,
                status: Value::Null,
                listed: Value::Null,
                is_down: false,
            }
        }
    }

    async fn giving(word: &Arc<Mutex<Word>>) -> LoopbackHttp {
        let word = Arc::clone(word);
        answering(move |method, params| {
            let word = word.lock().clone();
            if word.is_down {
                return Err(-32603);
            }
            let slot = word.block_height * 10;
            if is_ahead_of(slot, params) {
                return Err(-32016);
            }
            let value = |value: Value| json!({ "context": { "slot": slot }, "value": value });
            Ok(match method {
                "getEpochInfo" => {
                    json!({ "absoluteSlot": slot, "blockHeight": word.block_height })
                }
                "getLatestBlockhash" => value(json!({
                    "blockhash": "HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA",
                    "lastValidBlockHeight": word.block_height + 150,
                })),
                "getFirstAvailableBlock" => json!(0),
                "getBalance" => value(json!(5_000_000_000_u64)),
                "getAccountInfo" if params[0] == SENDER || params[0] == PEER.to_string() => {
                    value(json!({
                        "owner": "11111111111111111111111111111111",
                        "data": ["", "base64"],
                    }))
                }
                "getAccountInfo" => value(Value::Null),
                "getMinimumBalanceForRentExemption" => json!(890_880),
                "simulateTransaction" => value(json!({ "err": null, "unitsConsumed": 450 })),
                "getSignatureStatuses" => value(json!([word.status])),
                "getSignaturesForAddress" if params[0] == SENDER && word.listed.is_array() => {
                    word.listed
                }
                "getTransaction" => json!({
                    "slot": 1,
                    "transaction": { "message": { "accountKeys": [{ "pubkey": SENDER }] } },
                    "meta": { "err": "AccountInUse", "fee": 5_000 },
                }),
                "sendTransaction" => match word.reply {
                    Reply::Taken => {
                        let wire = params[0].as_str().expect("the bytes are text");
                        let wire = BASE64.decode(wire).expect("the bytes are base64");
                        json!(bs58::encode(&wire[1..65]).into_string())
                    }
                    Reply::Refused => return Err(PREFLIGHT_FAILED),
                    Reply::Garbled => json!({}),
                },
                _ => json!([]),
            })
        })
        .await
    }

    struct Payment {
        adapter: SolanaAdapter,
        clock: Arc<FakeClock>,
        servers: Vec<LoopbackHttp>,
        words: Vec<Arc<Mutex<Word>>>,
        signature: String,
        broadcast: Result<(), ChainError>,
    }

    impl Payment {
        async fn make(replies: &[Reply], is_pinned: bool) -> Self {
            let words: Vec<Arc<Mutex<Word>>> =
                replies.iter().map(|reply| Arc::new(Mutex::new(Word::new(*reply)))).collect();
            let mut servers = Vec::new();
            for word in &words {
                servers.push(giving(word).await);
            }
            let clock = Arc::new(FakeClock::default());
            let refs: Vec<&LoopbackHttp> = servers.iter().collect();
            // A cooldown has to end by itself, since the pool waits for it.
            let pool_clock = Arc::new(SystemClock);
            let node = node_over(&refs, is_pinned, pool_clock, Arc::<FakeClock>::clone(&clock));
            let adapter = adapter_over(node, &clock, Arc::default());
            let owner = WatchedAddressBuilder::new(7, ChainId::Solana, SENDER).build();
            adapter.set_watch_set(&[owner]).await.expect("the sender is watched");
            let amount = Amount::from(1_000_000_u64);
            let request = TxRequestBuilder::new(7, &PEER.to_string(), NATIVE, amount).build();
            let unsigned = adapter.build_tx(&request).await.expect("the payment builds");
            let key = key_material(KeyKind::Ed25519Seed, 7);
            let signed = adapter.sign_tx(&unsigned, &[key]).expect("the sender signs");
            let broadcast = adapter.broadcast(&signed).await.map(drop);
            let signature = signed.txid.value().to_owned();
            Self { adapter, clock, servers, words, signature, broadcast }
        }

        fn sends_to(&self, index: usize) -> usize {
            let requests = self.servers[index].requests();
            requests.iter().filter(|request| request.body.contains("sendTransaction")).count()
        }

        fn change(&self, index: usize, change: impl FnOnce(&mut Word)) {
            change(&mut self.words[index].lock());
        }

        /// The outcomes a pass records for the payment.
        async fn outcomes(&self) -> Vec<TxOutcome> {
            let events = FakeEventSink::new();
            self.adapter.sync(Deadline::NEVER, &events).await.expect("a pass");
            events.records().iter().map(|record| record.outcome).collect()
        }
    }

    #[tokio::test]
    async fn bug_a_payment_is_refused_only_once_every_endpoint_asked_refuses_it() {
        use Reply::{Garbled, Refused, Taken};
        for (replies, is_pinned, asked) in [
            (&[Refused, Taken][..], false, &[1, 1][..]),
            (&[Refused, Refused], false, &[1, 1]),
            (&[Refused], false, &[1]),
            (&[Refused, Garbled], false, &[1, 1]),
            (&[Garbled, Refused], false, &[1, 0]),
            (&[Refused, Taken], true, &[1, 0]),
        ] {
            let payment = Payment::make(replies, is_pinned).await;
            let case = format!("{replies:?}, pinned: {is_pinned}");
            let sends: Vec<usize> = (0..replies.len()).map(|at| payment.sends_to(at)).collect();
            assert_eq!(sends, asked, "{case}");
            let is_followed = payment.adapter.in_flight() == 1;
            match payment.broadcast {
                Ok(()) => assert!(replies.contains(&Taken) && !is_pinned && is_followed, "{case}"),
                Err(ChainError::Rejected(_)) => {
                    assert!(!replies.contains(&Garbled) && !is_followed, "{case}");
                }
                Err(ChainError::Unresolved(_)) => {
                    assert!(replies.contains(&Garbled) && is_followed, "{case}");
                }
                Err(error) => panic!("{case}: {error}"),
            }
        }
    }

    #[tokio::test]
    async fn bug_a_payment_fails_only_once_a_second_endpoint_says_so() {
        let failed = json!({ "slot": 5, "err": "AccountInUse", "confirmationStatus": "finalized" });
        let landed = json!({ "slot": 5, "err": null, "confirmationStatus": "finalized" });
        for (second, expected) in
            [(failed.clone(), TxOutcome::Failed), (landed, TxOutcome::Success)]
        {
            let payment = Payment::make(&[Reply::Taken, Reply::Taken], false).await;
            let listed = json!([{ "signature": payment.signature, "slot": 5 }]);
            payment.change(0, |word| {
                word.status = failed.clone();
                word.listed = listed;
            });
            assert_eq!(payment.outcomes().await, [], "nobody else has it");
            assert_eq!(payment.adapter.in_flight(), 1);

            payment.change(1, |word| word.status = second);
            assert_eq!(payment.outcomes().await.first(), Some(&expected));
            assert_eq!(payment.adapter.in_flight(), 0);
        }

        for (replies, is_pinned) in [(&[Reply::Taken][..], false), (&[Reply::Taken; 2], true)] {
            let payment = Payment::make(replies, is_pinned).await;
            payment.change(0, |word| word.status = failed.clone());
            assert_eq!(payment.outcomes().await, [TxOutcome::Failed], "pinned: {is_pinned}");
            assert_eq!(payment.adapter.in_flight(), 0, "there is no other to ask");
        }
    }

    #[tokio::test]
    async fn bug_a_payment_expires_only_once_a_second_endpoint_is_past_its_window() {
        let payment = Payment::make(&[Reply::Taken, Reply::Taken], false).await;
        payment.change(0, |word| word.block_height = Word::HEIGHT + 151);
        assert_eq!(payment.outcomes().await, [], "the other is still inside the window");
        assert_eq!(payment.adapter.in_flight(), 1);

        payment.change(1, |word| word.block_height = Word::HEIGHT + 151);
        assert_eq!(payment.outcomes().await, [TxOutcome::Failed]);
        assert_eq!(payment.adapter.in_flight(), 0);
    }

    #[tokio::test]
    async fn bug_a_dead_payment_settles_once_no_other_endpoint_can_say_for_an_hour() {
        const NOW: u64 = Word::HEIGHT + 150 + 9_000;
        const INSIDE: u64 = Word::HEIGHT + 100;
        const FAILED: Option<TxOutcome> = Some(TxOutcome::Failed);
        const SUCCESS: Option<TxOutcome> = Some(TxOutcome::Success);
        let status = |failure: Value| json!({ "slot": 5, "err": failure, "confirmationStatus": "finalized" });
        let failed = status(json!("AccountInUse"));
        let landed = status(Value::Null);
        for (case, first, second, at_once, later) in [
            ("expired", Value::Null, None, None, FAILED),
            ("expired, it stopped", Value::Null, Some((Value::Null, INSIDE)), None, FAILED),
            ("failed", failed.clone(), None, None, FAILED),
            ("failed, it stopped", failed.clone(), Some((Value::Null, INSIDE)), None, FAILED),
            ("failed, dead to it", failed.clone(), Some((Value::Null, NOW)), FAILED, None),
            ("failed, it landed there", failed, Some((landed.clone(), NOW)), SUCCESS, None),
            ("landed", landed, None, SUCCESS, None),
        ] {
            let payment = Payment::make(&[Reply::Taken; 2], false).await;
            payment.change(0, |word| {
                word.block_height = NOW;
                word.status = first;
            });
            payment.change(1, |word| {
                word.is_down = second.is_none();
                (word.status, word.block_height) = second.unwrap_or_default();
            });
            let is_followed = |payment: &Payment| payment.adapter.in_flight() == 1;
            assert_eq!(payment.outcomes().await.first().copied(), at_once, "{case}");
            assert_eq!(is_followed(&payment), at_once.is_none(), "{case}");

            payment.change(0, |word| word.block_height = NOW + 1);
            assert_eq!(payment.outcomes().await.first().copied(), later, "{case}, a block later");
            assert!(!is_followed(&payment), "{case}, a block later");
        }
    }

    #[tokio::test]
    async fn bug_an_endpoint_that_stopped_does_not_keep_an_expired_payment_pending() {
        let payment = Payment::make(&[Reply::Taken; 2], false).await;
        payment.change(0, |word| word.block_height = Word::HEIGHT + 100);
        assert_eq!(payment.outcomes().await, [], "the first one stops inside the window");
        payment.change(1, |word| word.block_height = Word::HEIGHT + 9_000);
        payment.clock.advance(Duration::from_mins(5));
        assert_eq!(payment.outcomes().await, []);
        payment.change(1, |word| word.block_height = Word::HEIGHT + 18_000);
        payment.clock.advance(Duration::from_mins(60));
        assert_eq!(payment.outcomes().await, [TxOutcome::Failed]);
        assert_eq!(payment.adapter.in_flight(), 0);
    }

    #[tokio::test]
    async fn bug_a_payment_ends_only_once_a_second_endpoint_agrees() {
        let transaction = include_str!("../tests/fixtures/tx_native_transfer.json");
        let transaction = transaction.replace(r#""err": null"#, r#""err": "AccountInUse""#);
        let failed = || Some(json!({ "slot": 5, "confirmationStatus": "finalized", "err": "A" }));
        let unknown = || Some(Value::Null);
        // The last one, if any, answers nothing.
        for (block_height, statuses, has_ended) in [
            (331, vec![failed()], true),
            (331, vec![unknown()], true),
            (331, vec![failed(), failed()], true),
            (331, vec![unknown(), unknown()], true),
            (331, vec![failed(), None], false),
            (331, vec![unknown(), None], false),
            (9_331, vec![unknown(), None], true),
        ] {
            let mut servers = Vec::new();
            for status in statuses.clone() {
                let transaction = transaction.clone();
                let server = answering(move |method, params| {
                    let status = status.clone().ok_or(-32000)?;
                    Ok(match method {
                        "getEpochInfo" => {
                            json!({ "absoluteSlot": 1_000, "blockHeight": block_height })
                        }
                        "getFirstAvailableBlock" => json!(0),
                        "getBalance" => json!({ "value": 0 }),
                        "getSignatureStatuses" => {
                            json!({ "context": { "slot": 1_000 }, "value": [status] })
                        }
                        "getSignaturesForAddress" if params[0] == OWNER.to_string() => {
                            json!([{ "signature": "sig", "slot": 5 }])
                        }
                        "getSignaturesForAddress" => json!([]),
                        _ => serde_json::from_str(&transaction).expect("a transaction"),
                    })
                });
                servers.push(server.await);
            }
            let urls: Vec<&str> = servers.iter().map(LoopbackHttp::url).collect();
            let config = SolanaConfig::default();
            let states = States::new(Arc::new(MemoryCursorStore::new()), Vec::new());
            let signed = SignedTx {
                raw: RawTx::from_bytes(vec![1, 2, 3]),
                txid: TxId::new(ChainId::Solana, "sig"),
            };
            states.sends.adopt(vec![7], tracked("sig", 7), signed).await.unwrap();
            let owner = WatchedAddressBuilder::new(7, ChainId::Solana, &OWNER.to_string()).build();
            let inputs = PassInputs {
                client: &SolanaClient::new(Arc::new(node(&urls)), &config),
                config: &config,
                states: &states,
                tokens: &[],
                clock: &SystemClock,
            };
            let events = FakeEventSink::new();
            let watched = watched::resolve(&[owner]).unwrap();
            sync::run(&inputs, &watched, Deadline::NEVER, &events).await.unwrap();
            let has_failed =
                events.records().iter().any(|record| record.outcome == TxOutcome::Failed);
            let is_followed = !states.sends.all().is_empty();
            assert_eq!(
                (has_failed, is_followed),
                (has_ended, !has_ended),
                "{block_height}: {statuses:?}"
            );
        }
    }

    #[tokio::test]
    async fn bug_a_broadcast_is_refused_only_once_a_second_endpoint_refuses_it() {
        const TAKEN: (&str, &str) = ("200 OK", r#"{"result":"sig"}"#);
        const REFUSED: (&str, &str) = ("200 OK", r#"{"error":{"code":-32002,"message":"no"}}"#);
        const BEHIND: (&str, &str) = ("200 OK", r#"{"error":{"code":-32005,"message":"no"}}"#);
        const BUSY: (&str, &str) = ("429 Too Many Requests", "");
        for (answers, expected) in [
            (&[REFUSED, TAKEN][..], "taken"),
            (&[REFUSED], "refused"),
            (&[REFUSED, REFUSED], "refused"),
            (&[BEHIND, REFUSED], "unknown"),
            (&[REFUSED, BEHIND], "unknown"),
            (&[BEHIND, REFUSED, REFUSED], "refused"),
            (&[BEHIND], "unsent"),
            (&[BEHIND, BEHIND], "unsent"),
            (&[REFUSED, BUSY], "unknown"),
            (&[BEHIND, BUSY], "unknown"),
        ] {
            let mut servers = Vec::new();
            for &(status, body) in answers {
                let server = LoopbackHttp::start(move |_| (status, body.to_owned()));
                servers.push(server.await.expect("a loopback server"));
            }
            let urls: Vec<&str> = servers.iter().map(LoopbackHttp::url).collect();
            let call = RpcCall::new(Method::SendTransaction, &("bytes",));
            let outcome = match node(&urls).broadcast(&call).await {
                Ok(BroadcastReply::Accepted { .. }) => "taken",
                Ok(BroadcastReply::Refused(_)) => "refused",
                Err(error) if error.is_unsent() => "unsent",
                Err(_) => "unknown",
            };
            assert_eq!(outcome, expected, "{answers:?}");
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

        let missing = batch.decode_at::<u64>(9).expect_err("out of range");
        assert!(matches!(missing, NetError::Protocol { .. }), "{missing:?}");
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
        let unknown_method =
            NetError::Rpc { endpoint: endpoint(), code: -32601, message: String::new() };
        assert!(!should_retry_singly(&unknown_method), "a complaint about the call alone");
    }
}
