use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_net::{
    BestAnswer, HttpClient, HttpEndpoint, HttpRequest, NetError, Outcome, Pool, PublicLink,
};
use serde_json::{Value, json};

use crate::config::is_mainnet;
use crate::error::TonError;
use crate::method::Method;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BYTES: usize = 4_000_000;
const MAX_METADATA_BYTES: usize = 256 * 1024;

type IsUsable<'a> = &'a (dyn for<'value> Fn(u64, &'value Value) -> bool + Send + Sync);

#[async_trait]
pub trait TonNode: Send + Sync + fmt::Debug {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError>;
    /// The account at the newest block of one endpoint, the furthest along if `is_usable` takes
    /// none. The default has no other endpoint to ask.
    async fn head(
        &self,
        address: &str,
        _is_usable: IsUsable<'_>,
    ) -> Result<(u64, Value), TonError> {
        let params = json!({"address": address});
        let account = self.call(Method::GetAddressInformation, params).await?;
        Ok((block_of(&account).ok_or(TonError::Protocol)?, account))
    }
    /// May reach several endpoints. The wallet's sequence number lets the bytes land only once.
    async fn broadcast(&self, boc: &str) -> Result<(), TonError>;
    /// The document a jetton links to, from its issuer's own server.
    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError>;
}

#[derive(Debug)]
pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    http: HttpClient,
}

impl PooledNode {
    pub(crate) const fn new(pool: Arc<Pool<HttpEndpoint>>, http: HttpClient) -> Self {
        Self { pool, http }
    }

    async fn ask(
        &self,
        method: Method,
        params: Value,
        classify: fn(&NetError) -> Outcome,
    ) -> Result<Value, TonError> {
        Ok(self
            .pool
            .call(method.as_str(), classify, async |endpoint: Arc<HttpEndpoint>| {
                let answer = request(&endpoint, method, &params, REQUEST_TIMEOUT).await?;
                if !is_answered(method, &params, &answer) {
                    return Err(NetError::protocol(endpoint.label(), "unusable TON answer"));
                }
                Ok(answer)
            })
            .await?)
    }
}

const fn classify(error: &NetError) -> Outcome {
    if matches!(error, NetError::TooLarge { .. }) { Outcome::Fail } else { Outcome::Rotate }
}

/// Every endpoint refuses a message that already landed, so a refusal says nothing about one.
const fn classify_broadcast(error: &NetError) -> Outcome {
    if matches!(error, NetError::Status { .. } | NetError::Protocol { .. }) {
        Outcome::Skip
    } else {
        classify(error)
    }
}

pub(crate) fn newest_block(info: &Value) -> Option<u64> {
    if is_mainnet(info) != Some(true) {
        return None;
    }
    info.pointer("/last/seqno").and_then(Value::as_u64).filter(|height| *height > 0)
}

fn block_of(answer: &Value) -> Option<u64> {
    answer.pointer("/block_id/seqno").and_then(Value::as_u64)
}

/// Another endpoint can do better than one that is at another block or lacks the history.
fn is_answered(method: Method, params: &Value, answer: &Value) -> bool {
    match method {
        Method::GetAddressInformation | Method::RunGet => {
            params["seqno"].is_null() || block_of(answer) == params["seqno"].as_u64()
        }
        Method::GetTransactions => answer[0]["transaction_id"]["lt"] == params["lt"],
        Method::EstimateFee => answer["source_fees"].is_object(),
        Method::GetMasterchainInfo | Method::SendBoc => true,
    }
}

pub(crate) async fn request(
    endpoint: &HttpEndpoint,
    method: Method,
    params: &Value,
    timeout: Duration,
) -> Result<Value, NetError> {
    let document =
        json!({"jsonrpc": "2.0", "id": 1, "method": method.as_str(), "params": params}).to_string();
    let body = endpoint
        .send(
            "",
            HttpRequest::post_json(&document)
                .with_timeout(timeout)
                .with_max_bytes(MAX_RESPONSE_BYTES),
        )
        .await?
        .into_body()?;
    let mut response: Value = serde_json::from_str(&body)
        .map_err(|_| NetError::protocol(endpoint.label(), "invalid TON response"))?;
    if response["ok"] == false || response.get("error").is_some() {
        return Err(NetError::protocol(endpoint.label(), "TON request refused"));
    }
    response
        .get_mut("result")
        .map(Value::take)
        .filter(|result| !result.is_null())
        .ok_or_else(|| NetError::protocol(endpoint.label(), "missing TON result"))
}

#[async_trait]
impl TonNode for PooledNode {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError> {
        self.ask(method, params, classify).await
    }

    async fn head(&self, address: &str, is_usable: IsUsable<'_>) -> Result<(u64, Value), TonError> {
        let best = BestAnswer::default();
        let read = self
            .pool
            .call("TON account", classify, async |endpoint: Arc<HttpEndpoint>| {
                let label = endpoint.label();
                let params = json!({"address": address});
                let account =
                    request(&endpoint, Method::GetAddressInformation, &params, REQUEST_TIMEOUT)
                        .await?;
                let tip = block_of(&account)
                    .ok_or_else(|| NetError::protocol(label, "missing TON block"))?;
                if is_usable(tip, &account) {
                    return Ok((tip, account));
                }
                // No failure, since the local clock can be what is off.
                Err(best.set_aside(label, tip, (tip, account)))
            })
            .await;
        Ok(best.settle(read)?)
    }

    async fn broadcast(&self, boc: &str) -> Result<(), TonError> {
        self.ask(Method::SendBoc, json!({"boc": boc}), classify_broadcast).await?;
        Ok(())
    }

    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError> {
        Ok(self.http.fetch(link, REQUEST_TIMEOUT, MAX_METADATA_BYTES).await?)
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use jelly_core::{
        Amount, AssetId, ChainAdapter as _, Clock as _, SystemClock, Transport,
        test_util::{FakeClock, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder},
    };
    use jelly_net::test_util::{LoopbackHttp, http_pool};

    use super::*;
    use crate::adapter::TonAdapter;
    use crate::config::CHAIN;
    use crate::wallet::{Version, wallet_address};

    const TIP: u64 = 100;

    fn node(servers: &[&LoopbackHttp]) -> Arc<PooledNode> {
        let http = HttpClient::new(None).expect("an http client");
        let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
        let pool = http_pool(CHAIN, Transport::HttpJsonrpc, Arc::new(SystemClock), &urls);
        Arc::new(PooledNode::new(pool, http))
    }

    #[tokio::test]
    async fn bug_a_send_one_endpoint_keeps_refusing_is_offered_to_another() {
        let refusing = LoopbackHttp::start(|_| ("403 Forbidden", String::from(r#"{"ok":false}"#)))
            .await
            .unwrap();
        let working =
            LoopbackHttp::start(|_| ("200 OK", json!({"ok": true, "result": {}}).to_string()))
                .await
                .unwrap();
        let node = node(&[&refusing, &working]);
        for _ in 0..3 {
            // Past its cooldown, the first endpoint answers a pass's reads between two resends.
            tokio::time::sleep(Duration::from_millis(5)).await;
            for _ in 0..4 {
                node.pool.call("read", classify, async |_| Ok(())).await.unwrap();
            }
            let _ = node.broadcast("").await;
        }
        assert!(
            !working.requests().is_empty(),
            "all {} attempts went to the endpoint that refuses them",
            refusing.requests().len()
        );
    }

    #[tokio::test]
    async fn bug_an_answer_without_the_history_asked_for_goes_to_the_next_endpoint() {
        let page = json!([{"transaction_id": {"lt": "7"}}]);
        let mut servers = Vec::new();
        for result in [json!([]), page.clone()] {
            let answer = json!({"ok": true, "result": result}).to_string();
            servers.push(LoopbackHttp::start(move |_| ("200 OK", answer.clone())).await.unwrap());
        }
        let node = node(&[&servers[0], &servers[1]]);
        let read = node.call(Method::GetTransactions, json!({"lt": "7"})).await;
        assert_eq!(read.unwrap(), page);
    }

    async fn serving(tip: u64, now_unix_secs: i64) -> LoopbackHttp {
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let result = match call["method"].as_str() {
                Some("getMasterchainInfo") => json!({"last": {"seqno": tip}, "init": {
                    "root_hash": "F6OpKZKqvqeFp6CQmFomXNMfMj2EnaUSOXN+Mh+wVWk=",
                    "file_hash": "XplPz01CXAps5qeSWUtxcyBfdAo5zVb1N979KLSKD24="}}),
                Some("getAddressInformation") => {
                    let block = call["params"]["seqno"].as_u64().unwrap_or(tip);
                    if block > tip {
                        return ("500 Internal Server Error", String::from(r#"{"ok":false}"#));
                    }
                    let unix_secs = now_unix_secs - if block == TIP { 0 } else { 3_600 };
                    json!({"balance": "5000000000", "state": "uninitialized", "code": "",
                        "data": "", "block_id": {"seqno": block}, "sync_utime": unix_secs,
                        "last_transaction_id": {"lt": "0", "hash": STANDARD.encode([0; 32])}})
                }
                Some("estimateFee") => json!({"source_fees": {
                    "in_fwd_fee": 1_000, "storage_fee": 0, "gas_fee": 1_000, "fwd_fee": 1_000}}),
                method => panic!("the test serves no {method:?}"),
            };
            ("200 OK", json!({"ok": true, "result": result}).to_string())
        })
        .await
        .expect("a loopback server")
    }

    #[tokio::test]
    async fn bug_a_node_stuck_on_an_old_block_does_not_stop_sends_a_current_one_can_serve() {
        const PUBKEY: [u8; 32] = [7; 32];
        let clock = Arc::new(FakeClock::default());
        let now_unix_secs = clock.now_secs().unwrap();
        let stuck = serving(TIP - 50, now_unix_secs).await;
        let current = serving(TIP, now_unix_secs).await;
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = TonAdapter::new(node(&[&stuck, &current]), cursors, clock, Vec::new());
        let address = wallet_address(&PUBKEY, Version::V5r1);
        let mut watched = WatchedAddressBuilder::new(1, CHAIN, &address).build();
        watched.pubkey = Some(PUBKEY);
        adapter.set_watch_set(&[watched]).await.unwrap();
        let recipient = wallet_address(&[8; 32], Version::V5r1);
        let amount = Amount::from_base_units(1_000);
        let request = TxRequestBuilder::new(1, &recipient, AssetId::Native(CHAIN), amount).build();
        let mut quotes = Vec::new();
        for _ in 0..3 {
            quotes.push(adapter.quote_fee(&request).await);
        }
        assert!(
            quotes.iter().any(Result::is_ok),
            "the current node was asked {} time(s) in three tries: {quotes:?}",
            current.requests().len()
        );
    }
}
