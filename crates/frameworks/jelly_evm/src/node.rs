use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Bytes, U256};
use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{HttpEndpoint, JsonRpcBatch, JsonRpcRequest, NetError, Outcome, Pool};
use serde::Serialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::value::{RawValue, to_raw_value};

use crate::error::{self, EvmError};
use crate::method::Method;
use crate::params::EvmParams;
use crate::rpc::{FeeHistory, LogEntry, Receipt};

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct RpcCall {
    method: Method,
    params: Box<RawValue>,
    least_height: u64,
    can_be_unknown: bool,
}

impl RpcCall {
    /// `params` is the whole positional list, usually a tuple.
    pub(crate) fn new<P: Serialize>(method: Method, params: &P) -> Self {
        let params = to_raw_value(params).expect("every parameter list this crate sends is json");
        Self { method, params, least_height: 0, can_be_unknown: false }
    }

    pub(crate) fn bare(method: Method) -> Self {
        Self::new(method, &[(); 0])
    }

    /// Asks for the newest block, which only a node that has reached `least` can answer.
    ///
    /// Asked first in a batch, it bounds what the calls after it can have seen.
    pub(crate) fn height(least: u64) -> Self {
        Self { least_height: least, ..Self::bare(Method::BlockNumber) }
    }

    /// For a call into a contract that can fail on every node. In a batch, its failure comes back
    /// as null.
    #[must_use]
    pub(crate) fn or_unknown(self) -> Self {
        Self { can_be_unknown: true, ..self }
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
            Method::BlockNumber => height_of(answer).is_some(),
            Method::Call => reads::<Bytes>(answer),
            Method::FeeHistory => reads::<FeeHistory>(answer),
            Method::GetLogs => reads::<Vec<LogEntry>>(answer),
            Method::GetTransactionReceipt => reads::<Option<Receipt>>(answer),
            Method::GetTransactionByHash => reads::<Option<IgnoredAny>>(answer),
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
            && height_of(&answer).is_some_and(|height| height < self.least_height);
        if is_behind {
            let detail = "it has not reached the block this request needs";
            return Err(NetError::passed_over(endpoint, detail));
        }
        Ok(answer)
    }
}

fn height_of(answer: &RawValue) -> Option<u64> {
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

    pub(crate) fn check_count(&self, method: Method, asked: usize) -> Result<(), EvmError> {
        if self.results.len() == asked {
            return Ok(());
        }
        Err(EvmError::answer(
            &self.endpoint,
            method,
            format!("a batch of {asked} answered with {}", self.results.len()),
        ))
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

pub struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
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
    pub fn new(params: &EvmParams, pool: Arc<Pool<HttpEndpoint>>) -> Result<Self, EvmError> {
        let chain = pool.chain();
        if chain != params.chain {
            return Err(EvmError::ForeignChain { chain });
        }
        if pool.endpoints().is_empty() {
            return Err(EvmError::Net(NetError::NoEndpoints { chain }));
        }
        Ok(Self { pool })
    }

    const fn classifier(method: Method) -> fn(&NetError) -> Outcome {
        match method {
            Method::GetLogs => error::classify_logs,
            Method::SendRawTransaction => error::classify_broadcast,
            Method::ChainId
            | Method::BlockNumber
            | Method::GetBalance
            | Method::GetTransactionCount
            | Method::Call
            | Method::EstimateGas
            | Method::FeeHistory
            | Method::GetTransactionReceipt
            | Method::GetTransactionByHash => error::classify,
        }
    }

    async fn one(&self, call: &RpcCall, attempts: Attempts) -> Result<Answered, EvmError> {
        let method = call.method();
        let request = document(1, call)?;
        let classify = Self::classifier(method);
        let run = move |endpoint: Arc<HttpEndpoint>| {
            let request = request.clone();
            async move {
                let result = endpoint.rpc::<Box<RawValue>>(&request, REQUEST_TIMEOUT).await?;
                let result = call.checked(endpoint.label(), result)?;
                Ok(Answered::new(endpoint.label().clone(), vec![result]))
            }
        };
        let answered = match attempts {
            Attempts::UntilAnswered => self.pool.call(method.as_str(), classify, run).await,
            Attempts::Once => self.pool.broadcast_once(method.as_str(), classify, run).await,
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
        let is_log_read = calls.iter().any(|call| call.method() == Method::GetLogs);
        let (method, classify): (Method, fn(&NetError) -> Outcome) = if is_log_read {
            (Method::GetLogs, error::classify_logs)
        } else {
            (calls[0].method(), classify_batch)
        };
        self.pool
            .call(method.as_str(), classify, move |endpoint: Arc<HttpEndpoint>| {
                let batch = batch.clone();
                async move {
                    let answers = endpoint.rpc_batch(&batch, REQUEST_TIMEOUT).await?;
                    let results = results_of(calls, endpoint.label(), answers)?;
                    Ok(Answered::new(endpoint.label().clone(), results))
                }
            })
            .await
            .map_err(|error| EvmError::from_net(method, error))
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.one(call, Attempts::Once).await
    }
}

/// A node that ran one contract call can run them all, so the one that failed beside it is to blame
/// itself.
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

/// Nodes cap the gas of a call differently, so an aggregate one can't finish another may, and
/// neither is at fault.
fn classify_batch(error: &NetError) -> Outcome {
    if let NetError::Rpc { message, .. } = error
        && message.to_ascii_lowercase().contains("out of gas")
    {
        return Outcome::Skip;
    }
    error::classify(error)
}

fn document(id: u64, call: &RpcCall) -> Result<JsonRpcRequest, EvmError> {
    JsonRpcRequest::new(id, call.method().as_str(), &call.params()).map_err(EvmError::Net)
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;
    use crate::rpc::BlockTag;

    #[test]
    fn a_call_serializes_its_parameter_list_once_and_keeps_its_method() {
        let call = RpcCall::new(Method::GetTransactionCount, &("0xabc", BlockTag::Pending));
        assert_eq!(call.method(), Method::GetTransactionCount);
        assert_eq!(call.params().get(), r#"["0xabc","pending"]"#);

        let bare = RpcCall::bare(Method::BlockNumber);
        assert_eq!(bare.params().get(), "[]");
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
        batch.check_count(Method::GetBalance, 3).unwrap();
        let short = batch.check_count(Method::GetBalance, 4).expect_err("one answer short");
        assert!(short.to_string().contains("a batch of 4 answered with 3"), "{short}");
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

    #[test]
    fn an_empty_answer_decodes_nothing() {
        let empty = answered(&[]);
        empty.check_count(Method::BlockNumber, 0).unwrap();
        empty.decode::<u64>(Method::BlockNumber).unwrap_err();
    }
}
