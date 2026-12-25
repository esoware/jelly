use std::collections::{HashMap, HashSet};
use std::fmt;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel, FailureKind};
use jelly_net::{
    Endpoint, HttpEndpoint, HttpRequest, JsonRpcBatch, JsonRpcRequest, NetError, Pool, Standing,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::{RawValue, to_raw_value};

use crate::broadcast::BroadcastReply;
use crate::config::CHAIN;
use crate::error::{self, ANCHOR_NOT_FOUND, INVALID_REQUEST, PARSE_ERROR, SolanaError};
use crate::method::Method;
use crate::rpc::{
    BlockhashInfo, Commitment, CommitmentQuery, Contextual, PrioritizationFee, RawAccount,
    SignatureRow, SignatureStatus, Simulation, TransactionRow,
};

const TARGET: &str = "jelly::solana::node";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Agave reports its local ledger's first slot while its long-term storage fails, so an archive
/// can pass for a pruned node for a while.
const PRUNED_RECHECK: Duration = Duration::from_secs(600);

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
        let query = (CommitmentQuery { commitment },);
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

    pub(crate) fn decode<T: DeserializeOwned>(&self, method: Method) -> Result<T, SolanaError> {
        self.decode_at(0, method)
    }

    pub(crate) fn decode_at<T: DeserializeOwned>(
        &self,
        index: usize,
        method: Method,
    ) -> Result<T, SolanaError> {
        let (endpoint, raw) = self.results.get(index).ok_or(SolanaError::BatchLength {
            endpoint: self.endpoint.clone(),
            method,
            asked: index + 1,
            answered: self.results.len(),
        })?;
        serde_json::from_str(raw.get())
            .map_err(|source| SolanaError::unreadable(endpoint, method, &source))
    }

    /// False only after a batch fell back to single calls, since each fails over on its own.
    pub(crate) fn is_same_endpoint(&self, first: usize, second: usize) -> bool {
        self.results
            .get(first)
            .zip(self.results.get(second))
            .is_some_and(|((first, _), (second, _))| first == second)
    }

    pub(crate) fn check_count(&self, method: Method, asked: usize) -> Result<(), SolanaError> {
        if self.results.len() == asked {
            return Ok(());
        }
        Err(SolanaError::BatchLength {
            endpoint: self.endpoint.clone(),
            method,
            asked,
            answered: self.results.len(),
        })
    }
}

/// `call` tries endpoints until one answers, `batch` keeps call order, and `broadcast` tries
/// one endpoint only, so a transport failure leaves the outcome unknown.
///
/// An endpoint that refuses `getFirstAvailableBlock` answers it `null`, in a batch too. So does one
/// asked for the signatures before one its ledger doesn't hold.
#[async_trait]
pub trait SolanaNode: Send + Sync + fmt::Debug {
    async fn call(&self, call: &RpcCall) -> Result<Answered, SolanaError>;

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError>;

    /// Like `batch`, but one endpoint answers every call, and the calls fail over together.
    async fn batch_from_one(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        self.batch(calls).await
    }

    /// Keeps call order, and only a node that reports a ledger back to slot zero just before the
    /// read answers. Any other node reads an old transaction as one that doesn't exist.
    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError>;

    async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, SolanaError>;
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
    is_batching: AtomicBool,
    /// Endpoints that take single calls but no batch.
    singles: Mutex<HashSet<EndpointLabel>>,
    /// Covers only the endpoints asked for an archive read.
    ledgers: Mutex<HashMap<EndpointLabel, Ledger>>,
}

impl fmt::Debug for PooledNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledNode")
            .field("chain", &self.pool.chain())
            .field("endpoints", &self.pool.endpoints().len())
            .field("is_batching", &self.is_batching.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl PooledNode {
    pub(crate) fn new(
        pool: Arc<Pool<HttpEndpoint>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, SolanaError> {
        let chain = pool.chain();
        if chain != CHAIN {
            return Err(SolanaError::ForeignChain { chain });
        }
        if pool.endpoints().is_empty() {
            return Err(SolanaError::Net(NetError::NoEndpoints { chain }));
        }
        Ok(Self {
            pool,
            clock,
            next_id: AtomicU64::new(1),
            is_batching: AtomicBool::new(true),
            singles: Mutex::default(),
            ledgers: Mutex::default(),
        })
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn document(&self, call: &RpcCall) -> Result<JsonRpcRequest, SolanaError> {
        JsonRpcRequest::new(self.next_id(), call.method().as_str(), &call.params())
            .map_err(SolanaError::Net)
    }

    async fn one(&self, call: &RpcCall) -> Result<Answered, SolanaError> {
        let method = call.method();
        let request = self.document(call)?;
        self.pool
            .call(method.as_str(), error::classify, move |endpoint: Arc<HttpEndpoint>| {
                let request = request.clone();
                async move {
                    let answer = endpoint.rpc(&request, REQUEST_TIMEOUT).await;
                    let result = usable(endpoint.label(), call, answer)?;
                    Ok(Answered::new(endpoint.label().clone(), vec![result]))
                }
            })
            .await
            .map_err(|error| SolanaError::from_net(method, error))
    }

    async fn sequentially(
        &self,
        first: &RpcCall,
        rest: &[RpcCall],
    ) -> Result<Answered, SolanaError> {
        let mut answered = self.one(first).await?;
        for call in rest {
            answered.results.extend(self.one(call).await?.results);
        }
        Ok(answered)
    }
}

#[async_trait]
impl SolanaNode for PooledNode {
    async fn call(&self, call: &RpcCall) -> Result<Answered, SolanaError> {
        self.one(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        let (first, rest) = calls.split_first().expect("a batch carries at least one call");
        if rest.is_empty() || !self.is_batching.load(Ordering::SeqCst) {
            return self.sequentially(first, rest).await;
        }

        // `jelly_net` matches answers to ids, reorders them, and checks the count.
        match self.batch_from_one(calls).await {
            Ok(answered) => Ok(answered),
            Err(error) if should_retry_singly(&error) => {
                if is_document_refusal(&error) {
                    tracing::info!(
                        target: TARGET,
                        %error,
                        "an endpoint refused a batch document; this session sends one call at a time"
                    );
                    self.is_batching.store(false, Ordering::SeqCst);
                }
                let singly = self.sequentially(first, rest).await;
                // A host that hangs on batch documents shows only as single calls answering where
                // the document didn't.
                if singly.is_ok() && self.is_batching.load(Ordering::SeqCst) {
                    tracing::info!(
                        target: TARGET,
                        %error,
                        "batch documents fail here but single calls answer; \
                         this session sends one call at a time"
                    );
                    self.is_batching.store(false, Ordering::SeqCst);
                }
                singly
            }
            Err(error) => Err(error),
        }
    }

    async fn batch_from_one(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        let method = calls.first().expect("a batch carries at least one call").method();
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let is_batching = self.is_batching.load(Ordering::SeqCst);
        let singles = &self.singles;
        self.pool
            .call(method.as_str(), error::classify, move |endpoint: Arc<HttpEndpoint>| {
                let items = items.clone();
                async move { answer_on(&endpoint, calls, &items, singles, is_batching).await }
            })
            .await
            .map_err(|error| SolanaError::from_net(method, error))
    }

    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        let method = calls.first().expect("an archive read carries at least one call").method();
        let first_block = self.document(&RpcCall::new(Method::GetFirstAvailableBlock, &[(); 0]))?;
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let is_batching = self.is_batching.load(Ordering::SeqCst);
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
                    let first_slot: u64 = endpoint.rpc(&first_block, REQUEST_TIMEOUT).await?;
                    if first_slot > 0 {
                        let recheck_at = clock.deadline_in(PRUNED_RECHECK);
                        ledgers.lock().insert(label.clone(), Ledger::Pruned { recheck_at });
                        return Err(NetError::passed_over(
                            &label,
                            "it does not keep the whole ledger",
                        ));
                    }
                    ledgers.lock().insert(label, Ledger::Whole);
                    answer_on(&endpoint, calls, &items, singles, is_batching).await
                }
            })
            .await
            .map_err(|error| SolanaError::from_net(method, error))
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, SolanaError> {
        let request = self.document(call)?;
        self.pool
            .broadcast_once(
                Method::SendTransaction.as_str(),
                error::classify,
                move |endpoint: Arc<HttpEndpoint>| {
                    let request = request.clone();
                    async move {
                        let label = endpoint.label();
                        let body = endpoint
                            .send("", HttpRequest::post_json(request.as_str(), REQUEST_TIMEOUT))
                            .await?
                            .into_body()?;
                        Ok(BroadcastReply::read(label, &body)?)
                    }
                },
            )
            .await
            .map_err(|error| SolanaError::from_net(Method::SendTransaction, error))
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
    check_shape(method, &result)
        .map_err(|source| SolanaError::unreadable(endpoint, method, &source))?;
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
        Method::GetSlot | Method::GetBlockHeight | Method::GetMinimumBalanceForRentExemption => {
            reads::<u64>(result)
        }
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
    singles: &Mutex<HashSet<EndpointLabel>>,
    is_batching: bool,
) -> Result<Answered, NetError> {
    let is_one_at_a_time =
        !is_batching || items.len() < 2 || singles.lock().contains(endpoint.label());
    let answers = if is_one_at_a_time {
        answer_each(endpoint, items).await?
    } else {
        match endpoint.rpc_batch(&JsonRpcBatch::new(items), REQUEST_TIMEOUT).await {
            // The official endpoint answers any batch of two or more as rate limited, however
            // idle the caller was, and takes the same calls one at a time. A real limit refuses
            // the single call too. A 413 refuses the document for its size.
            Err(NetError::RateLimited { .. } | NetError::Status { status: 413, .. }) => {
                let (first, rest) = items.split_first().expect("a batch carries at least one call");
                let mut answers = answer_each(endpoint, from_ref(first)).await?;
                singles.lock().insert(endpoint.label().clone());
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
        answers.push(match endpoint.rpc::<Box<RawValue>>(item, REQUEST_TIMEOUT).await {
            Err(error @ NetError::Rpc { .. }) => Err(error),
            answer => Ok(answer?),
        });
    }
    Ok(answers)
}

/// Not a per-call error such as `-32601`, which the call alone would hit too.
const fn is_document_refusal(error: &SolanaError) -> bool {
    matches!(
        *error,
        SolanaError::BatchLength { .. }
            | SolanaError::Rpc { code: PARSE_ERROR | INVALID_REQUEST, .. }
            | SolanaError::Net(NetError::Protocol { .. } | NetError::Status { status: 413, .. })
    )
}

/// Some gateways ignore batches but answer single calls, which looks like a timeout.
fn should_retry_singly(error: &SolanaError) -> bool {
    if is_document_refusal(error) {
        return true;
    }
    let SolanaError::Net(ref net) = *error else {
        return false;
    };
    match *net {
        NetError::Timeout { .. } => true,
        NetError::Endpoint { kind, .. } => kind == FailureKind::Timeout,
        NetError::AllFailed { ref attempts, .. } => attempts
            .iter()
            .any(|attempt| matches!(attempt.kind, FailureKind::Timeout | FailureKind::Protocol)),
        NetError::Protocol { .. }
        | NetError::TooLarge { .. }
        | NetError::Status { .. }
        | NetError::RateLimited { .. }
        | NetError::Rpc { .. }
        | NetError::PassedOver { .. }
        | NetError::WrongNetwork { .. }
        | NetError::NoEndpoints { .. }
        | NetError::NoneReady { .. }
        | NetError::InvalidUrl { .. }
        | NetError::Defaults { .. }
        | NetError::Config { .. } => false,
    }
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
    fn pool(chain: ChainId, urls: &[&str]) -> Arc<Pool<HttpEndpoint>> {
        http_pool(chain, Transport::HttpJsonrpc, Arc::new(SystemClock), urls)
    }

    fn node(chain: ChainId, urls: &[&str]) -> Result<PooledNode, SolanaError> {
        PooledNode::new(pool(chain, urls), Arc::new(SystemClock))
    }

    #[test]
    fn a_pool_on_another_chain_is_refused_at_construction() {
        let error = node(ChainId::Ethereum, &["https://node.invalid"]).expect_err("another chain");
        assert!(
            matches!(error, SolanaError::ForeignChain { chain: ChainId::Ethereum }),
            "{error:?}"
        );
    }

    #[test]
    fn a_pool_with_no_endpoints_is_refused_at_construction() {
        let error = node(ChainId::Solana, &[]).expect_err("no endpoints");
        assert!(
            matches!(error, SolanaError::Net(NetError::NoEndpoints { chain: ChainId::Solana })),
            "{error:?}"
        );
    }

    #[test]
    fn a_pool_on_solana_builds_a_node_that_starts_out_batching() {
        let node = node(ChainId::Solana, &["https://node.invalid"]).unwrap();
        assert!(node.is_batching.load(Ordering::SeqCst));
        assert!(format!("{node:?}").contains("Solana"), "{node:?}");
    }

    async fn archive_read(node: &PooledNode) -> SolanaError {
        let read = RpcCall::new(Method::GetTransaction, &("sig",));
        node.archive(&[read]).await.expect_err("no endpoint serves the read")
    }

    fn attempted(error: &SolanaError) -> Vec<String> {
        let SolanaError::Net(NetError::AllFailed { attempts, .. }) = error else {
            panic!("an exhausted walk reports its attempts: {error:?}");
        };
        attempts.iter().map(|attempt| attempt.endpoint.to_string()).collect()
    }

    #[tokio::test]
    async fn an_archive_read_passes_over_an_endpoint_known_to_be_pruned() {
        let pruned = serving(&[(Method::GetFirstAvailableBlock, "1000")]).await;
        let archive = serving(&[(Method::GetFirstAvailableBlock, "0")]).await;
        let node = node(ChainId::Solana, &[pruned.url(), archive.url()]).unwrap();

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
        let pool = pool(ChainId::Solana, &[pruned.url()]);
        let node = PooledNode::new(pool, Arc::<FakeClock>::clone(&clock)).unwrap();

        assert_eq!(attempted(&archive_read(&node).await), [pruned.url()]);
        let error = archive_read(&node).await;
        assert!(matches!(error, SolanaError::Net(NetError::NoEndpoints { .. })), "{error:?}");
        assert_eq!(pruned.requests().len(), 1, "only the first read asked it");

        clock.advance(PRUNED_RECHECK);
        assert_eq!(attempted(&archive_read(&node).await), [pruned.url()]);
        assert_eq!(pruned.requests().len(), 2, "it may have been an archive all along");
    }

    /// Answers one call at a time, and refuses any method not in `results`.
    async fn serving(results: &'static [(Method, &'static str)]) -> LoopbackHttp {
        refusing_batches("429 Too Many Requests", results).await
    }

    /// Like `serving`, but refuses a batch with `status`.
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

    /// Answers each call, alone or in a batch, with a result or an error code.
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
        let official =
            serving(&[(Method::GetSlot, "0"), (Method::GetFirstAvailableBlock, "0")]).await;
        let node = node(ChainId::Solana, &[official.url()]).unwrap();
        let calls = [slot_call(), slot_call(), slot_call()];

        assert_eq!(node.batch(&calls).await.unwrap().results.len(), 3);
        assert_eq!(official.requests().len(), 4, "the batch, then each call");
        assert_eq!(node.batch(&calls).await.unwrap().results.len(), 3);
        assert_eq!(node.archive(&calls).await.unwrap().results.len(), 3);
        assert_eq!(official.requests().len(), 11, "no second batch, and one first block");
    }

    #[tokio::test]
    async fn an_endpoint_over_its_limit_is_not_taken_for_one_that_refuses_batches() {
        let busy = serving(&[]).await;
        let node = node(ChainId::Solana, &[busy.url()]).unwrap();
        node.batch(&[slot_call(), slot_call()]).await.unwrap_err();
        assert!(node.singles.lock().is_empty());
    }

    fn client_without_batching(servers: [&LoopbackHttp; 2]) -> SolanaClient {
        let node = node(ChainId::Solana, &servers.map(LoopbackHttp::url)).unwrap();
        node.is_batching.store(false, Ordering::SeqCst);
        SolanaClient::new(Arc::new(node), &SolanaConfig::default())
    }

    #[tokio::test]
    async fn a_first_block_from_another_node_does_not_end_a_history() {
        let pruned = serving(&[(Method::GetSignaturesForAddress, "[]")]).await;
        let archive = serving(&[(Method::GetFirstAvailableBlock, "0")]).await;
        let client = client_without_batching([&pruned, &archive]);

        let config = SolanaConfig::default();
        let mut walk = Walk::new(SignatureCursor::default(), &config, 10_000_000);
        let request = walk.next_page().expect("a first page");
        let pages = client.signature_pages(&[("address", request)], Source::Any).await.unwrap();
        assert_eq!(archive.requests().len(), 1, "the second call failed over");
        for page in pages {
            walk.accept(page);
        }
        assert!(!walk.finish(0, false).is_complete());
    }

    #[tokio::test]
    async fn an_endpoint_that_refuses_the_first_block_still_serves_its_signature_pages() {
        let cases = [(true, false, 1), (true, true, 2), (false, false, 2)];
        for (code, (is_batching, is_single, asked)) in [-32601, -32600, -32602, -32005]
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
            let node = node(ChainId::Solana, &[server.url()]).unwrap();
            node.is_batching.store(is_batching, Ordering::SeqCst);
            if is_single {
                node.singles.lock().insert(node.pool.endpoints()[0].label().clone());
            }
            let config = SolanaConfig::default();
            let client = SolanaClient::new(Arc::new(node), &config);

            let mut walk = Walk::new(SignatureCursor::default(), &config, 10_000_000);
            let request = walk.next_page().expect("a first page");
            let pages = client.signature_pages(&[("address", request)], Source::Any).await.unwrap();
            let requests = server.requests().len();
            let case = format!("code {code}, batching: {is_batching}, single: {is_single}");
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
            "getSlot" => Ok(json!(10_000_000)),
            "getBlockHeight" => Ok(json!(9_000_000)),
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
        let node = node(ChainId::Solana, &[server.url()]).unwrap();
        let adapter =
            SolanaAdapter::builder(Arc::new(node), cursors, Arc::new(SystemClock)).build();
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
        let working = answering(|_, _| Ok(json!(7))).await;
        let node = node(ChainId::Solana, &[broken.url(), working.url()]).unwrap();
        let tip = SolanaClient::new(Arc::new(node), &SolanaConfig::default()).tip().await;
        assert!(
            tip.as_ref().is_ok_and(|tip| tip.slot == 7),
            "a slot of null is no answer, and the next endpoint has one: {tip:?}"
        );
    }

    /// A blockhash is good for 150 blocks, and a node further behind still hands out its own.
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
                let node = node(ChainId::Solana, urls).unwrap();
                node.is_batching.store(is_batching, Ordering::SeqCst);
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
        let server = refusing_batches("413 Payload Too Large", &[(Method::GetSlot, "7")]).await;
        let node = node(ChainId::Solana, &[server.url()]).unwrap();
        let answered = node.batch(&[slot_call(), slot_call()]).await;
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
        let node = node(ChainId::Solana, &[server.url()]).unwrap();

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
    async fn a_missing_status_is_judged_by_the_block_height_of_the_endpoint_that_reported_it() {
        const NO_STATUS: &str = r#"{"context":{"slot":1},"value":[null]}"#;
        for is_batching in [true, false] {
            let ahead = serving(&[(Method::GetBlockHeight, "900")]).await;
            let behind = serving(&[
                (Method::GetBlockHeight, "300"),
                (Method::GetSignatureStatuses, NO_STATUS),
            ])
            .await;
            let node = node(ChainId::Solana, &[ahead.url(), behind.url()]).unwrap();
            node.is_batching.store(is_batching, Ordering::SeqCst);
            let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
            let readings = client.statuses(&["signature"]).await.unwrap();
            assert_eq!(readings[0].block_height, 300, "batching: {is_batching}");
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

    fn slot_call() -> RpcCall {
        RpcCall::new(Method::GetSlot, &(CommitmentQuery { commitment: Commitment::Confirmed },))
    }

    #[test]
    fn a_call_serializes_its_parameter_list_and_keeps_its_method() {
        let call = RpcCall::new(
            Method::GetBalance,
            &(
                "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
                CommitmentQuery { commitment: Commitment::Confirmed },
            ),
        );
        assert_eq!(call.method(), Method::GetBalance);
        assert_eq!(
            call.params().get(),
            r#"["9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",{"commitment":"confirmed"}]"#
        );
        assert_eq!(slot_call().params().get(), r#"[{"commitment":"confirmed"}]"#);
    }

    #[test]
    fn an_answer_decodes_by_position_and_names_the_endpoint_when_it_cannot() {
        let batch = answered(&["7", "null", "{\"nope\":1}"]);
        assert_eq!(batch.decode_at::<u64>(0, Method::GetSlot).expect("a slot"), 7);
        assert_eq!(batch.decode_at::<Option<u64>>(1, Method::GetSlot).expect("null"), None);

        let error =
            batch.decode_at::<u64>(2, Method::GetSlot).expect_err("an object is not a slot number");
        let rendered = error.to_string();
        assert!(rendered.contains("node.invalid"), "{rendered}");
        assert!(rendered.contains("getSlot"), "{rendered}");
        assert!(rendered.contains("line 1"), "{rendered}");
        assert!(!rendered.contains("nope"), "{rendered}");

        let missing = batch.decode_at::<u64>(9, Method::GetSlot).expect_err("out of range");
        assert!(matches!(missing, SolanaError::BatchLength { .. }), "{missing:?}");
        batch.check_count(Method::GetSlot, 3).expect("three calls, three answers");
        assert!(matches!(
            batch.check_count(Method::GetSlot, 4),
            Err(SolanaError::BatchLength { asked: 4, answered: 3, .. })
        ));
    }

    fn rpc(code: i64) -> SolanaError {
        SolanaError::Rpc {
            endpoint: endpoint(),
            method: Method::GetSlot,
            code,
            message: String::new(),
        }
    }

    #[test]
    fn only_a_failure_of_the_document_itself_counts_as_a_document_refusal() {
        for code in [-32700, -32600] {
            assert!(is_document_refusal(&rpc(code)), "{code}");
        }
        assert!(is_document_refusal(&SolanaError::Net(NetError::protocol(
            &endpoint(),
            "invalid type: map, expected a sequence"
        ))));
        assert!(is_document_refusal(&SolanaError::Net(NetError::Status {
            endpoint: endpoint(),
            status: 413
        })));
        assert!(is_document_refusal(&SolanaError::BatchLength {
            endpoint: endpoint(),
            method: Method::GetSlot,
            asked: 3,
            answered: 2,
        }));

        for code in [-32601, -32602, -32005] {
            assert!(!is_document_refusal(&rpc(code)), "{code}");
        }
        assert!(!is_document_refusal(&SolanaError::Net(NetError::Status {
            endpoint: endpoint(),
            status: 429
        })));
        assert!(!is_document_refusal(&SolanaError::AmountZero));
    }

    #[test]
    fn a_rate_limit_does_not_retry_the_batch_as_single_calls() {
        assert!(!should_retry_singly(&SolanaError::Net(NetError::RateLimited {
            endpoint: endpoint(),
            retry_after: None,
        })));
        assert!(!should_retry_singly(&SolanaError::Net(NetError::AllFailed {
            chain: ChainId::Solana,
            operation: "getSignaturesForAddress",
            attempts: vec![EndpointAttempt::new(
                endpoint(),
                FailureKind::RateLimited,
                String::from("rate limited"),
            )],
            has_sent: true,
        })));
    }

    #[test]
    fn a_timeout_shaped_failure_earns_a_single_call_retry() {
        assert!(should_retry_singly(&SolanaError::Net(NetError::Timeout {
            endpoint: endpoint(),
            elapsed_millis: 15_000,
        })));
        assert!(should_retry_singly(&SolanaError::Net(NetError::AllFailed {
            chain: ChainId::Solana,
            operation: "getBalance",
            attempts: vec![EndpointAttempt::new(
                endpoint(),
                FailureKind::Timeout,
                String::from("timed out"),
            )],
            has_sent: true,
        })));
        assert!(should_retry_singly(&rpc(-32600)), "a stated refusal is retried too");

        assert!(!should_retry_singly(&SolanaError::Net(NetError::AllFailed {
            chain: ChainId::Solana,
            operation: "getBalance",
            attempts: vec![EndpointAttempt::new(
                endpoint(),
                FailureKind::Connect,
                String::from("connection refused"),
            )],
            has_sent: true,
        })));
        assert!(!should_retry_singly(&rpc(-32601)), "a per-call complaint is not about documents");
    }
}
