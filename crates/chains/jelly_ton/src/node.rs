use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_net::{HttpClient, HttpEndpoint, HttpRequest, NetError, Outcome, Pool, PublicLink};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::sleep;

use crate::config::{CHAIN, is_mainnet};
use crate::error::TonError;
use crate::method::Method;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BYTES: usize = 4_000_000;
const MAX_METADATA_BYTES: usize = 256 * 1024;
// TON Center allows one request per second without a key, and every endpoint is paced
// like it. `PooledNode::gate` makes the spacing hold, except for identity checks.
const REQUEST_SPACING: Duration = Duration::from_millis(1_100);
const REFUSED_HEAD: &str = "the TON endpoint is behind";

/// Judges a block and an account as of it.
type IsUsable<'a> = &'a (dyn for<'value> Fn(u64, &'value Value) -> bool + Send + Sync);

#[async_trait]
pub trait TonNode: Send + Sync + fmt::Debug {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError>;
    /// The newest block and the account as of it, both from one endpoint. `is_usable` can turn an
    /// endpoint down for the next, and if it takes none, this is the furthest along. By default,
    /// there is no other endpoint to ask.
    async fn head(
        &self,
        address: &str,
        _is_usable: IsUsable<'_>,
    ) -> Result<(u64, Value), TonError> {
        let tip = newest_block(&self.call(Method::GetMasterchainInfo, json!({})).await?)
            .ok_or(TonError::Protocol)?;
        let params = json!({"address": address, "seqno": tip});
        Ok((tip, self.call(Method::GetAddressInformation, params).await?))
    }
    /// Offers the same bytes to each endpoint until one takes them. The wallet's sequence number
    /// lets them land only once.
    async fn broadcast(&self, boc: &str) -> Result<(), TonError>;
    /// The document a jetton links to, from its issuer's own server.
    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError>;
}

#[derive(Debug)]
pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    http: HttpClient,
    gate: Mutex<()>,
}

impl PooledNode {
    pub(crate) fn new(pool: Arc<Pool<HttpEndpoint>>, http: HttpClient) -> Result<Self, TonError> {
        if pool.chain() != CHAIN || pool.endpoints().is_empty() {
            return Err(TonError::Invalid("Configure a TON mainnet endpoint."));
        }
        Ok(Self { pool, http, gate: Mutex::new(()) })
    }

    async fn ask(
        &self,
        method: Method,
        params: Value,
        classify: fn(&NetError) -> Outcome,
    ) -> Result<Value, TonError> {
        let _guard = self.gate.lock().await;
        Ok(self
            .pool
            .call(method.as_str(), classify, async |endpoint: Arc<HttpEndpoint>| {
                request(&endpoint, method, &params, REQUEST_TIMEOUT).await
            })
            .await?)
    }
}

fn classify(error: &NetError) -> Outcome {
    if matches!(error, NetError::TooLarge { .. }) {
        Outcome::Fail
    } else if matches!(error, NetError::Protocol { detail, .. } if *detail == REFUSED_HEAD) {
        // Its other answers can be sound, and the local clock can be what is off.
        Outcome::Skip
    } else {
        Outcome::Rotate
    }
}

/// Every endpoint refuses a message that already landed, so a refusal says nothing about one.
fn classify_broadcast(error: &NetError) -> Outcome {
    if matches!(error, NetError::Status { .. } | NetError::Protocol { .. }) {
        Outcome::Skip
    } else {
        classify(error)
    }
}

/// Of mainnet only.
pub(crate) fn newest_block(info: &Value) -> Option<u64> {
    if is_mainnet(info) != Some(true) {
        return None;
    }
    info.pointer("/last/seqno").and_then(Value::as_u64).filter(|height| *height > 0)
}

pub(crate) async fn request(
    endpoint: &HttpEndpoint,
    method: Method,
    params: &Value,
    timeout: Duration,
) -> Result<Value, NetError> {
    sleep(REQUEST_SPACING).await;
    let document =
        json!({"jsonrpc": "2.0", "id": 1, "method": method.as_str(), "params": params}).to_string();
    let body = endpoint
        .send("", HttpRequest::post_json(&document, timeout).with_max_bytes(MAX_RESPONSE_BYTES))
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
        let _guard = self.gate.lock().await;
        let refused = parking_lot::Mutex::new(None::<(u64, Value)>);
        let read = self
            .pool
            .call("TON account", classify, async |endpoint: Arc<HttpEndpoint>| {
                let label = endpoint.label();
                let info =
                    request(&endpoint, Method::GetMasterchainInfo, &json!({}), REQUEST_TIMEOUT)
                        .await?;
                let tip = newest_block(&info)
                    .ok_or_else(|| NetError::protocol(label, "missing TON block"))?;
                let params = json!({"address": address, "seqno": tip});
                let account =
                    request(&endpoint, Method::GetAddressInformation, &params, REQUEST_TIMEOUT)
                        .await?;
                if is_usable(tip, &account) {
                    return Ok((tip, account));
                }
                let mut refused = refused.lock();
                if refused.as_ref().is_none_or(|(known, _)| *known < tip) {
                    *refused = Some((tip, account));
                }
                Err(NetError::protocol(label, REFUSED_HEAD))
            })
            .await;
        match (read, refused.into_inner()) {
            (Err(_), Some(head)) => Ok(head),
            (read, _) => Ok(read?),
        }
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
    use jelly_net::{
        Endpoint, HttpConnector, NetRuntime, NoIdentity, PacerPolicy, test_util::LoopbackHttp,
    };

    use super::*;
    use crate::adapter::TonAdapter;
    use crate::wallet::{Version, wallet_address};

    const TIP: u64 = 100;

    fn node(servers: &[&LoopbackHttp]) -> Arc<PooledNode> {
        let http = HttpClient::new(None).expect("an http client");
        let connector = Arc::new(HttpConnector::new(http.clone(), Arc::new(NoIdentity)));
        let endpoints = servers
            .iter()
            .map(|server| {
                Endpoint::parse(CHAIN, Transport::HttpJsonrpc, server.url())
                    .expect("an endpoint url")
            })
            .collect();
        let runtime = NetRuntime::with_pacing(Arc::new(SystemClock), PacerPolicy::UNTHROTTLED);
        let pool = runtime.pool(CHAIN, Transport::HttpJsonrpc, connector, endpoints);
        Arc::new(PooledNode::new(Arc::new(pool), http).expect("a pool with an endpoint"))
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
            // The first endpoint answers what a pass reads between two resends, once its cooldown
            // after a refusal is over.
            sleep(Duration::from_millis(5)).await;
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

    /// Its newest block is `tip`. Block `TIP` is from `now_unix_secs` and any other from an hour
    /// before.
    async fn serving(tip: u64, now_unix_secs: i64) -> LoopbackHttp {
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let result = match call["method"].as_str() {
                Some("getMasterchainInfo") => json!({"last": {"seqno": tip}, "init": {
                    "root_hash": "F6OpKZKqvqeFp6CQmFomXNMfMj2EnaUSOXN+Mh+wVWk=",
                    "file_hash": "XplPz01CXAps5qeSWUtxcyBfdAo5zVb1N979KLSKD24="}}),
                Some("getAddressInformation") => {
                    let block = call["params"]["seqno"].as_u64().expect("the call names a block");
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
