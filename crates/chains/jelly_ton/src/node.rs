use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{
    BestAnswer, HttpClient, HttpEndpoint, HttpRequest, NetError, Outcome, Pool, PublicLink,
};
use serde_json::{Value, json};

use crate::client::is_readable;
use crate::config::is_mainnet;
use crate::error::TonError;
use crate::method::Method;
use crate::spacing::Spacing;

/// A link names a host outside the pool.
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BYTES: usize = 4_000_000;
const MAX_METADATA_BYTES: usize = 256 * 1024;
/// Long enough for the exit code in a refusal of a message.
const MAX_REFUSAL_CHARS: usize = 300;

type IsUsable<'a> = &'a (dyn for<'value> Fn(u64, &'value Value) -> bool + Send + Sync);

#[async_trait]
pub trait TonNode: Send + Sync + fmt::Debug {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError>;
    /// The account at the newest block of an endpoint `is_usable` takes, or else at the newest of
    /// all. The default has no other endpoint to ask.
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
    spacing: Arc<Spacing>,
}

impl PooledNode {
    pub(crate) const fn new(
        pool: Arc<Pool<HttpEndpoint>>,
        http: HttpClient,
        spacing: Arc<Spacing>,
    ) -> Self {
        Self { pool, http, spacing }
    }

    async fn request(
        &self,
        endpoint: &HttpEndpoint,
        method: Method,
        params: &Value,
    ) -> Result<Value, NetError> {
        let asked = request(endpoint, method, params, None);
        self.spacing.run(endpoint.endpoint(), asked).await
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
                let answer = self.request(&endpoint, method, &params).await?;
                if !is_readable(method, &params, &answer) {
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
    if matches!(error, NetError::Status { .. } | NetError::Protocol { .. } | NetError::Rpc { .. }) {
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

pub(crate) fn block_of(answer: &Value) -> Option<u64> {
    answer.pointer("/block_id/seqno").and_then(Value::as_u64).filter(|height| *height > 0)
}

pub(crate) async fn request(
    endpoint: &HttpEndpoint,
    method: Method,
    params: &Value,
    timeout: Option<Duration>,
) -> Result<Value, NetError> {
    let document =
        json!({"jsonrpc": "2.0", "id": 1, "method": method.as_str(), "params": params}).to_string();
    let (status, body) = endpoint
        .send(
            "",
            HttpRequest::post_json(&document)
                .with_timeout(timeout)
                .with_max_bytes(MAX_RESPONSE_BYTES),
        )
        .await?
        .into_answer()?;
    let label = endpoint.label();
    let response: Option<Value> = serde_json::from_str(&body).ok();
    if let Some(refused) = response
        .as_ref()
        .filter(|response| response["ok"] == false || response.get("error").is_some())
    {
        return Err(refusal(label, status, refused));
    }
    if !(200..300).contains(&status) {
        return Err(NetError::Status { endpoint: label.clone(), status });
    }
    response
        .ok_or_else(|| NetError::protocol(label, "invalid TON response"))?
        .get_mut("result")
        .map(Value::take)
        .filter(|result| !result.is_null())
        .ok_or_else(|| NetError::protocol(label, "missing TON result"))
}

fn refusal(label: &EndpointLabel, status: u16, response: &Value) -> NetError {
    let error = &response["error"];
    let text = error.as_str().or_else(|| error["message"].as_str()).unwrap_or_default();
    NetError::Rpc {
        endpoint: label.clone(),
        code: response["code"].as_i64().unwrap_or_else(|| i64::from(status)),
        message: text.chars().take(MAX_REFUSAL_CHARS).collect(),
    }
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
                    self.request(&endpoint, Method::GetAddressInformation, &params).await?;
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
        Ok(self.http.fetch(link, METADATA_TIMEOUT, MAX_METADATA_BYTES).await?)
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use jelly_core::{
        Amount, AssetId, ChainAdapter as _, ChainError, Clock as _, ScriptKind, SystemClock,
        Transport,
        test_util::{FakeClock, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder},
    };
    use jelly_keypair::Ed25519Key;
    use jelly_net::test_util::{LoopbackHttp, http_pool};

    use super::*;
    use crate::adapter::TonAdapter;
    use crate::config::CHAIN;
    use crate::entry::ENTRY;
    use crate::wallet::{Version, wallet_address};

    const TIP: u64 = 100;

    fn node(servers: &[&LoopbackHttp]) -> Arc<PooledNode> {
        let http = HttpClient::new(None).expect("an http client");
        let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
        let pool = http_pool(CHAIN, Transport::HttpJsonrpc, Arc::new(SystemClock), &urls);
        Arc::new(PooledNode::new(pool, http, Arc::new(Spacing::new(Arc::new(SystemClock)))))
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

    async fn serving(tip: u64, now_unix_secs: i64) -> LoopbackHttp {
        serving_sends(tip, now_unix_secs, ("200 OK", json!({"ok": true, "result": {}}))).await
    }

    async fn serving_sends(
        tip: u64,
        now_unix_secs: i64,
        (sent_status, sent): (&'static str, Value),
    ) -> LoopbackHttp {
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
                Some("sendBoc") => return (sent_status, sent.to_string()),
                method => panic!("the test serves no {method:?}"),
            };
            ("200 OK", json!({"ok": true, "result": result}).to_string())
        })
        .await
        .expect("a loopback server")
    }

    fn adapter_over(servers: &[&LoopbackHttp], clock: Arc<FakeClock>) -> TonAdapter {
        TonAdapter::new(node(servers), Arc::new(MemoryCursorStore::new()), clock, Vec::new())
    }

    /// From `mytonwallet`'s `broadcastOutcome.test.ts`.
    fn wallet_rejection(code: &str) -> String {
        format!(
            "LITE_SERVER_UNKNOWN: cannot apply external message to current state : External \
             message was not accepted\nCannot run message on account: inbound external message \
             rejected by transaction:\n{code}, steps=27, gas_used=0"
        )
    }

    #[tokio::test]
    async fn bug_an_answer_that_cannot_be_used_goes_to_the_next_endpoint() {
        let address = wallet_address(&[8; 32], Version::V5r1);
        let hash = STANDARD.encode([7; 32]);
        let account = json!({"balance":"5","state":"active","code":"","data":"",
            "block_id":{"seqno":TIP},"sync_utime":1,"last_transaction_id":{"lt":"7","hash":hash}});
        let ran = json!({"exit_code":0,"stack":[],"block_id":{"seqno":TIP}});
        let rows = json!([{"utime":1,"data":"","transaction_id":{"lt":"7","hash":hash}}]);
        let fees = json!({"source_fees":
            {"in_fwd_fee":1_000,"storage_fee":0,"gas_fee":1_000,"fwd_fee":1_000}});
        let at_tip = json!({"address":address,"seqno":TIP});
        let page = json!({"address":address,"lt":"7","hash":hash,"limit":1});
        let without = |answer: &Value, pointer: &str| {
            let mut answer = answer.clone();
            *answer.pointer_mut(pointer).expect("the answer has it") = Value::Null;
            answer
        };
        let moved = |answer: &Value| {
            let mut answer = answer.clone();
            answer["block_id"]["seqno"] = json!(TIP - 1);
            answer
        };
        let mut others = rows.clone();
        others[0]["transaction_id"]["lt"] = json!("8");
        for (method, params, right, wrong) in [
            (Method::GetAddressInformation, &at_tip, &account, without(&account, "/balance")),
            (Method::GetAddressInformation, &at_tip, &account, moved(&account)),
            (Method::RunGet, &at_tip, &ran, without(&ran, "/stack")),
            (Method::RunGet, &at_tip, &ran, without(&ran, "/exit_code")),
            (Method::RunGet, &at_tip, &ran, moved(&ran)),
            (Method::GetTransactions, &page, &rows, json!([])),
            (Method::GetTransactions, &page, &rows, others),
            (Method::EstimateFee, &json!({}), &fees, without(&fees, "/source_fees/gas_fee")),
        ] {
            let answering = async |result: &Value| {
                let answer = json!({"ok": true, "result": result}).to_string();
                LoopbackHttp::start(move |_| ("200 OK", answer.clone())).await.unwrap()
            };
            let (first, second) = (answering(&wrong).await, answering(right).await);
            let node = node(&[&first, &second]);
            for _ in 0..2 {
                assert_eq!(node.call(method, params.clone()).await.unwrap(), *right, "{method}");
            }
            let asked = (first.requests().len(), second.requests().len());
            assert_eq!(asked, (1, 2), "{method}: the first loses its place, after {wrong}");
        }
    }

    #[tokio::test]
    async fn no_refusal_says_that_a_payment_failed_and_the_log_gets_its_text() {
        const KEY: &str = "0707070707070707070707070707070707070707070707070707070707070707";
        let refused = |error: String| json!({"ok": false, "error": error, "code": 500});
        let codes = ["exitcode=33", "exitcode=133", "exit code 133", "exitcode=36", "exitcode=136"];
        let mut answers: Vec<(&'static str, Value, &str)> = codes
            .into_iter()
            .map(|code| ("500 Internal Server Error", refused(wallet_rejection(code)), code))
            .collect();
        answers.push(("200 OK", refused(wallet_rejection(codes[0])), codes[0]));
        let duplicate = "duplicate message";
        answers.push((answers[0].0, refused(String::from(duplicate)), duplicate));
        answers.push(("503 Service Unavailable", json!("Service Unavailable"), "503"));
        for (status, answer, expected) in answers {
            let clock = Arc::new(FakeClock::default());
            let server = serving_sends(TIP, clock.now_secs().unwrap(), (status, answer)).await;
            let adapter = adapter_over(&[&server], clock);
            let key = ENTRY.import_key(KEY, None).unwrap().material;
            let address = ENTRY.address(&key, Some(ScriptKind::TonV5r1)).unwrap();
            let mut watched = WatchedAddressBuilder::new(1, CHAIN, &address).build();
            watched.pubkey = Some(Ed25519Key::try_from(&key).unwrap().public_bytes());
            adapter.set_watch_set(&[watched]).await.unwrap();
            let recipient = wallet_address(&[8; 32], Version::V5r1);
            let amount = Amount::from_base_units(1_000);
            let request =
                TxRequestBuilder::new(1, &recipient, AssetId::Native(CHAIN), amount).build();
            let tx = adapter.build_tx(&request).await.unwrap();
            let signed = adapter.sign_tx(&tx, &[key]).unwrap();
            let error = adapter.broadcast(&signed).await.unwrap_err();
            assert!(matches!(error, ChainError::Unresolved { .. }), "{expected}: {error:?}");
            assert!(format!("{error:?}").contains(expected), "{expected}: {error:?}");
            adapter.build_tx(&request).await.expect_err("the payment can still land");
        }
    }

    #[tokio::test]
    async fn bug_a_node_stuck_on_an_old_block_does_not_stop_sends_a_current_one_can_serve() {
        const PUBKEY: [u8; 32] = [7; 32];
        let clock = Arc::new(FakeClock::default());
        let now_unix_secs = clock.now_secs().unwrap();
        let stuck = serving(TIP - 50, now_unix_secs).await;
        let current = serving(TIP, now_unix_secs).await;
        let adapter = adapter_over(&[&stuck, &current], clock);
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
