use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Bytes, U256};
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

use crate::abi::{self, MULTICALL3};
use crate::broadcast::BroadcastRefusal;
use crate::error::{self, EvmError};
use crate::method::Method;
use crate::params::EvmParams;
use crate::rpc::{BlockHead, CallObject, FeeHistory, KnownTx, LogEntry, Receipt};

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Every supported network makes blocks far faster than this.
const MAX_TIP_AGE_SECS: u64 = 120;

const ASKED_LAST_FOR: Duration = Duration::from_mins(10);

#[derive(Debug)]
pub struct RpcCall {
    method: Method,
    params: Box<RawValue>,
    least_height: u64,
    can_be_unknown: bool,
    should_exist: bool,
}

impl RpcCall {
    /// `params` is the whole positional list, usually a tuple.
    pub(crate) fn new<P: Serialize>(method: Method, params: &P) -> Self {
        let params = to_raw_value(params).expect("every parameter list this crate sends is json");
        Self { method, params, least_height: 0, can_be_unknown: false, should_exist: false }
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
        Self { should_exist: true, ..self }
    }

    pub const fn method(&self) -> Method {
        self.method
    }

    pub fn params(&self) -> &RawValue {
        &self.params
    }

    /// Checked inside the pool, so it moves on from an endpoint whose answer nobody can use.
    fn checked(
        &self,
        endpoint: &EndpointLabel,
        answer: Box<RawValue>,
    ) -> Result<Box<RawValue>, NetError> {
        fn reads<T: DeserializeOwned>(answer: &RawValue) -> bool {
            serde_json::from_str::<T>(answer.get()).is_ok()
        }
        let is_usable = match self.method {
            Method::ChainId
            | Method::GetBalance
            | Method::GetTransactionCount
            | Method::EstimateGas => reads::<U256>(&answer),
            Method::BlockNumber => {
                let height = serde_json::from_str::<U256>(answer.get()).ok();
                let height = height.and_then(|height| u64::try_from(height).ok());
                if height.is_some_and(|height| height < self.least_height) {
                    let detail = "it has not reached the block this request needs";
                    return Err(NetError::passed_over(endpoint, detail));
                }
                height.is_some()
            }
            Method::Call => reads::<Bytes>(&answer),
            // Geth leaves out the base fees when it has no blocks to report.
            Method::FeeHistory => serde_json::from_str::<FeeHistory>(answer.get())
                .is_ok_and(|history| !history.base_fee_per_gas.is_empty()),
            Method::GetLogs => reads::<Vec<LogEntry>>(&answer),
            Method::GetTransactionReceipt => reads::<Option<Receipt>>(&answer),
            Method::GetTransactionByHash => reads::<Option<KnownTx>>(&answer),
            Method::GetBlockByNumber => reads::<Option<BlockHead>>(&answer),
            // The node has the bytes by now, whatever it answers.
            Method::SendRawTransaction => true,
        };
        if !is_usable {
            return Err(NetError::protocol(endpoint, "the answer cannot be used"));
        }
        if self.should_exist && answer.get() == RawValue::NULL.get() {
            return Err(NetError::set_aside(endpoint, "it no longer has what this request needs"));
        }
        Ok(answer)
    }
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

#[derive(Debug)]
pub struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    clock: Arc<dyn Clock>,
    /// Endpoints whose newest block was old, and when to stop asking them last.
    stuck_until: Mutex<HashMap<EndpointLabel, Deadline>>,
    /// The same for shipped endpoints that refused a method outright.
    refusing_until: Mutex<HashMap<Method, HashMap<EndpointLabel, Deadline>>>,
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
        Ok(Self { pool, clock, stuck_until: Mutex::default(), refusing_until: Mutex::default() })
    }

    /// An endpoint stuck on an old block goes on answering, and keeps what is sent to it from every
    /// other node, so it is asked last.
    fn standing(&self, endpoint: &Endpoint, method: Method) -> Standing {
        let label = endpoint.label();
        let is_running = |until: &Deadline| !until.is_expired(self.clock.as_ref());
        let is_stuck = self.stuck_until.lock().get(label).is_some_and(is_running);
        let is_refusing = || {
            let refusing_until = self.refusing_until.lock();
            // A label has no path, so a URL of the user's own can share it.
            endpoint.origin() == EndpointOrigin::Default
                && refusing_until
                    .get(&method)
                    .and_then(|until| until.get(label))
                    .is_some_and(is_running)
        };
        if is_stuck || is_refusing() { Standing::Fallback } else { Standing::Preferred }
    }

    /// `PublicNode` takes three seconds to refuse a log filter that names more than ten contracts.
    /// An endpoint the user chose keeps its place, because the next one would see their addresses.
    fn note_refusal(&self, endpoint: &Endpoint, method: Method, error: &NetError) {
        if matches!(method, Method::GetLogs | Method::GetTransactionReceipt)
            && endpoint.origin() == EndpointOrigin::Default
            && error::is_outright_refusal(error)
        {
            let until = self.clock.deadline_in(ASKED_LAST_FOR);
            let mut refusing_until = self.refusing_until.lock();
            refusing_until.entry(method).or_default().insert(endpoint.label().clone(), until);
        }
    }

    /// The height of the first endpoint with a recent block, or the newest of the old ones.
    async fn tip(&self, height: &RpcCall) -> Result<Answered, EvmError> {
        let block_time = RpcCall::new(
            Method::Call,
            &(CallObject::read(MULTICALL3, abi::block_time_calldata()), BlockNumberOrTag::Latest),
        );
        let batch = JsonRpcBatch::new(&[document(1, height)?, document(2, &block_time)?]);
        let now_secs = u64::try_from(self.clock.now_secs().unwrap_or(0)).unwrap_or(0);
        let best = BestAnswer::default();
        let run = async |endpoint: Arc<HttpEndpoint>| {
            let answers = endpoint.rpc_batch(&batch, REQUEST_TIMEOUT).await?;
            let [answer, time] = answers.try_into().expect("`jelly_net` checks the length");
            let answer = height.checked(endpoint.label(), answer?)?;
            let answered = Answered::new(endpoint.label().clone(), vec![answer]);
            let time = time.ok().and_then(|time| {
                let returned: Bytes = serde_json::from_str(time.get()).ok()?;
                abi::decode_block_time(&returned)
            });
            let is_old = |time: &u64| now_secs.saturating_sub(*time) > MAX_TIP_AGE_SECS;
            let Some(time) = time.filter(is_old) else { return Ok(answered) };
            let until = self.clock.deadline_in(ASKED_LAST_FOR);
            self.stuck_until.lock().insert(endpoint.label().clone(), until);
            Err(best.set_aside(endpoint.label(), time, answered))
        };
        let method = height.method();
        let standing = |endpoint: &Endpoint| self.standing(endpoint, method);
        let answered = self.pool.call_ranked(method.as_str(), classify_batch, standing, run).await;
        let answered = best.settle(answered).map_err(|error| EvmError::from_net(method, error))?;
        // With every block old, the other reads go to the endpoint with the newest one too.
        self.stuck_until.lock().remove(answered.endpoint());
        Ok(answered)
    }

    const fn classifier(method: Method) -> fn(&NetError) -> Outcome {
        match method {
            Method::GetLogs | Method::GetTransactionReceipt => error::classify_logs,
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
        let run = async |endpoint: Arc<HttpEndpoint>| {
            let answer = endpoint.rpc_raw(&request, REQUEST_TIMEOUT).await;
            // A host over its limit never passed the bytes on, so another may take them.
            // Solana's nodes answer the same code when behind, so `jelly_net` leaves it.
            if let Err(NetError::Rpc { endpoint, code: -32_005 | -32_097, message }) = &answer
                && method == Method::SendRawTransaction
                && BroadcastRefusal::classify(message) == BroadcastRefusal::Unclassified
            {
                return Err(NetError::rate_limited(endpoint));
            }
            let result = call.checked(endpoint.label(), answer?)?;
            Ok(Answered::new(endpoint.label().clone(), vec![result]))
        };
        let standing = |endpoint: &Endpoint| self.standing(endpoint, method);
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
        if call.method() == Method::BlockNumber {
            return self.tip(call).await;
        }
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
        let is_log_read = calls.iter().any(|call| call.method() == Method::GetLogs);
        let (method, classify): (Method, fn(&NetError) -> Outcome) = if is_log_read {
            (Method::GetLogs, error::classify_logs)
        } else if calls.iter().any(|call| call.method() == Method::GetTransactionReceipt) {
            (Method::GetTransactionReceipt, error::classify_logs)
        } else {
            (calls[0].method(), classify_batch)
        };
        // Geth runs the log queries of a batch one after another, so only the pool limits them.
        let timeout = (!is_log_read).then_some(REQUEST_TIMEOUT);
        let run = async |endpoint: Arc<HttpEndpoint>| {
            let answers = endpoint
                .rpc_batch(&batch, timeout)
                .await
                .and_then(|answers| results_of(calls, endpoint.label(), answers));
            let results = answers
                .inspect_err(|error| self.note_refusal(endpoint.endpoint(), method, error))?;
            Ok(Answered::new(endpoint.label().clone(), results))
        };
        let standing = |endpoint: &Endpoint| self.standing(endpoint, method);
        self.pool
            .call_ranked(method.as_str(), classify, standing, run)
            .await
            .map_err(|error| EvmError::from_net(method, error))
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
        if ["out of gas", "header not found", "block not found", "unsupported block number"]
            .iter()
            .any(|needle| text.contains(needle))
        {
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
    use jelly_core::{SystemClock, Transport, test_util::endpoint};
    use jelly_net::test_util::{LoopbackHttp, http_pool, http_pool_over};

    use super::*;
    use crate::fixtures::ETHEREUM;

    #[tokio::test]
    async fn bug_a_broadcast_one_host_limits_goes_to_the_next() {
        for code in [-32_005, -32_097] {
            let limited = LoopbackHttp::json_rpc(move |_, _| Err((code, "limit exceeded")));
            let taking = LoopbackHttp::json_rpc(|_, _| Ok(B256::ZERO.to_string().into()));
            let (limited, taking) = (limited.await.unwrap(), taking.await.unwrap());
            let urls = [limited.url(), taking.url()];
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            let pool = http_pool(ETHEREUM.chain, Transport::HttpJsonrpc, Arc::clone(&clock), &urls);
            let node = PooledNode::new(&ETHEREUM, pool, clock).unwrap();
            let send = RpcCall::new(Method::SendRawTransaction, &("0x02",));
            let sent = node.broadcast(&send).await;
            assert!(sent.is_ok(), "{code}: the second host takes it: {sent:?}");
        }
    }

    #[tokio::test]
    async fn a_shipped_host_that_refuses_logs_is_asked_for_them_last_and_for_the_rest_first() {
        const BALANCE: &str = r#"[{"jsonrpc":"2.0","id":1,"result":"0x1"}]"#;
        const REFUSAL: &str = r#"[{"jsonrpc":"2.0","error":{"code":-32602,"message":"A maximum of 10 addresses is allowed."},"id":1}]"#;
        for (origin, log_queries) in [(EndpointOrigin::Default, 1), (EndpointOrigin::User, 3)] {
            let refusing = LoopbackHttp::start(|request| {
                let is_log_query = request.body.contains("eth_getLogs");
                if is_log_query { ("403 Forbidden", REFUSAL) } else { ("200 OK", BALANCE) }
            });
            let whole = LoopbackHttp::json_rpc(|_, _| Ok(serde_json::json!([])));
            let (refusing, whole) = (refusing.await.unwrap(), whole.await.unwrap());
            let (chain, transport) = (ETHEREUM.chain, Transport::HttpJsonrpc);
            let endpoints = [&refusing, &whole].map(|service| {
                Endpoint::parse(chain, transport, service.url()).unwrap().with_origin(origin)
            });
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            let pool = http_pool_over(chain, transport, Arc::clone(&clock), endpoints.into());
            let node = PooledNode::new(&ETHEREUM, pool, clock).unwrap();
            for _ in 0..3 {
                node.batch(&[RpcCall::new(Method::GetBalance, &[(); 0])]).await.unwrap();
                node.batch(&[RpcCall::new(Method::GetLogs, &[(); 0])]).await.unwrap();
            }
            let asked = (refusing.requests().len(), whole.requests().len());
            assert_eq!(asked, (log_queries + 3, 3), "{origin}");
        }
    }

    #[test]
    fn a_refusal_of_a_shipped_url_does_not_move_the_users_own_url_on_that_host() {
        let (chain, transport) = (ETHEREUM.chain, Transport::HttpJsonrpc);
        let shipped = Endpoint::parse(chain, transport, "https://node.example").unwrap();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let pool = http_pool_over(chain, transport, Arc::clone(&clock), vec![shipped.clone()]);
        let node = PooledNode::new(&ETHEREUM, pool, clock).unwrap();

        let refusal = NetError::Status { endpoint: shipped.label().clone(), status: 403 };
        node.note_refusal(&shipped, Method::GetLogs, &refusal);
        assert_eq!(node.standing(&shipped, Method::GetLogs), Standing::Fallback);
        for origin in [EndpointOrigin::User, EndpointOrigin::Pinned] {
            let keyed = Endpoint::parse(chain, transport, "https://node.example/key").unwrap();
            let standing = node.standing(&keyed.with_origin(origin), Method::GetLogs);
            assert_eq!(standing, Standing::Preferred, "{origin}");
        }
    }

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

    #[test]
    fn an_arbitrum_node_short_of_the_block_a_balance_is_read_at_is_not_at_fault() {
        let message = String::from("unsupported block number 401234567");
        let error = NetError::Rpc { endpoint: endpoint(), code: -32_000, message };
        assert_eq!(classify_batch(&error), Outcome::Skip);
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
