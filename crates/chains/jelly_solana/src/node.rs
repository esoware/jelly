use std::collections::HashMap;
use std::fmt;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel, FailureKind, RetryPolicy};
use jelly_net::{
    BestAnswer, Endpoint, EndpointOrigin, HttpEndpoint, HttpRequest, JsonRpcBatch, JsonRpcRequest,
    NetError, Pool, Standing,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::{RawValue, to_raw_value};

use crate::broadcast::BroadcastReply;
use crate::error::{
    self, ANCHOR_NOT_FOUND, INVALID_REQUEST, MIN_CONTEXT_SLOT_NOT_REACHED, NODE_UNHEALTHY,
    PARSE_ERROR, SolanaError,
};
use crate::method::Method;
use crate::pending::BLOCKHASH_BLOCKS;
use crate::rpc::{
    BlockhashInfo, Commitment, CommitmentQuery, Contextual, EpochInfo, PrioritizationFee,
    RawAccount, SignatureRow, SignatureStatus, Simulation, TransactionRow,
};

const TARGET: &str = "jelly::solana::node";

/// Agave reports its local ledger's first slot while its long-term storage fails, so an archive
/// can pass for a pruned node for a while.
const PRUNED_RECHECK: Duration = Duration::from_secs(600);

const SINGLES_RECHECK: Duration = Duration::from_secs(600);

/// The tip can move on between two reads, and two nodes behind one name don't share it.
const EXPIRY_SLACK_BLOCKS: u64 = 20;

#[derive(Debug)]
pub struct RpcCall {
    method: Method,
    params: Box<RawValue>,
    least_expiry_height: u64,
    least_slot: u64,
    had_by: Vec<EndpointLabel>,
    but: Option<EndpointLabel>,
}

impl RpcCall {
    /// `params` is the whole positional list, usually a tuple.
    pub(crate) fn new<P: Serialize>(method: Method, params: &P) -> Self {
        let params = to_raw_value(params).expect("rpc parameters are plain json values");
        Self {
            method,
            params,
            least_expiry_height: 0,
            least_slot: 0,
            had_by: Vec::new(),
            but: None,
        }
    }

    /// Asks an endpoint other than one that has given its word already, unless there is none or the
    /// user pinned one. Goes on the first call of a batch.
    #[must_use]
    pub(crate) fn but(mut self, endpoint: Option<&EndpointLabel>) -> Self {
        self.but = endpoint.cloned();
        self
    }

    /// Asks these endpoints last. The user pinned one to keep the others from learning of a payment,
    /// so a pin goes first all the same.
    #[must_use]
    pub(crate) fn had_by(mut self, endpoints: &[EndpointLabel]) -> Self {
        self.had_by = endpoints.to_vec();
        self
    }

    pub(crate) fn block_height(commitment: Commitment) -> Self {
        Self::new(Method::GetBlockHeight, &(CommitmentQuery::at(commitment),))
    }

    /// An endpoint below `least_slot` answers only when no other is past it.
    pub(crate) fn epoch_info(commitment: Commitment, least_slot: u64) -> Self {
        let query = (CommitmentQuery::at(commitment),);
        Self { least_slot, ..Self::new(Method::GetEpochInfo, &query) }
    }

    /// A node behind the network hands out a blockhash that is already dead at `block_height`.
    pub(crate) fn blockhash(commitment: Commitment, block_height: u64) -> Self {
        let query = (CommitmentQuery::at(commitment),);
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

    /// Not the same for every result after a batch fell back to single calls.
    pub(crate) fn endpoint_at(&self, index: usize) -> &EndpointLabel {
        self.results.get(index).map_or(&self.endpoint, |(endpoint, _)| endpoint)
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
/// `broadcast` stops at the first endpoint that takes the bytes or may have, so a transport failure
/// leaves the outcome unknown. One that refuses them can still keep them and land them later, so
/// they are refused only once every endpoint asked refuses them. A pin's word is enough, since it is
/// there to keep other hosts from learning of the payment.
///
/// An endpoint whose blockhash doesn't last 150 blocks from its own block height isn't believed. A
/// batch that asks for a blockhash has to ask for the block height too.
///
/// A refused `getFirstAvailableBlock` answers `null`, in a batch too. So does a signature page
/// whose `before` the endpoint's ledger doesn't hold.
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
    /// Endpoints that refused a batch and then took a call alone, and when to try a batch again.
    singles: Mutex<HashMap<EndpointLabel, Deadline>>,
    /// Covers only the endpoints asked for an archive read.
    ledgers: Mutex<HashMap<EndpointLabel, Ledger>>,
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
        }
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
        let height_request = (method == Method::GetLatestBlockhash)
            .then(|| self.document(&RpcCall::block_height(Commitment::Confirmed)))
            .transpose()?;
        let behind = BestAnswer::default();
        let set_aside = &behind;
        let left_out = self.left_out(call);
        let answered = self
            .pool
            .call_ranked(
                method.as_str(),
                error::classify,
                all_but(left_out),
                move |endpoint: Arc<HttpEndpoint>| {
                    let (request, height_request) = (request.clone(), height_request.clone());
                    async move {
                        let answer = endpoint.rpc(&request, None).await;
                        let result = usable(endpoint.label(), call, answer)?;
                        if let Some(height_request) = height_request {
                            let block_height = endpoint.rpc(&height_request, None).await?;
                            check_expiry(endpoint.label(), &result, block_height)?;
                        }
                        let slot = (method == Method::GetEpochInfo)
                            .then(|| slot_of(endpoint.label(), &result))
                            .transpose()?;
                        let answered = Answered::new(endpoint.label().clone(), vec![result]);
                        match slot.filter(|slot| *slot < call.least_slot) {
                            Some(slot) => {
                                Err(set_aside.set_aside(endpoint.label(), slot, answered))
                            }
                            None => Ok(answered),
                        }
                    }
                },
            )
            .await;
        behind.settle(answered).map_err(|error| SolanaError::from_net(method, error))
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

    /// A call's own error fails them all.
    async fn answer_on(
        &self,
        endpoint: &HttpEndpoint,
        calls: &[RpcCall],
        items: &[JsonRpcRequest],
    ) -> Result<Answered, NetError> {
        let answers = if items.len() < 2 || self.takes_no_batch(endpoint.label()) {
            answer_each(endpoint, items).await?
        } else {
            let answered = endpoint.rpc_batch(&JsonRpcBatch::new(items), None).await;
            if is_batch_refused(&answered) {
                let (first, rest) = items.split_first().expect("a batch carries at least one call");
                let mut answers = answer_each(endpoint, from_ref(first)).await?;
                if !answers[0].as_ref().is_err_and(is_document_error) {
                    let recheck_at = self.clock.deadline_in(SINGLES_RECHECK);
                    self.singles.lock().insert(endpoint.label().clone(), recheck_at);
                }
                answers.extend(answer_each(endpoint, rest).await?);
                answers
            } else {
                answered?
            }
        };
        let results = calls
            .iter()
            .zip(answers)
            .map(|(call, answer)| usable(endpoint.label(), call, answer))
            .collect::<Result<Vec<_>, _>>()?;
        let answer_to = |method| {
            let index = calls.iter().position(|call| call.method() == method)?;
            Some(&results[index])
        };
        if let Some(blockhash) = answer_to(Method::GetLatestBlockhash) {
            let height = answer_to(Method::GetBlockHeight)
                .expect("a batch asks for a blockhash and the block height together");
            let block_height = serde_json::from_str(height.get()).map_err(|source| {
                SolanaError::unreadable(endpoint.label(), Method::GetBlockHeight, &source)
            })?;
            check_expiry(endpoint.label(), blockhash, block_height)?;
        }
        Ok(Answered::new(endpoint.label().clone(), results))
    }

    /// The endpoint that `call` has to leave out.
    fn left_out<'a>(&self, call: &'a RpcCall) -> Option<&'a EndpointLabel> {
        let but = call.but.as_ref()?;
        let mut endpoints = self.pool.endpoints().iter();
        let has_another = endpoints.any(|endpoint| endpoint.label() != but);
        (has_another && !self.is_pinned()).then_some(but)
    }

    fn is_pinned(&self) -> bool {
        let mut endpoints = self.pool.endpoints().iter();
        endpoints.any(|endpoint| endpoint.origin() == EndpointOrigin::Pinned)
    }

    fn takes_no_batch(&self, endpoint: &EndpointLabel) -> bool {
        let recheck_at = self.singles.lock().get(endpoint).copied();
        recheck_at.is_some_and(|recheck_at| !recheck_at.is_expired(self.clock.as_ref()))
    }
}

#[async_trait]
impl SolanaNode for PooledNode {
    async fn call(&self, call: &RpcCall) -> Result<Answered, SolanaError> {
        self.one(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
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

    async fn batch_from_one(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        let first = calls.first().expect("a batch carries at least one call");
        let (method, left_out) = (first.method(), self.left_out(first));
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        self.pool
            .call_ranked(
                method.as_str(),
                error::classify,
                all_but(left_out),
                move |endpoint: Arc<HttpEndpoint>| {
                    let items = items.clone();
                    async move { self.answer_on(&endpoint, calls, &items).await }
                },
            )
            .await
            .map_err(|error| SolanaError::from_net(method, error))
    }

    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        let first = calls.first().expect("an archive read carries at least one call");
        let (method, left_out) = (first.method(), self.left_out(first));
        let first_block = self.document(&RpcCall::new(Method::GetFirstAvailableBlock, &[(); 0]))?;
        let items = calls.iter().map(|call| self.document(call)).collect::<Result<Vec<_>, _>>()?;
        let clock = self.clock.as_ref();
        let ledgers = &self.ledgers;
        let standing = |endpoint: &Endpoint| match ledgers.lock().get(endpoint.label()) {
            _ if left_out == Some(endpoint.label()) => Standing::Excluded,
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
                    self.answer_on(&endpoint, calls, &items).await
                }
            })
            .await
            .map_err(|error| SolanaError::from_net(method, error))
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, SolanaError> {
        let request = self.document(call)?;
        let is_pinned = self.is_pinned();
        let standing = |endpoint: &Endpoint| {
            if !is_pinned && call.had_by.contains(endpoint.label()) {
                Standing::Fallback
            } else {
                Standing::Preferred
            }
        };
        let refusals = BestAnswer::default();
        let refused = &refusals;
        let sent = self
            .pool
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
                        match BroadcastReply::read(label, &body) {
                            // Agave checks its health before it forwards anything.
                            Err(SolanaError::Rpc { code: NODE_UNHEALTHY, .. }) => {
                                Err(NetError::passed_over(label, "it is behind the network"))
                            }
                            Ok(BroadcastReply::Refused(rejection))
                                if !is_pinned && rejection.retry != RetryPolicy::AlreadyLanded =>
                            {
                                let reply = BroadcastReply::Refused(rejection);
                                Err(refused.set_aside(label, 0, reply))
                            }
                            reply => Ok(reply?),
                        }
                    }
                },
            )
            .await;
        let reply = match sent {
            Err(error) if error.is_unsent() => refusals.settle(Err(error)),
            sent => sent,
        };
        reply.map_err(|error| SolanaError::from_net(Method::SendTransaction, error))
    }
}

fn all_but(left_out: Option<&EndpointLabel>) -> impl Fn(&Endpoint) -> Standing {
    move |endpoint| {
        if left_out == Some(endpoint.label()) { Standing::Excluded } else { Standing::Preferred }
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
        (_, Err(NetError::Rpc { code: MIN_CONTEXT_SLOT_NOT_REACHED, .. })) => {
            return Err(NetError::passed_over(endpoint, "it is behind the slot the read is for"));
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

fn slot_of(endpoint: &EndpointLabel, result: &RawValue) -> Result<u64, SolanaError> {
    let info: EpochInfo = serde_json::from_str(result.get())
        .map_err(|source| SolanaError::unreadable(endpoint, Method::GetEpochInfo, &source))?;
    Ok(info.absolute_slot)
}

/// One set too high keeps a dead send's coins aside for good, and one too low calls a send dead that
/// can still land.
fn check_expiry(
    endpoint: &EndpointLabel,
    blockhash: &RawValue,
    block_height: u64,
) -> Result<(), NetError> {
    let read: Contextual<BlockhashInfo> = serde_json::from_str(blockhash.get())
        .map_err(|source| SolanaError::unreadable(endpoint, Method::GetLatestBlockhash, &source))?;
    let expiry_height = block_height.saturating_add(BLOCKHASH_BLOCKS);
    if read.value.last_valid_block_height.abs_diff(expiry_height) > EXPIRY_SLACK_BLOCKS {
        return Err(NetError::passed_over(
            endpoint,
            "its newest blockhash does not last 150 blocks from its block height",
        ));
    }
    Ok(())
}

fn check_shape(method: Method, result: &RawValue) -> serde_json::Result<()> {
    fn reads<T: DeserializeOwned>(result: &RawValue) -> serde_json::Result<()> {
        serde_json::from_str::<T>(result.get()).map(drop)
    }
    match method {
        Method::GetGenesisHash | Method::SendTransaction => reads::<String>(result),
        Method::GetFirstAvailableBlock => reads::<Option<u64>>(result),
        Method::GetEpochInfo => reads::<EpochInfo>(result),
        Method::GetBlockHeight | Method::GetMinimumBalanceForRentExemption => reads::<u64>(result),
        Method::GetAccountInfo => reads::<Contextual<Option<RawAccount>>>(result),
        Method::GetLatestBlockhash => reads::<Contextual<BlockhashInfo>>(result),
        Method::GetRecentPrioritizationFees => reads::<Vec<PrioritizationFee>>(result),
        Method::GetSignaturesForAddress => reads::<Vec<SignatureRow>>(result),
        Method::GetSignatureStatuses => reads::<Contextual<Vec<Option<SignatureStatus>>>>(result),
        Method::GetTransaction => reads::<Option<TransactionRow>>(result),
        Method::SimulateTransaction => reads::<Contextual<Simulation>>(result),
    }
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

/// The official endpoint has answered any batch of two or more as rate limited, however idle the
/// caller was, and taken the same calls one at a time. A real limit refuses the single call too.
fn is_batch_refused(answered: &Result<Vec<Result<Box<RawValue>, NetError>>, NetError>) -> bool {
    match answered {
        Ok(answers) => answers.iter().all(|answer| answer.as_ref().is_err_and(is_document_error)),
        Err(error) => {
            is_document_error(error)
                || matches!(
                    *error,
                    NetError::RateLimited { .. }
                        | NetError::Status { status: 413, .. }
                        | NetError::Protocol { .. }
                        | NetError::TooLarge { .. }
                )
        }
    }
}

/// Not a call's own error such as `-32601`, which it would hit alone too.
const fn is_document_error(error: &NetError) -> bool {
    matches!(*error, NetError::Rpc { code: PARSE_ERROR | INVALID_REQUEST, .. })
}

/// Some gateways ignore batches but answer single calls, which looks like a timeout. So does a
/// network that came back, so it isn't remembered.
fn should_retry_singly(error: &SolanaError) -> bool {
    matches!(
        *error,
        SolanaError::Net(NetError::AllFailed { ref attempts, .. })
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
        AddressControl, Amount, ChainAdapter as _, ChainError, ChainId, CursorBytes, CursorScope,
        CursorStore as _, EndpointAttempt, KeyKind, RejectionKind, ScanStream, SystemClock,
        Transport, TxOutcome,
        test_util::{
            FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
            balances, controls, endpoint, key_material,
        },
    };
    use jelly_net::test_util::{LoopbackHttp, http_pool, http_pool_over};
    use serde_json::{Value, json};

    use super::*;
    use crate::adapter::SolanaAdapter;
    use crate::broadcast::Attempt;
    use crate::client::{SolanaClient, Source, Tip};
    use crate::config::{NATIVE, SolanaConfig};
    use crate::cursor::{SignatureCursor, Walk};
    use crate::error::PREFLIGHT_FAILED;
    use crate::fixtures::{OWNER, PEER, tracked};
    use crate::route::Route;

    /// Building a pool opens no socket, so nothing is identified.
    fn pool(urls: &[&str]) -> Arc<Pool<HttpEndpoint>> {
        http_pool(ChainId::Solana, Transport::HttpJsonrpc, Arc::new(SystemClock), urls)
    }

    fn node(urls: &[&str]) -> PooledNode {
        PooledNode::new(pool(urls), Arc::new(SystemClock))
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
        let official =
            serving(&[(Method::GetBlockHeight, "0"), (Method::GetFirstAvailableBlock, "0")]).await;
        let node = node(&[official.url()]);
        let calls = [height_call(), height_call(), height_call()];

        assert_eq!(node.batch(&calls).await.unwrap().results.len(), 3);
        assert_eq!(official.requests().len(), 4, "the batch, then each call");
        assert_eq!(node.batch(&calls).await.unwrap().results.len(), 3);
        assert_eq!(node.archive(&calls).await.unwrap().results.len(), 3);
        assert_eq!(official.requests().len(), 11, "no second batch, and one first block");
    }

    #[tokio::test]
    async fn an_endpoint_over_its_limit_is_not_taken_for_one_that_refuses_batches() {
        let busy = serving(&[]).await;
        let node = node(&[busy.url()]);
        node.batch(&[height_call(), height_call()]).await.unwrap_err();
        assert!(node.singles.lock().is_empty());
    }

    impl PooledNode {
        fn take_no_batches(&self) {
            let labels = self.pool.endpoints().iter().map(|endpoint| endpoint.label().clone());
            self.singles.lock().extend(labels.map(|label| (label, Deadline::NEVER)));
        }
    }

    #[tokio::test]
    async fn an_endpoint_that_refuses_batches_is_offered_one_again_later() {
        for status in ["429 Too Many Requests", "413 Payload Too Large"] {
            let server = refusing_batches(status, &[(Method::GetBlockHeight, "7")]).await;
            let clock = Arc::new(FakeClock::default());
            let node = PooledNode::new(pool(&[server.url()]), Arc::<FakeClock>::clone(&clock));
            let calls = [height_call(), height_call()];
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
                node.batch(&[height_call(), height_call()]).await.unwrap();
                assert_eq!(server.requests().len(), asked, "{code}, each: {is_for_each_call}");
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
                let working = serving(&[(Method::GetBlockHeight, "7")]).await;
                let node = node(&[refusing.url(), working.url()]);
                node.take_no_batches();
                node.call(&height_call()).await.expect("the second endpoint answers");
                assert_eq!(refusing.requests().len(), 1, "{status}, {code}");
                node.call(&height_call()).await.expect("the second endpoint answers");
                assert_eq!(refusing.requests().len(), 1, "{status}, {code}: it lost its place");
                node.singles.lock().clear();
                node.batch(&[height_call(), height_call()]).await.expect("one at a time");
            }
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
        assert_eq!(archive.requests().len(), 3, "the second call failed over");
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
        let past_the_database = json!({ "absoluteSlot": 1_u64 << 63, "blockHeight": 6 });
        for unusable in [Value::Null, past_the_database] {
            let answer = unusable.clone();
            let broken = answering(move |_, _| Ok(answer.clone())).await;
            let working =
                answering(|_, _| Ok(json!({ "absoluteSlot": 7, "blockHeight": 6 }))).await;
            let node = node(&[broken.url(), working.url()]);
            let tip = SolanaClient::new(Arc::new(node), &SolanaConfig::default()).tip(0).await;
            assert!(
                tip.as_ref().is_ok_and(|tip| tip.slot == 7),
                "{unusable} is no answer, and the next endpoint has one: {tip:?}"
            );
        }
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
                    "getBlockHeight" => json!(expiry_height - 150),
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
    async fn bug_a_blockhash_that_does_not_last_150_blocks_is_asked_of_the_next_endpoint() {
        const BLOCK_HEIGHT: u64 = 1_000;
        let handing_out = |expiry_height: u64| {
            answering(move |method, _| {
                Ok(match method {
                    "getLatestBlockhash" => json!({ "context": { "slot": 1 }, "value": {
                        "blockhash": "HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA",
                        "lastValidBlockHeight": expiry_height,
                    } }),
                    "getBlockHeight" => json!(BLOCK_HEIGHT),
                    "getBalance" => json!({ "context": { "slot": 1 }, "value": 0 }),
                    _ => json!({ "context": { "slot": 1 }, "value": null }),
                })
            })
        };
        let route = Route::native(OWNER, OWNER);
        for (given, used) in [
            (1_150, 1_150),
            (1_151, 1_151),
            (1_149, 1_149),
            (1_001, 1_150),
            (1_100, 1_150),
            (1_200, 1_150),
            (4_000_000_000, 1_150),
        ] {
            for is_batching in [true, false] {
                let first = handing_out(given).await;
                let second = handing_out(BLOCK_HEIGHT + 150).await;
                let node = node(&[first.url(), second.url()]);
                if !is_batching {
                    node.take_no_batches();
                }
                let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
                let reads = client.build_reads(&route, 0, &[]).await.expect("one is right");
                assert_eq!(
                    reads.blockhash.last_valid_block_height, used,
                    "{given}, batching: {is_batching}"
                );
            }
            let first = handing_out(given).await;
            let second = handing_out(BLOCK_HEIGHT + 150).await;
            let call = RpcCall::blockhash(Commitment::Confirmed, 0);
            let answered = node(&[first.url(), second.url()]).call(&call).await.unwrap();
            let read: Contextual<BlockhashInfo> =
                answered.decode(Method::GetLatestBlockhash).unwrap();
            assert_eq!(read.value.last_valid_block_height, used, "{given}, alone");
        }
    }

    #[tokio::test]
    async fn bug_a_batch_refused_with_http_413_is_sent_one_call_at_a_time() {
        let server =
            refusing_batches("413 Payload Too Large", &[(Method::GetBlockHeight, "7")]).await;
        let node = node(&[server.url()]);
        let answered = node.batch(&[height_call(), height_call()]).await;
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
    async fn a_missing_status_comes_with_the_slot_it_was_missing_at() {
        const NO_STATUS: &str = r#"{"context":{"slot":7},"value":[null]}"#;
        let ahead = serving(&[]).await;
        let behind = serving(&[(Method::GetSignatureStatuses, NO_STATUS)]).await;
        let node = node(&[ahead.url(), behind.url()]);
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let readings = client.statuses(&["signature"], 0).await.unwrap();
        assert_eq!((readings.len(), readings[0].slot), (1, 7));
    }

    /// Two nodes behind one name, and only the first keeps the whole ledger.
    #[tokio::test]
    async fn bug_a_first_slot_from_another_node_does_not_vouch_for_a_listing() {
        let first_slot = AtomicU64::new(0);
        let server = answering(move |method, _| match method {
            "getFirstAvailableBlock" => Ok(json!(first_slot.fetch_add(500, Ordering::SeqCst))),
            _ => Ok(json!([])),
        })
        .await;
        let node = node(&[server.url()]);
        node.take_no_batches();
        let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
        let tip = Tip { slot: 1_000, block_height: 1_000 };
        let listing = client
            .listing(&tracked("sig", 7), tip, 900, Source::Any, Some(&endpoint()))
            .await
            .unwrap();
        assert_eq!(listing.first_slot, Some(500));
    }

    /// What one node knows, shared with the test that moves it on.
    const SYSTEM: &str = "11111111111111111111111111111111";
    const ASSIGNED: (&str, &str) = ("Stake11111111111111111111111111111111111111", "");

    #[derive(Debug)]
    struct View {
        slot: AtomicU64,
        lamports: AtomicU64,
        /// Its program and the first byte of its data.
        wallet: Mutex<(&'static str, &'static str)>,
    }

    impl View {
        const fn new(slot: u64, lamports: u64) -> Self {
            Self {
                slot: AtomicU64::new(slot),
                lamports: AtomicU64::new(lamports),
                wallet: Mutex::new((SYSTEM, "")),
            }
        }

        /// Serves a wallet without history, and refuses a read for a slot past its own.
        async fn serve(self: &Arc<Self>) -> LoopbackHttp {
            let view = Arc::clone(self);
            answering(move |method, params| {
                let slot = view.slot.load(Ordering::SeqCst);
                let query = params.as_array().and_then(|params| params.last());
                let wanted = query.and_then(|query| query["minContextSlot"].as_u64());
                if wanted.is_some_and(|wanted| wanted > slot) {
                    return Err(-32016);
                }
                let value = |value: Value| json!({ "context": { "slot": slot }, "value": value });
                Ok(match method {
                    "getEpochInfo" => json!({ "absoluteSlot": slot, "blockHeight": slot / 2 }),
                    "getFirstAvailableBlock" => json!(0),
                    "getAccountInfo" if params[0] == OWNER.to_string() => value(json!({
                        "lamports": view.lamports.load(Ordering::SeqCst),
                        "owner": view.wallet.lock().0,
                        "data": [view.wallet.lock().1, "base64"],
                    })),
                    "getAccountInfo" => value(Value::Null),
                    "getSignatureStatuses" => value(json!([null])),
                    "getTransaction" => Value::Null,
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
    async fn a_transaction_no_node_has_rooted_yet_reads_like_one_it_has_not_got() {
        let view = Arc::new(View::new(900, 0));
        let server = view.serve().await;
        let asking =
            |url: &str| SolanaClient::new(Arc::new(node(&[url])), &SolanaConfig::default());
        let client = asking(server.url());
        for slot in [900, 901] {
            let row = SignatureRow { signature: String::from("sig"), slot };
            assert!(client.transaction(&row, Source::Any).await.unwrap().is_none(), "{slot}");
        }
        let row = SignatureRow { signature: String::from("sig"), slot: 1 };
        let busy = serving(&[]).await;
        asking(busy.url()).transaction(&row, Source::Any).await.expect_err("nobody answered");
    }

    /// Runs a pass and gives the balance it reported.
    async fn balance_of_a_pass(adapter: &SolanaAdapter) -> Amount {
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.expect("a pass");
        let balances = balances(&events.drain());
        balances.iter().find(|(_, asset, _)| *asset == NATIVE).expect("a SOL balance").2
    }

    async fn adapter_over(servers: &[&LoopbackHttp], clock: &Arc<FakeClock>) -> SolanaAdapter {
        let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
        let clock: Arc<dyn Clock> = Arc::<FakeClock>::clone(clock);
        let pool = http_pool(ChainId::Solana, Transport::HttpJsonrpc, Arc::clone(&clock), &urls);
        let node = PooledNode::new(pool, Arc::clone(&clock));
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = SolanaAdapter::builder(Arc::new(node), cursors, clock).build();
        let owner = WatchedAddressBuilder::new(7, ChainId::Solana, &OWNER.to_string()).build();
        adapter.set_watch_set(&[owner]).await.expect("the owner is watched");
        adapter
    }

    /// One of the two nodes can lie.
    #[tokio::test]
    async fn an_account_a_program_took_over_is_told_once_two_nodes_say_so_and_so_is_its_end() {
        use AddressControl::{Lost, Sole};
        const OWN: (&str, &str) = (SYSTEM, "");
        /// A nonce account, whose coins its authority moves.
        const TAKEN: (&str, &str) = (SYSTEM, "AQ==");
        let views = [Arc::new(View::new(10_000, 1)), Arc::new(View::new(10_000, 1))];
        let servers = [views[0].serve().await, views[1].serve().await];
        let clock = Arc::new(FakeClock::default());
        let adapter = adapter_over(&[&servers[0], &servers[1]], &clock).await;
        for (wallets, expected) in [
            ([OWN, OWN], &[(7, Sole)][..]),
            ([TAKEN, OWN], &[]),
            ([OWN, TAKEN], &[]),
            ([TAKEN, TAKEN], &[(7, Lost)]),
            ([OWN, TAKEN], &[]),
            ([TAKEN, OWN], &[]),
            ([OWN, OWN], &[(7, Sole)]),
            ([ASSIGNED, TAKEN], &[(7, Lost)]),
        ] {
            for (view, wallet) in views.iter().zip(wallets) {
                *view.wallet.lock() = wallet;
                view.slot.fetch_add(1_500, Ordering::SeqCst);
            }
            clock.advance(Duration::from_mins(10));
            let events = FakeEventSink::new();
            adapter.sync(Deadline::NEVER, &events).await.unwrap();
            assert_eq!(controls(&events.drain()), expected, "{wallets:?}");
        }
    }

    #[tokio::test]
    async fn an_account_that_one_node_alone_calls_taken_over_raises_nothing() {
        let view = Arc::new(View::new(10_000, 1));
        *view.wallet.lock() = ASSIGNED;
        let server = view.serve().await;
        let clock = Arc::new(FakeClock::default());
        let adapter = adapter_over(&[&server], &clock).await;
        for _ in 0..3u8 {
            let events = FakeEventSink::new();
            adapter.sync(Deadline::NEVER, &events).await.unwrap();
            assert_eq!(controls(&events.drain()), []);
            view.slot.fetch_add(1_500, Ordering::SeqCst);
            clock.advance(Duration::from_mins(10));
        }
    }

    #[tokio::test]
    async fn bug_a_node_that_stopped_is_passed_over_for_one_that_goes_on() {
        let (stopped, current) = (Arc::new(View::new(10_000, 1)), Arc::new(View::new(10_000, 1)));
        let clock = Arc::new(FakeClock::default());
        let (first, second) = (stopped.serve().await, current.serve().await);
        let adapter = adapter_over(&[&first, &second], &clock).await;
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
    async fn bug_a_node_behind_the_last_tip_answers_only_when_no_other_does() {
        let (ahead, behind) = (Arc::new(View::new(10_300, 2)), Arc::new(View::new(10_000, 1)));
        let clock = Arc::new(FakeClock::default());
        let (first, second) = (ahead.serve().await, behind.serve().await);
        let adapter = adapter_over(&[&first, &second], &clock).await;
        assert_eq!(balance_of_a_pass(&adapter).await, Amount::from(2_u64));

        ahead.slot.store(9_000, Ordering::SeqCst);
        ahead.lamports.store(0, Ordering::SeqCst);
        for _ in 0..2 {
            assert_eq!(
                balance_of_a_pass(&adapter).await,
                Amount::from(1_u64),
                "the furthest of those behind, whether or not the last tip was right"
            );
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
        assert!(matches!(error, SolanaError::Net(NetError::AllFailed { .. })), "{error:?}");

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
            if params[1]["minContextSlot"].as_u64().is_some_and(|wanted| wanted > slot) {
                return Err(MIN_CONTEXT_SLOT_NOT_REACHED);
            }
            let value = |value: Value| json!({ "context": { "slot": slot }, "value": value });
            Ok(match method {
                "getEpochInfo" => {
                    json!({ "absoluteSlot": slot, "blockHeight": word.block_height })
                }
                "getBlockHeight" => json!(word.block_height),
                "getLatestBlockhash" => value(json!({
                    "blockhash": "HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA",
                    "lastValidBlockHeight": word.block_height + 150,
                })),
                "getFirstAvailableBlock" => json!(0),
                "getBalance" => value(json!(5_000_000_000_u64)),
                "getAccountInfo" if params[0] == SENDER || params[0] == PEER.to_string() => {
                    value(json!({
                        "lamports": 5_000_000_000_u64,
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
        cursors: Arc<MemoryCursorStore>,
        is_pinned: bool,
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
            let (clock, cursors) = <(Arc<FakeClock>, Arc<MemoryCursorStore>)>::default();
            let adapter = Self::open(&servers, is_pinned, &clock, &cursors).await;
            let amount = Amount::from(1_000_000_u64);
            let request = TxRequestBuilder::new(7, &PEER.to_string(), NATIVE, amount).build();
            let unsigned = adapter.build_tx(&request).await.expect("the payment builds");
            let key = key_material(KeyKind::Ed25519Seed, 7);
            let signed = adapter.sign_tx(&unsigned, &[key]).expect("the sender signs");
            let broadcast = adapter.broadcast(&signed).await;
            let signature = signed.txid.value().to_owned();
            Self { adapter, clock, cursors, is_pinned, servers, words, signature, broadcast }
        }

        async fn open(
            servers: &[LoopbackHttp],
            is_pinned: bool,
            clock: &Arc<FakeClock>,
            cursors: &Arc<MemoryCursorStore>,
        ) -> SolanaAdapter {
            let servers: Vec<&LoopbackHttp> = servers.iter().collect();
            // A cooldown has to end by itself, since the pool waits for it.
            let pool_clock = Arc::new(SystemClock);
            let clock = Arc::<FakeClock>::clone(clock);
            let node = node_over(&servers, is_pinned, pool_clock, Arc::<FakeClock>::clone(&clock));
            let cursors = Arc::<MemoryCursorStore>::clone(cursors);
            let adapter = SolanaAdapter::builder(Arc::new(node), cursors, clock).build();
            let owner = WatchedAddressBuilder::new(7, ChainId::Solana, SENDER).build();
            adapter.set_watch_set(&[owner]).await.expect("the sender is watched");
            adapter
        }

        async fn restart(&mut self) {
            self.adapter =
                Self::open(&self.servers, self.is_pinned, &self.clock, &self.cursors).await;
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

    /// The good endpoint fails one pass, and the other one stopped blocks ago.
    #[tokio::test]
    async fn bug_one_stale_tip_does_not_shorten_the_window_of_a_live_payment() {
        /// How far a wrong local clock is set forward after the payment.
        const CORRECTION_MILLIS: u64 = 7_200_000;
        let check = async |behind: u64, is_pinned: bool, is_restarted: bool, is_corrected: bool| {
            let case = format!("{behind}, {is_pinned}, {is_restarted}, {is_corrected}");
            let mut payment = Payment::make(&[Reply::Taken, Reply::Taken], is_pinned).await;
            payment.broadcast.as_ref().expect("the first endpoint takes it");
            payment.change(1, |word| word.block_height = Word::HEIGHT - behind);
            assert_eq!(payment.outcomes().await, [], "{case}: a healthy pass");

            if is_restarted {
                payment.restart().await;
            }
            if is_corrected {
                let now_millis = payment.clock.now_millis().unwrap();
                payment.clock.set_unix_millis(now_millis + CORRECTION_MILLIS);
            }
            payment.change(0, |word| word.is_down = true);
            assert_eq!(payment.outcomes().await, [], "{case}: a pass on the stale tip");

            // Past the first endpoint's cooldown.
            tokio::time::sleep(Duration::from_secs(3)).await;
            for index in 0..2 {
                payment.change(index, |word| {
                    word.is_down = false;
                    word.block_height = Word::HEIGHT + 10;
                });
            }
            assert_eq!(payment.outcomes().await, [], "{case}: 140 blocks are left");
            assert_eq!(payment.adapter.in_flight(), 1, "{case}");
        };
        tokio::join!(
            check(1_400, false, false, false),
            check(9_000, false, false, false),
            check(9_000, true, false, false),
            check(9_000, false, true, false),
            check(9_000, false, false, true),
        );
    }

    #[tokio::test]
    async fn bug_a_dead_payment_settles_once_no_other_endpoint_can_say_for_an_hour() {
        const NOW: u64 = Word::HEIGHT + 9_000;
        const INSIDE: u64 = Word::HEIGHT + 100;
        const FAILED: Option<TxOutcome> = Some(TxOutcome::Failed);
        const SUCCESS: Option<TxOutcome> = Some(TxOutcome::Success);
        let status = |failure: Value, commitment: &str| json!({ "slot": 5, "err": failure, "confirmationStatus": commitment });
        let failed = status(json!("AccountInUse"), "finalized");
        let unfinished = status(json!("AccountInUse"), "confirmed");
        let landed = status(Value::Null, "finalized");
        for (case, first, second, at_once, later) in [
            ("expired", Value::Null, None, None, FAILED),
            ("expired, it stopped", Value::Null, Some((Value::Null, INSIDE)), None, FAILED),
            ("failed", failed.clone(), None, None, FAILED),
            ("failed, unknown to it", failed.clone(), Some((Value::Null, NOW)), None, FAILED),
            ("failed, it landed there", failed, Some((landed.clone(), NOW)), SUCCESS, None),
            ("not final", unfinished, None, None, None),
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
            payment.clock.advance(Duration::from_secs(300));
            let is_followed = |payment: &Payment| payment.adapter.in_flight() == 1;
            assert_eq!(payment.outcomes().await.first().copied(), at_once, "{case}");
            assert_eq!(is_followed(&payment), at_once.is_none(), "{case}");

            payment.clock.advance(Duration::from_secs(3_600));
            assert_eq!(payment.outcomes().await.first().copied(), later, "{case}, an hour later");
            let is_over = at_once.or(later).is_some();
            assert_eq!(is_followed(&payment), !is_over, "{case}, an hour later");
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
        payment.clock.advance(Duration::from_mins(60));
        assert_eq!(payment.outcomes().await, [TxOutcome::Failed]);
        assert_eq!(payment.adapter.in_flight(), 0);
    }

    async fn taking_everything() -> LoopbackHttp {
        answering(|_, _| Ok(json!("sig"))).await
    }

    #[tokio::test]
    async fn a_resend_goes_to_an_endpoint_that_has_not_had_the_payment() {
        for (is_pinned, asked) in [(false, [2, 1]), (true, [3, 0])] {
            let servers = [taking_everything().await, taking_everything().await];
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            let node = node_over(&servers.each_ref(), is_pinned, Arc::clone(&clock), clock);
            let client = SolanaClient::new(Arc::new(node), &SolanaConfig::default());
            let mut had_by = Vec::new();
            for index in 0..3 {
                let attempt = if index == 0 {
                    Attempt::First
                } else {
                    Attempt::Rebroadcast { had_by: &had_by }
                };
                let reply = client.send_transaction(b"bytes", attempt).await.unwrap();
                let BroadcastReply::Accepted { endpoint, .. } = reply else { panic!("{reply:?}") };
                had_by.push(endpoint);
            }
            let requests = servers.map(|server| server.requests().len());
            assert_eq!(requests, asked, "pinned: {is_pinned}");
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

    fn height_call() -> RpcCall {
        RpcCall::block_height(Commitment::Confirmed)
    }

    #[test]
    fn a_call_serializes_its_parameter_list_and_keeps_its_method() {
        let call = RpcCall::new(
            Method::GetTransaction,
            &(
                "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
                CommitmentQuery::at(Commitment::Confirmed),
            ),
        );
        assert_eq!(call.method(), Method::GetTransaction);
        assert_eq!(
            call.params().get(),
            r#"["9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",{"commitment":"confirmed"}]"#
        );
        assert_eq!(height_call().params().get(), r#"[{"commitment":"confirmed"}]"#);
    }

    #[test]
    fn an_answer_decodes_by_position_and_names_the_endpoint_when_it_cannot() {
        let batch = answered(&["7", "null", "{\"nope\":1}"]);
        assert_eq!(batch.decode_at::<u64>(0, Method::GetBlockHeight).expect("a slot"), 7);
        assert_eq!(batch.decode_at::<Option<u64>>(1, Method::GetBlockHeight).expect("null"), None);

        let error = batch
            .decode_at::<u64>(2, Method::GetBlockHeight)
            .expect_err("an object is not a slot number");
        let rendered = error.to_string();
        assert!(rendered.contains("node.invalid"), "{rendered}");
        assert!(rendered.contains("getBlockHeight"), "{rendered}");
        assert!(rendered.contains("line 1"), "{rendered}");
        assert!(!rendered.contains("nope"), "{rendered}");

        let missing = batch.decode_at::<u64>(9, Method::GetBlockHeight).expect_err("out of range");
        assert!(matches!(missing, SolanaError::BatchLength { .. }), "{missing:?}");
    }

    fn rpc(code: i64) -> SolanaError {
        SolanaError::Rpc {
            endpoint: endpoint(),
            method: Method::GetBlockHeight,
            code,
            message: String::new(),
        }
    }

    #[test]
    fn a_rate_limit_does_not_retry_the_batch_as_single_calls() {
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
