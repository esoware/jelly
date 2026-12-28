use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel};
use jelly_net::{
    BestAnswer, Endpoint, HttpEndpoint, HttpRequest, NetError, Outcome, Pool, Standing,
};
use parking_lot::RwLock;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::sleep;

use crate::client::is_readable;
use crate::error::ZcashError;
use crate::route::Route;
use crate::status::Status;

const READ: &str = "Zcash read";
const BROADCAST: &str = "Zcash broadcast";
const MAX_REFUSAL_CHARS: usize = 300;
// Zelcore's public Blockbook returns HTTP 429 after about forty reads half a second apart,
// and keeps up with about thirty a minute.
pub(crate) const READ_SPACING: Duration = Duration::from_secs(2);

#[async_trait]
pub trait ZcashNode: Send + Sync + fmt::Debug {
    /// Fails with [`NetError::Rpc`] when the response holds an `error` key.
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError>;
    /// One attempt, never repeated. The node's refusal is a [`NetError::Rpc`] with its code.
    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError>;
    /// For a payment that may be in a mempool already. An endpoint that has it refuses it, and then
    /// the next one is offered it too.
    async fn rebroadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.broadcast(raw_hex).await
    }
    /// Each [`Route::Status`] prefers an endpoint that has this block.
    fn expect_height(&self, _height: u32) {}
    fn endpoint_count(&self) -> usize {
        1
    }
}

/// Every read goes to an endpoint that has this block, so one that is behind can't hide a
/// transaction the pass should see.
#[derive(Debug, Default)]
struct View {
    expected_height: u32,
    /// The newest status. Its block replaces the one below once its hash is read, so a quote
    /// leaves a pass its view until then.
    reported: Option<(u32, EndpointLabel)>,
    height: u32,
    hash: Option<String>,
    endpoints: BTreeSet<EndpointLabel>,
}

#[derive(Debug)]
pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    clock: Arc<dyn Clock>,
    spacing: Duration,
    /// When the next read may go out. A broadcast doesn't wait for it, and identity checks run
    /// outside it.
    gate: Mutex<Option<Deadline>>,
    view: RwLock<View>,
}

fn behind(endpoint: &HttpEndpoint) -> NetError {
    NetError::passed_over(endpoint.label(), "it does not have the chain this request needs")
}

const fn rotate(_error: &NetError) -> Outcome {
    Outcome::Rotate
}

const fn classify_broadcast(error: &NetError) -> Outcome {
    if matches!(error, NetError::Rpc { .. }) { Outcome::Accept } else { Outcome::Rotate }
}

const fn classify_rebroadcast(error: &NetError) -> Outcome {
    if matches!(error, NetError::Rpc { .. }) { Outcome::Skip } else { Outcome::Rotate }
}

fn submitted_txid(response: &Value) -> Result<String, ZcashError> {
    response.get("result").and_then(Value::as_str).map(str::to_owned).ok_or(ZcashError::Protocol)
}

impl PooledNode {
    pub(crate) fn new(
        pool: Arc<Pool<HttpEndpoint>>,
        clock: Arc<dyn Clock>,
        spacing: Duration,
    ) -> Self {
        Self { pool, clock, spacing, gate: Mutex::default(), view: RwLock::default() }
    }

    fn standing(&self, endpoint: &Endpoint) -> Standing {
        if self.view.read().endpoints.contains(endpoint.label()) {
            Standing::Preferred
        } else {
            Standing::Fallback
        }
    }

    async fn submit(&self, endpoint: &HttpEndpoint, raw_hex: &str) -> Result<Value, NetError> {
        // An endpoint stuck on an old block would keep the payment from every other node.
        self.require_view(endpoint).await.map_err(|_| behind(endpoint))?;
        let request = HttpRequest::post_bytes("text/plain", raw_hex.as_bytes());
        fetch(endpoint, "api/v2/sendtx/", "", request).await
    }

    /// Falls back to the best status below the expected height, which the caller judges.
    async fn status(&self) -> Result<Value, ZcashError> {
        let expected_height = self.view.read().expected_height;
        let best = BestAnswer::default();
        let standing = |endpoint: &Endpoint| self.standing(endpoint);
        let answered = self
            .pool
            .call_ranked(READ, rotate, standing, async |endpoint: Arc<HttpEndpoint>| {
                let document = read(&endpoint, Route::Status, None).await?;
                let height = Status::read(&document).ok().map(|status| status.height);
                let answer = (height, endpoint.label().clone(), document);
                if height.is_some_and(|height| height >= expected_height) {
                    return Ok(answer);
                }
                let rank = height.map_or(0, u64::from);
                Err(best.set_aside(endpoint.label(), rank, answer))
            })
            .await;
        let (height, label, document) = best.settle(answered)?;
        if let Some(height) = height {
            self.view.write().reported = Some((height, label));
        }
        Ok(document)
    }

    async fn read_in_view(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let reported = self
            .view
            .read()
            .reported
            .clone()
            .filter(|(height, _)| matches!(route, Route::Block(asked) if asked == *height));
        let standing = |endpoint: &Endpoint| match &reported {
            Some((_, label)) if label == endpoint.label() => Standing::Preferred,
            Some(_) => Standing::Fallback,
            None => self.standing(endpoint),
        };
        let (label, value) = self
            .pool
            .call_ranked(READ, rotate, standing, async |endpoint: Arc<HttpEndpoint>| {
                match &reported {
                    Some((height, label)) => {
                        if label != endpoint.label() {
                            require_block(&endpoint, *height).await?;
                        }
                    }
                    None => self.require_view(&endpoint).await?,
                }
                let value = read(&endpoint, route, None).await?;
                if matches!(route, Route::BlockHash(_)) && is_missing(&value) {
                    return Err(behind(&endpoint));
                }
                if !is_readable(route, &value) {
                    return Err(NetError::protocol(endpoint.label(), "unusable Zcash answer"));
                }
                Ok((endpoint.label().clone(), value))
            })
            .await?;
        if let Some((height, _)) = reported {
            let mut view = self.view.write();
            *view = View {
                expected_height: view.expected_height.max(height),
                reported: None,
                height,
                hash: block_hash_of(&value).map(str::to_owned),
                endpoints: BTreeSet::from([label]),
            };
        }
        Ok(value)
    }

    async fn require_view(&self, endpoint: &HttpEndpoint) -> Result<(), NetError> {
        let (height, hash) = {
            let view = self.view.read();
            match &view.hash {
                Some(hash) if !view.endpoints.contains(endpoint.label()) => {
                    (view.height, hash.clone())
                }
                _ => return Ok(()),
            }
        };
        let answer = read(endpoint, Route::BlockHash(height), None).await?;
        if hash_of(&answer) != Some(hash.as_str()) {
            return Err(behind(endpoint));
        }
        self.view.write().endpoints.insert(endpoint.label().clone());
        Ok(())
    }
}

fn hash_of(answer: &Value) -> Option<&str> {
    answer.get("blockHash").and_then(Value::as_str)
}

pub(crate) fn block_hash_of(block: &Value) -> Option<&str> {
    block.get("hash").and_then(Value::as_str)
}

/// Blockbook names no hash for a block it doesn't have.
fn is_missing(answer: &Value) -> bool {
    hash_of(answer) == Some("")
}

async fn require_block(endpoint: &HttpEndpoint, height: u32) -> Result<(), NetError> {
    let answer = read(endpoint, Route::BlockHash(height), None).await?;
    if is_missing(&answer) { Err(behind(endpoint)) } else { Ok(()) }
}

pub(crate) async fn read(
    endpoint: &HttpEndpoint,
    route: Route<'_>,
    timeout: Option<Duration>,
) -> Result<Value, NetError> {
    let (path, query) = route.path_and_query();
    fetch(endpoint, &path, &query, HttpRequest::get().with_timeout(timeout)).await
}

async fn fetch(
    endpoint: &HttpEndpoint,
    path: &str,
    query: &str,
    request: HttpRequest<'_>,
) -> Result<Value, NetError> {
    let (status, body) = endpoint.send_query(path, query, request).await?.into_answer()?;
    let value: Option<Value> = serde_json::from_str(&body).ok();
    if let Some(error) = value.as_ref().and_then(|value| value.get("error")) {
        return Err(refusal(endpoint.label(), error));
    }
    if !(200..300).contains(&status) {
        return Err(NetError::Status { endpoint: endpoint.label().clone(), status });
    }
    value.ok_or_else(|| NetError::protocol(endpoint.label(), "invalid Zcash response"))
}

/// Blockbook writes the error of the node behind it as `<code>: <message>`, in a string or under
/// `message`.
fn refusal(label: &EndpointLabel, error: &Value) -> NetError {
    let text = error.as_str().or_else(|| error.get("message")?.as_str()).unwrap_or_default();
    let coded = text
        .split_once(':')
        .and_then(|(code, message)| Some((code.trim().parse().ok()?, message.trim())));
    let (code, message) = coded.unwrap_or((0, text));
    let message = message.chars().take(MAX_REFUSAL_CHARS).collect();
    NetError::Rpc { endpoint: label.clone(), code, message }
}

#[async_trait]
impl ZcashNode for PooledNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let mut next_read = self.gate.lock().await;
        if let Some(due) = *next_read {
            sleep(due.remaining(self.clock.as_ref())).await;
        }
        // Set before the read too, which can be dropped.
        *next_read = Some(self.clock.deadline_in(self.spacing));
        let answer = if matches!(route, Route::Status) {
            self.status().await
        } else {
            self.read_in_view(route).await
        };
        *next_read = Some(self.clock.deadline_in(self.spacing));
        answer
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        let _guard = self.gate.lock().await;
        let response = self
            .pool
            .broadcast_once(BROADCAST, classify_broadcast, async |endpoint: Arc<HttpEndpoint>| {
                self.submit(&endpoint, raw_hex).await
            })
            .await?;
        submitted_txid(&response)
    }

    async fn rebroadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        let _guard = self.gate.lock().await;
        let response = self
            .pool
            .call(BROADCAST, classify_rebroadcast, async |endpoint: Arc<HttpEndpoint>| {
                self.submit(&endpoint, raw_hex).await
            })
            .await?;
        submitted_txid(&response)
    }

    fn expect_height(&self, height: u32) {
        self.view.write().expected_height = height;
    }

    fn endpoint_count(&self) -> usize {
        self.pool.endpoints().len()
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        Amount, AssetId, ChainAdapter as _, FailureKind, SystemClock, Transport,
        test_util::{
            FakeClock, FakeEventSink, MemoryCursorStore, MemoryPinStore, TxRequestBuilder,
            WatchedAddressBuilder,
        },
    };
    use jelly_net::{
        HttpConnector, Network,
        test_util::{LoopbackHttp, http_pool},
    };
    use serde_json::json;
    use tokio::time::timeout;
    use zcash_primitives::transaction::Transaction;
    use zcash_protocol::consensus::BranchId;

    use super::*;
    use crate::adapter::ZcashAdapter;
    use crate::client::ZcashClient;
    use crate::config::{CHAIN, branch_at};
    use crate::entry::{ENTRY, SPEC};
    use crate::fixtures::RECIPIENT;
    use crate::identity::ZcashIdentity;

    const HEIGHT: u32 = 3_700_000;
    /// Another mainnet address.
    const OTHER: &str = "t1ZAPbnC8oC2eF6d4cJA4qxojkR9C44eB2y";

    fn node_over(servers: &[&LoopbackHttp]) -> Arc<PooledNode> {
        let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
        let pool = http_pool(CHAIN, Transport::Blockbook, Arc::new(SystemClock), &urls);
        Arc::new(PooledNode::new(pool, Arc::new(SystemClock), Duration::ZERO))
    }

    fn block_hash(height: u32) -> String {
        format!("{height:064x}")
    }

    async fn blockbook(height: u32, backend_height: u32) -> LoopbackHttp {
        let now_unix_secs = SystemClock.now_secs().unwrap();
        let branch = format!("{:08x}", u32::from(branch_at(backend_height + 1)));
        LoopbackHttp::start(move |request| {
            let (route, last) = request.path().rsplit_once('/').unwrap();
            let held = last.parse().ok().filter(|asked: &u32| *asked <= height);
            let answer = match (route, held) {
                ("/api", _) => json!({
                    "blockbook":{"coin":"Zcash","bestHeight":height,"initialSync":false,
                        "inSync":height == backend_height,"inSyncMempool":true},
                    "backend":{"chain":"main","blocks":backend_height,
                        "consensus":{"nextblock":branch}}}),
                ("/api/v2/block-index", Some(asked)) => json!({"blockHash":block_hash(asked)}),
                // Blockbook answers a height above its own with HTTP 200 and no error.
                ("/api/v2/block-index", None) => json!({"blockHash":""}),
                ("/api/v2/block", Some(asked)) => json!({"hash":block_hash(asked),
                    "time":now_unix_secs - 25 * i64::from(HEIGHT - asked)}),
                _ => json!({"error":"Block not found"}),
            };
            ("200 OK", answer.to_string())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "Reads the public Zcash mainnet endpoints without signing or broadcasting."]
    async fn mainnet_identity_raw_transactions_history_and_quote() {
        let network =
            Network::start(Arc::new(SystemClock), Arc::new(MemoryPinStore::new()), None, &[ENTRY])
                .unwrap();
        let connector = HttpConnector::new(network.http(), Arc::new(ZcashIdentity));
        let pool = network.primary_pool(&SPEC, connector).unwrap();
        let node = Arc::new(PooledNode::new(pool, Arc::new(SystemClock), READ_SPACING));
        let txid = "52c4eb4e838492bc2b34e1cd5d07ffc0328722934e7d4f1002d47d0fe73e54bb";
        let document = node.get(Route::Tx(txid)).await.unwrap();
        let raw = hex::decode(document["hex"].as_str().unwrap()).unwrap();
        let tx = Transaction::read(raw.as_slice(), BranchId::Sprout).unwrap();
        assert_eq!(tx.txid().to_string(), txid);
        let address = "t1ZAPbnC8oC2eF6d4cJA4qxojkR9C44eB2y";
        let adapter =
            ZcashAdapter::new(node, Arc::new(MemoryCursorStore::new()), Arc::new(SystemClock));
        adapter
            .set_watch_set(&[WatchedAddressBuilder::new(1, CHAIN, address).build()])
            .await
            .unwrap();
        let sink = FakeEventSink::new();
        let mut is_complete = false;
        for _ in 0..4 {
            let deadline = SystemClock.deadline_in(Duration::from_secs(120));
            if adapter.sync(deadline, &sink).await.unwrap().is_history_complete {
                is_complete = true;
                break;
            }
            sleep(Duration::from_secs(30)).await;
        }
        assert!(is_complete);
        assert!(sink.len() > 1);
        let request = TxRequestBuilder::new(1, RECIPIENT, AssetId::Native(CHAIN), Amount::ZERO)
            .send_max()
            .build();
        let quote = adapter.quote_fee(&request).await.unwrap();
        assert!(quote.fee.base_units() >= 2_000);
        assert!(quote.max_amount.is_some());
    }

    #[tokio::test]
    async fn a_payment_offered_again_goes_on_to_the_next_server_when_one_already_has_it() {
        let taking = async |answer: Value| {
            LoopbackHttp::start(move |request| {
                let answer = if request.path().ends_with("sendtx/") {
                    answer.clone()
                } else {
                    json!({"blockHash":""})
                };
                ("200 OK", answer.to_string())
            })
            .await
            .unwrap()
        };
        let has_it = taking(json!({"error":"-27: transaction already in mempool"})).await;
        let lacks_it = taking(json!({"result":"aa"})).await;
        let submissions = |server: &LoopbackHttp| {
            server.requests().iter().filter(|request| request.path().ends_with("sendtx/")).count()
        };
        let node = node_over(&[&has_it, &lacks_it]);
        node.broadcast("00").await.unwrap_err();
        assert_eq!((submissions(&has_it), submissions(&lacks_it)), (1, 0), "one attempt");
        assert_eq!(node.rebroadcast("00").await.unwrap(), "aa");
        assert_eq!((submissions(&has_it), submissions(&lacks_it)), (2, 1));
    }

    #[tokio::test]
    async fn a_read_waits_only_for_what_is_left_of_the_spacing() {
        let server = blockbook(HEIGHT, HEIGHT).await;
        let clock = Arc::new(FakeClock::default());
        let shared: Arc<dyn Clock> = Arc::<FakeClock>::clone(&clock);
        let pool = http_pool(CHAIN, Transport::Blockbook, Arc::clone(&shared), &[server.url()]);
        let node = PooledNode::new(pool, shared, Duration::from_secs(3_600));
        let read_within = async |limit| timeout(limit, node.get(Route::Status)).await;
        let answered = Duration::from_secs(30);
        read_within(answered).await.expect("an idle endpoint is asked at once").unwrap();
        let too_soon = read_within(Duration::from_millis(200)).await;
        too_soon.expect_err("the next read is an hour away");
        clock.advance(Duration::from_secs(3_600));
        read_within(answered).await.expect("the hour is over").unwrap();
    }

    #[tokio::test]
    async fn bug_an_answer_that_cannot_be_used_goes_to_the_next_endpoint() {
        const TXID: &str = "52c4eb4e838492bc2b34e1cd5d07ffc0328722934e7d4f1002d47d0fe73e54bb";
        let page = json!({"page":1,"totalPages":1,"address":RECIPIENT,"balance":"5",
            "unconfirmedBalance":"0","txs":0,"unconfirmedTxs":0});
        let with = |field: &str, value: Value| {
            let mut page = page.clone();
            page[field] = value;
            page
        };
        let history = Route::History { address: RECIPIENT, page: 1 };
        let whole = Route::HistoryTxs { address: RECIPIENT, page: 1 };
        let coins = json!([{"txid":TXID,"vout":0,"value":"5","confirmations":1}]);
        let tx = json!({"txid":TXID,"hex":"00","confirmations":0});
        for (route, right, wrong) in [
            (history, page.clone(), with("balance", Value::Null)),
            (history, page.clone(), with("txs", json!(3))),
            (history, page.clone(), with("address", json!(OTHER))),
            (whole, json!({"transactions":[]}), json!({"transactions":"none"})),
            (Route::Unspent(RECIPIENT), coins, json!([{"txid":TXID}])),
            (Route::Tx(TXID), tx.clone(), json!({"txid":TXID,"confirmations":0})),
            (Route::Tx(TXID), tx, json!({"txid":"00","hex":"00","confirmations":0})),
        ] {
            let answering = async |answer: &Value| {
                let answer = answer.to_string();
                LoopbackHttp::start(move |_| ("200 OK", answer.clone())).await.unwrap()
            };
            let (first, second) = (answering(&wrong).await, answering(&right).await);
            let node = node_over(&[&first, &second]);
            for _ in 0..2 {
                assert_eq!(node.get(route).await.unwrap(), right, "{route:?}, after {wrong}");
            }
            let asked = (first.requests().len(), second.requests().len());
            assert_eq!(asked, (1, 2), "{route:?}: the first loses its place");
        }
    }

    #[tokio::test]
    async fn bug_a_server_still_synchronizing_is_passed_over_for_a_synchronized_one() {
        let synchronizing = blockbook(HEIGHT - 5_000, HEIGHT).await;
        let synchronized = blockbook(HEIGHT, HEIGHT).await;
        let tip =
            ZcashClient::new(node_over(&[&synchronizing, &synchronized])).tip(&SystemClock).await;
        assert!(
            tip.as_ref().is_ok_and(|tip| tip.height == HEIGHT),
            "expected the synchronized server to report the tip, but it was asked {} time(s): \
             {tip:?}",
            synchronized.requests().len()
        );
    }

    #[tokio::test]
    async fn bug_a_sync_reads_at_the_newest_block_when_a_server_is_stuck_on_an_old_one() {
        let stuck = blockbook(HEIGHT - 288, HEIGHT - 288).await;
        let older = blockbook(HEIGHT - 9_000, HEIGHT - 9_000).await;
        let current = blockbook(HEIGHT, HEIGHT).await;
        // With no current server, or a clock that calls every block old, the newest one serves.
        for (servers, late_secs, expected) in [
            (&[&stuck, &current][..], 0, HEIGHT),
            (&[&older, &stuck], 0, HEIGHT - 288),
            (&[&stuck], 0, HEIGHT - 288),
            (&[&stuck, &current], 86_400, HEIGHT),
        ] {
            let now_unix_secs = SystemClock.now_secs().unwrap() + late_secs;
            let clock = FakeClock::new(u64::try_from(now_unix_secs).unwrap() * 1_000);
            let client = ZcashClient::new(node_over(servers));
            for _ in 0..2 {
                let tip = client.tip(&clock).await;
                assert!(tip.as_ref().is_ok_and(|tip| tip.height == expected), "{tip:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_height_no_server_has_a_block_for_leaves_a_sync_at_the_block_it_found() {
        let stuck = blockbook(HEIGHT - 288, HEIGHT - 288).await;
        let boastful = LoopbackHttp::start(|request| {
            let answer = if request.path() == "/api/v2" {
                json!({"blockbook":{"coin":"Zcash","bestHeight":4_000_000_000u32,"inSync":true,
                    "initialSync":false,"inSyncMempool":true},
                    "backend":{"chain":"main","blocks":4_000_000_000u32}})
            } else {
                json!({"blockHash":""})
            };
            ("200 OK", answer.to_string())
        })
        .await
        .unwrap();
        let client = ZcashClient::new(node_over(&[&stuck, &boastful]));
        for _ in 0..2 {
            let tip = client.tip(&SystemClock).await;
            assert!(tip.as_ref().is_ok_and(|tip| tip.height == HEIGHT - 288), "{tip:?}");
        }
    }

    #[tokio::test]
    async fn bug_a_server_stuck_on_an_old_block_does_not_stop_sends_a_current_one_can_serve() {
        // Blockbook reports itself in sync with a stuck backend, however old the newest block is.
        let stuck = blockbook(HEIGHT - 288, HEIGHT - 288).await;
        let current = blockbook(HEIGHT, HEIGHT).await;
        let client = ZcashClient::new(node_over(&[&stuck, &current]));
        let tip = client.signing_tip(&SystemClock).await;
        assert!(
            tip.as_ref().is_ok_and(|tip| tip.height == HEIGHT),
            "expected the first try to get its tip from the up-to-date server, but it was asked \
             {} time(s): {tip:?}",
            current.requests().len()
        );
    }

    #[tokio::test]
    async fn bug_a_server_without_the_block_asked_for_is_passed_over_for_one_that_has_it() {
        let behind = blockbook(HEIGHT - 1, HEIGHT - 1).await;
        let current = blockbook(HEIGHT, HEIGHT).await;
        let client = ZcashClient::new(node_over(&[&behind, &current]));
        let hash = client.block_hash(HEIGHT).await;
        assert!(
            hash.as_ref().is_ok_and(|hash| *hash == block_hash(HEIGHT)),
            "expected the server that has the block to name its hash, but it was asked {} \
             time(s): {hash:?}",
            current.requests().len()
        );
    }

    #[tokio::test]
    async fn a_refused_payment_keeps_the_nodes_code_and_costs_the_endpoint_nothing() {
        for (body, expected) in [
            (r#"{"error":"-25: failed to validate tx"}"#, -25),
            (r#"{"error":{"message":"-22: TX decode failed"}}"#, -22),
            (r#"{"error":"Missing tx blob"}"#, 0),
        ] {
            let server = LoopbackHttp::start(move |_| ("400 Bad Request", String::from(body)))
                .await
                .unwrap();
            let node = node_over(&[&server]);
            let refused = node.broadcast("00").await.unwrap_err();
            assert!(
                matches!(refused, ZcashError::Net(NetError::Rpc { code, .. }) if code == expected),
                "{body}: {refused:?}"
            );
            node.broadcast("00").await.unwrap_err();
            assert_eq!(server.requests().len(), 2, "no cooldown holds up the next request");
        }
    }

    #[tokio::test]
    async fn bug_the_document_of_a_transaction_as_large_as_a_block_allows_is_read() {
        // Blockbook's document of the 1,996,848 bytes of mainnet transaction
        // c860a7e881d9291ab464fc52ec9213f69d071cc1cc540ea84fd05679b5bae6ed.
        const DOCUMENT_BYTES: usize = 9_749_794;
        let txid = "ab".repeat(32);
        let document = json!({"txid":txid,"confirmations":0,"hex":"0".repeat(DOCUMENT_BYTES)});
        let document = document.to_string();
        let server = LoopbackHttp::start(move |_| ("200 OK", document.clone())).await.unwrap();
        let read = node_over(&[&server]).get(Route::Tx(&txid)).await;
        assert!(
            read.is_ok(),
            "expected a transaction the network allows to be read, because a coin it pays can't \
             be spent without it, got {:?}",
            read.err()
        );
    }

    #[tokio::test]
    async fn a_server_missing_the_tip_is_asked_for_no_history_and_offered_no_payment() {
        let current = blockbook(HEIGHT, HEIGHT).await;
        let behind = blockbook(HEIGHT - 1, HEIGHT - 1).await;
        let node = node_over(&[&current, &behind]);
        let client = ZcashClient::new(Arc::<PooledNode>::clone(&node));
        assert_eq!(client.tip(&SystemClock).await.unwrap().height, HEIGHT);
        // A quote looks for a newer tip while a pass is reading at this one.
        node.get(Route::Status).await.unwrap();
        drop(current);
        node.get(Route::History { address: RECIPIENT, page: 1 }).await.unwrap_err();
        let refused = node.broadcast("00").await.unwrap_err();
        assert!(refused.is_unsent(), "{refused:?}");
        let ZcashError::Net(NetError::AllFailed { attempts, .. }) = refused else {
            panic!("unexpected {refused:?}")
        };
        assert!(attempts.iter().any(|attempt| attempt.kind == FailureKind::MissingData));
        let requests = behind.requests();
        assert!(!requests.is_empty());
        for request in requests {
            assert_eq!(request.path(), format!("/api/v2/block-index/{HEIGHT}"));
        }
    }
}
