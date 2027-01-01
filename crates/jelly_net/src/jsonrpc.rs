use std::collections::HashMap;

use jelly_core::EndpointLabel;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::error::NetError;

const TARGET: &str = "jelly::net::jsonrpc";

#[derive(Debug, Clone)]
pub struct JsonRpcRequest {
    id: u64,
    text: String,
}

#[derive(Debug, Clone)]
pub struct JsonRpcBatch {
    ids: Vec<u64>,
    text: String,
}

#[derive(Debug, Serialize)]
struct RequestBody<'a, P> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: P,
}

impl JsonRpcRequest {
    pub fn new<P: Serialize>(id: u64, method: &str, params: &P) -> Result<Self, NetError> {
        let text = serde_json::to_string(&RequestBody { jsonrpc: "2.0", id, method, params })
            .map_err(|source| {
                NetError::config("a json-rpc request could not be serialized", source)
            })?;
        Ok(Self { id, text })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn into_string(self) -> String {
        self.text
    }
}

impl JsonRpcBatch {
    pub fn new(requests: &[JsonRpcRequest]) -> Self {
        let width = requests.iter().map(|request| request.as_str().len() + 1).sum::<usize>();
        let mut text = String::with_capacity(width + 2);
        text.push('[');
        for (index, request) in requests.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            text.push_str(request.as_str());
        }
        text.push(']');
        Self { ids: requests.iter().map(|request| request.id).collect(), text }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn into_string(self) -> String {
        self.text
    }

    pub(crate) fn ids(&self) -> &[u64] {
        &self.ids
    }
}

/// Some providers send a bare string.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcError {
    Object { code: i64, message: String, data: Option<Value> },
    Message(String),
}

impl JsonRpcError {
    pub const fn code(&self) -> i64 {
        match *self {
            Self::Object { code, .. } => code,
            Self::Message(_) => 0,
        }
    }

    pub fn message(&self) -> &str {
        match *self {
            Self::Object { ref message, .. } | Self::Message(ref message) => message,
        }
    }

    fn into_error(self, label: &EndpointLabel) -> NetError {
        let code = self.code();
        if code == 429 {
            return NetError::rate_limited(label);
        }
        let message = match self {
            // Pocket Network and Tenderly name the block range they allow only in the data.
            Self::Object { message, data: Some(Value::String(reason)), .. }
                if message.eq_ignore_ascii_case("invalid params") =>
            {
                format!("{message}: {reason}")
            }
            Self::Object { message, .. } | Self::Message(message) => message,
        };
        NetError::Rpc { endpoint: label.clone(), code, message }
    }
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "R: Deserialize<'de>"))]
pub struct JsonRpcResponse<R> {
    pub id: Option<u64>,
    #[serde(default, deserialize_with = "present_result")]
    pub result: Option<R>,
    pub error: Option<JsonRpcError>,
}

/// serde's `Option` folds `null` into `None`, but a null result is an answer, as from
/// `eth_getTransactionReceipt` for a pending transaction.
fn present_result<'de, D, R>(deserializer: D) -> Result<Option<R>, D::Error>
where
    D: Deserializer<'de>,
    R: Deserialize<'de>,
{
    R::deserialize(deserializer).map(Some)
}

/// Logs by position, because serde's message quotes the answer.
pub fn unparsed(
    label: &EndpointLabel,
    source: &serde_json::Error,
    detail: &'static str,
) -> NetError {
    tracing::debug!(
        target: TARGET,
        endpoint = %label,
        detail,
        category = ?source.classify(),
        line = source.line(),
        column = source.column(),
        "an answer does not parse"
    );
    NetError::protocol(label, detail)
}

pub fn json_rpc_decode<T: DeserializeOwned>(
    label: &EndpointLabel,
    body: &str,
) -> Result<T, NetError> {
    json_rpc_decode_result(label, json_rpc_result(label, body)?)
}

pub(crate) fn json_rpc_result<'a>(
    label: &EndpointLabel,
    body: &'a str,
) -> Result<&'a RawValue, NetError> {
    let envelope = serde_json::from_str(body)
        .map_err(|source| unparsed(label, &source, "the answer is not a json-rpc response"))?;
    envelope_result(label, envelope)
}

pub fn json_rpc_decode_result<T: DeserializeOwned>(
    label: &EndpointLabel,
    raw: &RawValue,
) -> Result<T, NetError> {
    serde_json::from_str(raw.get()).map_err(|source| {
        unparsed(label, &source, "the result is not the shape that was asked for")
    })
}

/// The error of a whole request. A body whose `error` is a bare string may not be JSON-RPC at all.
pub(crate) fn json_rpc_refusal(label: &EndpointLabel, body: &[u8]) -> Option<NetError> {
    let envelope: JsonRpcResponse<&RawValue> = serde_json::from_slice(body).ok()?;
    match envelope.error? {
        error @ JsonRpcError::Object { .. } => Some(error.into_error(label)),
        JsonRpcError::Message(_) => None,
    }
}

pub(crate) fn json_rpc_decode_batch<'a>(
    label: &EndpointLabel,
    body: &'a str,
    request_ids: &[u64],
) -> Result<Vec<Result<&'a RawValue, NetError>>, NetError> {
    let envelopes: Vec<JsonRpcResponse<&'a RawValue>> =
        serde_json::from_str(body).map_err(|source| {
            json_rpc_refusal(label, body.as_bytes())
                .unwrap_or_else(|| unparsed(label, &source, "the answer is not a json-rpc batch"))
        })?;
    let mut answers: Vec<Option<Result<&'a RawValue, NetError>>> =
        request_ids.iter().map(|_| None).collect();
    let mut slots: HashMap<u64, &mut Option<Result<&'a RawValue, NetError>>> =
        request_ids.iter().copied().zip(answers.iter_mut()).collect();
    let is_lone = envelopes.len() == 1;
    for envelope in envelopes {
        let Some(id) = envelope.id else {
            return Err(match envelope.error {
                // The BNB Chain data seeds refuse a whole batch this way.
                Some(error @ JsonRpcError::Object { .. }) if is_lone => error.into_error(label),
                _ => NetError::protocol(label, "batch element has no id"),
            });
        };
        let slot = slots
            .get_mut(&id)
            .ok_or_else(|| NetError::protocol(label, "batch element has an unrequested id"))?;
        let answer = match envelope_result(label, envelope) {
            Err(error @ NetError::Rpc { .. }) => Err(error),
            answer => Ok(answer?),
        };
        if slot.is_some() {
            return Err(NetError::protocol(label, "batch element id repeats"));
        }
        **slot = Some(answer);
    }
    answers
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| NetError::protocol(label, "batch is missing an element"))
}

pub(crate) fn envelope_result<R>(
    label: &EndpointLabel,
    envelope: JsonRpcResponse<R>,
) -> Result<R, NetError> {
    if let Some(error) = envelope.error {
        return Err(error.into_error(label));
    }
    envelope
        .result
        .ok_or_else(|| NetError::protocol(label, "response has neither result nor error"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label() -> EndpointLabel {
        EndpointLabel::new("https", "example.com", None)
    }

    #[test]
    fn a_batch_is_reordered_by_id() {
        let body = r#"[{"jsonrpc":"2.0","id":2,"result":22},{"jsonrpc":"2.0","id":1,"result":11}]"#;
        let answers = json_rpc_decode_batch(&label(), body, &[1, 2]).expect("two answers");
        assert_eq!(answers[0].as_ref().expect("a result").get(), "11");
        assert_eq!(answers[1].as_ref().expect("a result").get(), "22");
    }

    #[test]
    fn a_calls_own_error_stays_with_its_element() {
        let body = r#"[{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}},{"jsonrpc":"2.0","id":2,"result":22}]"#;
        let answers = json_rpc_decode_batch(&label(), body, &[1, 2]).expect("two answers");
        assert!(matches!(answers[0], Err(NetError::Rpc { code: -32601, .. })), "{answers:?}");
        assert_eq!(answers[1].as_ref().expect("a result").get(), "22");
    }

    #[test]
    fn a_batch_that_does_not_match_the_request_is_refused() {
        for body in [
            r#"[{"jsonrpc":"2.0","id":1,"result":11}]"#,
            r#"[{"jsonrpc":"2.0","id":1,"result":11},{"jsonrpc":"2.0","id":1,"result":12}]"#,
            r#"[{"jsonrpc":"2.0","id":1,"result":11},{"jsonrpc":"2.0","id":9,"result":12}]"#,
            r#"[{"jsonrpc":"2.0","result":11},{"jsonrpc":"2.0","id":2,"result":12}]"#,
        ] {
            let error = json_rpc_decode_batch(&label(), body, &[1, 2]).expect_err(body);
            assert!(matches!(error, NetError::Protocol { .. }), "{body}");
        }
    }

    #[test]
    fn a_batch_remembers_the_id_of_every_request_in_it() {
        let first = JsonRpcRequest::new(4, "eth_chainId", &[(); 0]).expect("a request");
        let second = JsonRpcRequest::new(9, "eth_blockNumber", &[(); 0]).expect("a request");
        let batch = JsonRpcBatch::new(&[first, second]);
        assert_eq!(batch.ids(), [4, 9]);
    }

    #[test]
    fn a_null_result_is_an_answer_and_not_a_missing_member() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        assert_eq!(json_rpc_decode::<Option<u64>>(&label(), body).expect("a decoded null"), None);

        let batch = r#"[{"jsonrpc":"2.0","id":1,"result":null}]"#;
        let answers = json_rpc_decode_batch(&label(), batch, &[1]).expect("one answer");
        assert_eq!(answers[0].as_ref().expect("a result").get(), "null");
    }

    /// JSON-RPC 2.0 has a server that can't take a batch answer it with one object.
    #[test]
    fn a_batch_refused_as_a_whole_keeps_the_code_and_message_of_its_error() {
        let answer = |error: &str| {
            let body = format!(r#"{{"jsonrpc":"2.0","id":null,"error":{error}}}"#);
            json_rpc_decode_batch(&label(), &body, &[1, 2]).expect_err("a refusal")
        };
        let limited = answer(r#"{"code":429,"message":"Too many requests"}"#);
        assert!(matches!(limited, NetError::RateLimited { .. }), "{limited}");
        let wide = answer(r#"{"code":-32005,"message":"query returned more than 10000 results"}"#);
        assert!(
            matches!(wide, NetError::Rpc { code: -32005, ref message, .. }
                if message == "query returned more than 10000 results"),
            "{wide}"
        );
        let unreadable = answer(r#""no batches""#);
        assert!(matches!(unreadable, NetError::Protocol { .. }), "{unreadable}");
    }

    #[test]
    fn a_batch_refused_in_an_array_of_one_keeps_the_code_and_message_of_its_error() {
        const REFUSAL: &str = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32005,"message":"method eth_getLogs in batch triggered rate limit"}}"#;
        let answer = |body: &str| json_rpc_decode_batch(&label(), body, &[1, 2]).expect_err(body);
        let refused = answer(&format!("[{REFUSAL}]"));
        assert!(
            matches!(refused, NetError::Rpc { code: -32005, ref message, .. }
                if message == "method eth_getLogs in batch triggered rate limit"),
            "{refused}"
        );
        for unreadable in [
            format!(r#"[{REFUSAL},{{"jsonrpc":"2.0","id":2,"result":22}}]"#),
            r#"[{"jsonrpc":"2.0","id":null,"result":11}]"#.to_owned(),
            r#"[{"jsonrpc":"2.0","id":null,"error":"no batches"}]"#.to_owned(),
        ] {
            let error = answer(&unreadable);
            assert!(matches!(error, NetError::Protocol { .. }), "{unreadable}: {error}");
        }
    }

    #[test]
    fn an_invalid_params_error_says_why_when_only_its_data_does() {
        for (error, expected) in [
            (
                r#"{"code":-32602,"message":"Invalid params","data":"narrow the block range"}"#,
                "Invalid params: narrow the block range",
            ),
            (
                r#"{"code":-32602,"message":"invalid params","data":{"field":"to"}}"#,
                "invalid params",
            ),
            (r#"{"code":-32602,"message":"invalid params","data":null}"#, "invalid params"),
            (
                r#"{"code":3,"message":"execution reverted","data":"0x08c379a0"}"#,
                "execution reverted",
            ),
        ] {
            let body = format!(r#"{{"jsonrpc":"2.0","id":1,"error":{error}}}"#);
            let refused = json_rpc_decode::<u64>(&label(), &body).expect_err(error);
            let NetError::Rpc { message, .. } = refused else { panic!("{refused}") };
            assert_eq!(message, expected, "{error}");
        }
    }

    #[test]
    fn an_rpc_rate_limit_is_classified_for_single_and_batch_responses() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":429,"message":"Too many requests for a specific RPC call"}}"#;
        let single = json_rpc_decode::<u64>(&label(), body).expect_err("a rate limit");
        let batch = format!("[{body}]");
        let batched = json_rpc_decode_batch(&label(), &batch, &[1]).expect_err("a rate limit");
        for error in [single, batched] {
            assert!(matches!(error, NetError::RateLimited { retry_after: None, .. }), "{error}");
            assert_eq!(error.kind(), jelly_core::FailureKind::RateLimited);
            assert_eq!(error.label(), Some(&label()));
        }
    }
}
