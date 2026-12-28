use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel};
use jelly_net::{
    BestAnswer, Endpoint, EndpointOrigin, HttpEndpoint, JsonRpcBatch, JsonRpcRequest, NetError,
    Outcome, Pool, Standing,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::{RawValue, to_raw_value};

use crate::abi::{self, IMulticall3, MULTICALL3};
use crate::error::{self, EvmError};
use crate::method::Method;
use crate::params::EvmParams;
use crate::rpc::{BlockHead, CallObject, FeeHistory, KnownTx, LogEntry, Receipt};

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Every supported network makes blocks far faster than this.
const MAX_TIP_AGE_SECS: u64 = 120;

/// How long an endpoint with an old tip is asked last before its tip is looked at again.
const OLD_TIP_WINDOW: Duration = Duration::from_mins(10);

pub(crate) fn is_old(block_secs: u64, clock: &dyn Clock) -> bool {
    let now_secs = clock.now_secs().ok().and_then(|now| u64::try_from(now).ok());
    now_secs.is_some_and(|now| block_secs.saturating_add(MAX_TIP_AGE_SECS) < now)
}

/// What an answer has to reach for the pool to stop at its endpoint. The best one that falls short
/// is used when no endpoint does better.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bar {
    None,
    Nonce(u64),
    RecentBlock,
}

#[derive(Debug)]
pub struct RpcCall {
    method: Method,
    params: Box<RawValue>,
    least_height: u64,
    can_be_unknown: bool,
    must_exist: bool,
    bar: Bar,
    but: Option<EndpointLabel>,
}

impl RpcCall {
    /// `params` is the whole positional list, usually a tuple.
    pub(crate) fn new<P: Serialize>(method: Method, params: &P) -> Self {
        let params = to_raw_value(params).expect("every parameter list this crate sends is json");
        Self {
            method,
            params,
            least_height: 0,
            can_be_unknown: false,
            must_exist: false,
            bar: Bar::None,
            but: None,
        }
    }

    pub(crate) fn contract<C: SolCall>(to: Address, call: &C, block: BlockNumberOrTag) -> Self {
        Self::new(Method::Call, &(CallObject::read(to, call.abi_encode()), block))
    }

    /// The time of the block the node is at.
    pub(crate) fn block_time() -> Self {
        let time = IMulticall3::getCurrentBlockTimestampCall {};
        let call = Self::contract(MULTICALL3, &time, BlockNumberOrTag::Latest);
        Self { bar: Bar::RecentBlock, ..call }
    }

    /// Counts the sender's executable mempool, so two sends in a row don't read the same nonce.
    pub(crate) fn next_nonce(owner: Address, least: u64) -> Self {
        let call = Self::new(Method::GetTransactionCount, &(owner, BlockNumberOrTag::Pending));
        Self { bar: Bar::Nonce(least), ..call }
    }

    /// A node short of `least` is passed over. Asked first in a batch, this bounds what the calls
    /// after it can have seen.
    pub(crate) fn height(least: u64) -> Self {
        Self { least_height: least, ..Self::new(Method::BlockNumber, &[(); 0]) }
    }

    /// For a contract call that can fail on every node. In a batch, its failure comes back as null.
    #[must_use]
    pub(crate) fn or_unknown(self) -> Self {
        Self { can_be_unknown: true, ..self }
    }

    /// For what some node must have, so one that answers null is passed over.
    #[must_use]
    pub(crate) fn that_exists(self) -> Self {
        Self { must_exist: true, ..self }
    }

    /// Asks another endpoint than this one, unless there is none or the user pinned one. A batch
    /// goes by its first call.
    #[must_use]
    pub(crate) fn but(self, endpoint: Option<&EndpointLabel>) -> Self {
        Self { but: endpoint.cloned(), ..self }
    }

    pub const fn method(&self) -> Method {
        self.method
    }

    pub fn params(&self) -> &RawValue {
        &self.params
    }

    /// Checked inside the pool, so it moves on from an endpoint whose answer nobody can use.
    fn accepts(&self, answer: &RawValue) -> bool {
        fn reads<T: DeserializeOwned>(answer: &RawValue) -> bool {
            serde_json::from_str::<T>(answer.get()).is_ok()
        }
        match self.method {
            Method::ChainId
            | Method::GetBalance
            | Method::GetTransactionCount
            | Method::EstimateGas => reads::<U256>(answer),
            Method::BlockNumber => quantity_of(answer).is_some(),
            Method::Call | Method::GetCode => reads::<Bytes>(answer),
            Method::FeeHistory => reads::<FeeHistory>(answer),
            Method::GetLogs => reads::<Vec<LogEntry>>(answer),
            Method::GetTransactionReceipt => reads::<Option<Receipt>>(answer),
            Method::GetTransactionByHash => reads::<Option<KnownTx>>(answer),
            Method::GetBlockByNumber => reads::<Option<BlockHead>>(answer),
            // The node has the bytes by now, whatever it answers.
            Method::SendRawTransaction => true,
        }
    }

    fn checked(
        &self,
        endpoint: &EndpointLabel,
        answer: Box<RawValue>,
    ) -> Result<Box<RawValue>, NetError> {
        if !self.accepts(&answer) {
            return Err(NetError::protocol(endpoint, "the answer cannot be used"));
        }
        let is_behind = self.method == Method::BlockNumber
            && quantity_of(&answer).is_some_and(|height| height < self.least_height);
        if is_behind {
            let detail = "it has not reached the block this request needs";
            return Err(NetError::passed_over(endpoint, detail));
        }
        if self.must_exist && answer.get() == RawValue::NULL.get() {
            return Err(NetError::set_aside(endpoint, "it no longer has what this request needs"));
        }
        Ok(answer)
    }
}

fn quantity_of(answer: &RawValue) -> Option<u64> {
    serde_json::from_str::<U256>(answer.get()).ok()?.try_into().ok()
}

#[derive(Debug, Clone)]
pub struct Answered {
    endpoint: EndpointLabel,
    results: Vec<Box<RawValue>>,
}

impl Answered {
    pub const fn new(endpoint: EndpointLabel, results: Vec<Box<RawValue>>) -> Self {
        Self { endpoint, results }
    }

    pub(crate) const fn endpoint(&self) -> &EndpointLabel {
        &self.endpoint
    }

    pub(crate) fn decode<T: DeserializeOwned>(&self, method: Method) -> Result<T, EvmError> {
        self.decode_at(0, method)
    }

    pub(crate) fn decode_at<T: DeserializeOwned>(
        &self,
        index: usize,
        method: Method,
    ) -> Result<T, EvmError> {
        let raw = self.results.get(index).ok_or_else(|| {
            EvmError::answer(
                &self.endpoint,
                method,
                format!("there is no answer at position {index}"),
            )
        })?;
        // Only the position, because serde's message quotes the input back.
        serde_json::from_str(raw.get()).map_err(|source| {
            EvmError::answer(
                &self.endpoint,
                method,
                format!("unreadable at line {} column {}", source.line(), source.column()),
            )
        })
    }
}

/// `call` tries endpoints until one answers. `batch` takes at least one call and keeps
/// request order. `broadcast` tries one endpoint only.
#[async_trait]
pub trait EvmNode: Send + Sync + fmt::Debug {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError>;

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError>;

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError>;
}

#[derive(Debug, Clone, Copy)]
struct OldTip {
    block_secs: u64,
    recheck_at: Deadline,
}

pub struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    clock: Arc<dyn Clock>,
    old_tips: Mutex<HashMap<EndpointLabel, OldTip>>,
}

impl fmt::Debug for PooledNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledNode")
            .field("pool", &self.pool)
            .field("old_tips", &self.old_tips.lock().len())
            .finish_non_exhaustive()
    }
}

impl PooledNode {
    pub fn new(
        params: &EvmParams,
        pool: Arc<Pool<HttpEndpoint>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, EvmError> {
        let chain = pool.chain();
        if chain != params.chain {
            return Err(EvmError::ForeignChain { chain });
        }
        Ok(Self { pool, clock, old_tips: Mutex::default() })
    }

    /// An endpoint stuck on an old block goes on answering, and keeps what is sent to it from every
    /// other node, so it is asked last. When every tip is about as old, the network stopped or this
    /// machine's clock is wrong, and the order stays as it is.
    fn standing(&self, endpoint: &EndpointLabel) -> Standing {
        let old_tips = self.old_tips.lock();
        let known = |label: &EndpointLabel| {
            old_tips.get(label).filter(|tip| !tip.recheck_at.is_expired(self.clock.as_ref()))
        };
        let Some(own) = known(endpoint) else { return Standing::Preferred };
        let newest_as_old = own.block_secs.saturating_add(MAX_TIP_AGE_SECS);
        let is_as_new_as_any = self.pool.endpoints().iter().all(|other| {
            known(other.label()).is_some_and(|other| other.block_secs <= newest_as_old)
        });
        if is_as_new_as_any { Standing::Preferred } else { Standing::Fallback }
    }

    /// How to rank the endpoints for `call`.
    fn ranking<'a>(&'a self, call: &'a RpcCall) -> impl Fn(&Endpoint) -> Standing + 'a {
        let endpoints = self.pool.endpoints();
        let is_pinned =
            endpoints.iter().any(|endpoint| endpoint.origin() == EndpointOrigin::Pinned);
        let left_out = call
            .but
            .as_ref()
            .filter(|but| !is_pinned && endpoints.iter().any(|endpoint| endpoint.label() != *but));
        move |endpoint| {
            if left_out == Some(endpoint.label()) {
                Standing::Excluded
            } else {
                self.standing(endpoint.label())
            }
        }
    }

    /// How good the answers are where another endpoint may have better ones.
    fn shortfall(&self, calls: &[RpcCall], answered: &Answered) -> Option<u64> {
        let endpoint = answered.endpoint();
        for (call, result) in calls.iter().zip(&answered.results) {
            match call.bar {
                Bar::None => {}
                Bar::Nonce(least) => {
                    if let Some(nonce) = quantity_of(result)
                        && nonce < least
                    {
                        return Some(nonce);
                    }
                }
                Bar::RecentBlock => {
                    let returned: Bytes = serde_json::from_str(result.get()).unwrap_or_default();
                    let block_secs = abi::decode_block_time(returned.as_ref());
                    if !is_old(block_secs, self.clock.as_ref()) {
                        self.old_tips.lock().remove(endpoint);
                        continue;
                    }
                    let recheck_at = self.clock.deadline_in(OLD_TIP_WINDOW);
                    let tip = OldTip { block_secs, recheck_at };
                    self.old_tips.lock().insert(endpoint.clone(), tip);
                    if self.standing(endpoint) != Standing::Preferred {
                        return Some(block_secs);
                    }
                }
            }
        }
        None
    }

    const fn classifier(method: Method) -> fn(&NetError) -> Outcome {
        match method {
            Method::GetLogs => error::classify_logs,
            Method::GetTransactionReceipt => error::classify_receipts,
            Method::GetCode => error::classify_codes,
            Method::SendRawTransaction => error::classify_broadcast,
            Method::ChainId
            | Method::BlockNumber
            | Method::GetBlockByNumber
            | Method::GetBalance
            | Method::GetTransactionCount
            | Method::Call
            | Method::EstimateGas
            | Method::FeeHistory
            | Method::GetTransactionByHash => error::classify,
        }
    }

    async fn one(&self, call: &RpcCall, attempts: Attempts) -> Result<Answered, EvmError> {
        let method = call.method();
        let request = document(1, call)?;
        let classify = Self::classifier(method);
        let standing = self.ranking(call);
        let run = move |endpoint: Arc<HttpEndpoint>| {
            let request = request.clone();
            async move {
                let answer = endpoint.rpc::<Box<RawValue>>(&request, REQUEST_TIMEOUT).await;
                let result = match attempts {
                    Attempts::UntilAnswered => answer?,
                    Attempts::Once => answer.map_err(error::unsent_when_limited)?,
                };
                let result = call.checked(endpoint.label(), result)?;
                Ok(Answered::new(endpoint.label().clone(), vec![result]))
            }
        };
        let answered = match attempts {
            Attempts::UntilAnswered => {
                self.pool.call_ranked(method.as_str(), classify, standing, run).await
            }
            Attempts::Once => {
                self.pool.broadcast_once_ranked(method.as_str(), classify, standing, run).await
            }
        };
        answered.map_err(|error| EvmError::from_net(method, error))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempts {
    UntilAnswered,
    Once,
}

#[async_trait]
impl EvmNode for PooledNode {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.one(call, Attempts::UntilAnswered).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        // `jelly_net` reorders the answers by id and checks the length.
        let mut items = Vec::with_capacity(calls.len());
        for (id, call) in (1u64..).zip(calls) {
            items.push(document(id, call)?);
        }
        let batch = JsonRpcBatch::new(&items);
        // A batch never holds a broadcast, so it fails over like an ordinary read.
        let asks_for = |method: Method| calls.iter().any(|call| call.method() == method);
        let is_log_read = asks_for(Method::GetLogs);
        let (method, classify): (Method, fn(&NetError) -> Outcome) = if is_log_read {
            (Method::GetLogs, error::classify_logs)
        } else if asks_for(Method::GetTransactionReceipt) {
            (calls[0].method(), error::classify_receipts)
        } else if asks_for(Method::GetCode) {
            (Method::GetCode, error::classify_codes)
        } else {
            (calls[0].method(), classify_batch)
        };
        let best = BestAnswer::default();
        let complained = Mutex::new(None);
        let answered = self
            .pool
            .call_ranked(
                method.as_str(),
                classify,
                self.ranking(&calls[0]),
                |endpoint: Arc<HttpEndpoint>| {
                    let (batch, best, complained) = (&batch, &best, &complained);
                    async move {
                        let answers = endpoint.rpc_batch(batch, REQUEST_TIMEOUT).await;
                        let results = answers
                            .and_then(|answers| results_of(calls, endpoint.label(), answers))
                            .inspect_err(|error| {
                                if is_log_read && error::is_window_complaint(error) {
                                    *complained.lock() = Some(endpoint.label().clone());
                                }
                            })?;
                        let answered = Answered::new(endpoint.label().clone(), results);
                        match self.shortfall(calls, &answered) {
                            Some(rank) => Err(best.set_aside(endpoint.label(), rank, answered)),
                            None => Ok(answered),
                        }
                    }
                },
            )
            .await;
        // A narrower window helps once no host served this one and at least one found it too wide.
        best.settle(answered).map_err(|error| match complained.into_inner() {
            Some(endpoint) => EvmError::LogWindowTooWide { endpoint },
            None => EvmError::from_net(method, error),
        })
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.one(call, Attempts::Once).await
    }
}

/// A node that ran one contract call can run them all, so a call that failed beside it is at fault.
fn results_of(
    calls: &[RpcCall],
    endpoint: &EndpointLabel,
    answers: Vec<Result<Box<RawValue>, NetError>>,
) -> Result<Vec<Box<RawValue>>, NetError> {
    let answers: Vec<_> = calls
        .iter()
        .zip(answers)
        .map(|(call, answer)| answer.and_then(|answer| call.checked(endpoint, answer)))
        .collect();
    let can_run_calls = calls
        .iter()
        .zip(&answers)
        .any(|(call, answer)| call.method() == Method::Call && answer.is_ok());
    calls
        .iter()
        .zip(answers)
        .map(|(call, answer)| match answer {
            Err(_) if call.can_be_unknown && can_run_calls => Ok(RawValue::NULL.to_owned()),
            answer => answer,
        })
        .collect()
}

/// Nodes cap the gas of a call differently, so an aggregate one can't finish another may. Behind a
/// gateway, a node can lack a block that the one beside it has. None of them is at fault.
fn classify_batch(error: &NetError) -> Outcome {
    if let NetError::Rpc { message, .. } = error {
        let text = message.to_ascii_lowercase();
        if text.contains("out of gas") || error::is_unknown_block(&text) {
            return Outcome::Skip;
        }
    }
    error::classify(error)
}

fn document(id: u64, call: &RpcCall) -> Result<JsonRpcRequest, EvmError> {
    JsonRpcRequest::new(id, call.method().as_str(), &call.params()).map_err(EvmError::Net)
}

#[cfg(test)]
mod tests {
    use alloy::primitives::B256;
    use jelly_core::test_util::endpoint;

    use super::*;

    #[test]
    fn a_call_serializes_its_parameter_list_once_and_keeps_its_method() {
        let call = RpcCall::new(Method::GetTransactionCount, &("0xabc", BlockNumberOrTag::Pending));
        assert_eq!(call.method(), Method::GetTransactionCount);
        assert_eq!(call.params().get(), r#"["0xabc","pending"]"#);

        let height = RpcCall::height(0);
        assert_eq!(height.params().get(), "[]");
    }

    #[test]
    fn a_node_short_of_the_height_asked_for_is_passed_over_and_not_failed() {
        let call = RpcCall::height(10);
        let read = |answer: &str| {
            let answer = RawValue::from_string(answer.to_owned()).expect("valid json");
            call.checked(&endpoint(), answer)
        };
        read(r#""0xa""#).expect("it has just reached the height");
        assert!(matches!(read(r#""0x9""#), Err(NetError::PassedOver { .. })));
        assert!(matches!(read("null"), Err(NetError::Protocol { .. })));
    }

    #[test]
    fn bug_an_unreadable_transaction_is_no_answer_so_the_next_endpoint_is_asked() {
        let call = RpcCall::new(Method::GetTransactionByHash, &(B256::ZERO,));
        let read = |answer: &str| {
            let answer = RawValue::from_string(answer.to_owned()).expect("valid json");
            call.checked(&endpoint(), answer)
        };
        for readable in ["null", r#"{"blockNumber":null,"type":"0x2"}"#] {
            read(readable).expect(readable);
        }
        for unreadable in [r#"{"hash":"0x12","blockNumber":null}"#, r#""pending""#] {
            let answer = read(unreadable);
            assert!(matches!(answer, Err(NetError::Protocol { .. })), "{unreadable}: {answer:?}");
        }
    }

    /// Geth leaves out the base fees when it has no blocks to report.
    #[test]
    fn bug_a_fee_history_without_a_base_fee_is_no_price() {
        let call = RpcCall::new(Method::FeeHistory, &[(); 0]);
        for body in [
            r#"{"oldestBlock":"0x0","gasUsedRatio":null}"#,
            r#"{"oldestBlock":"0x0","gasUsedRatio":null,"baseFeePerGas":null}"#,
            r#"{"oldestBlock":"0x0","gasUsedRatio":[],"baseFeePerGas":[]}"#,
        ] {
            let answer = RawValue::from_string(body.to_owned()).expect("valid json");
            let checked = call.checked(&endpoint(), answer);
            assert!(matches!(checked, Err(NetError::Protocol { .. })), "{body}: {checked:?}");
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

    #[test]
    fn an_answer_decodes_by_position_and_names_the_endpoint_when_it_cannot() {
        let batch = answered(&["\"0x1\"", "null", "{\"nope\":1}"]);
        assert_eq!(
            batch.decode_at::<U256>(0, Method::GetBalance).expect("a quantity"),
            U256::from(1)
        );
        assert_eq!(batch.decode_at::<Option<u64>>(1, Method::BlockNumber).expect("null"), None);

        let error = batch
            .decode_at::<U256>(2, Method::GetBalance)
            .expect_err("an object is not a quantity");
        let rendered = error.to_string();
        assert!(rendered.contains("node.invalid"), "{rendered}");
        assert!(rendered.contains("eth_getBalance"), "{rendered}");
        assert!(rendered.contains("line 1"), "{rendered}");

        let missing = batch.decode_at::<u64>(9, Method::GetBalance).expect_err("out of range");
        assert!(missing.to_string().contains("position 9"), "{missing}");
    }
}
