use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{EndpointLabel, FailureKind, Transport};
use jelly_net::{Endpoint, HttpEndpoint, HttpRequest, NetError, Outcome, Pool, Standing};
use parking_lot::RwLock;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::sleep;

use crate::config::CHAIN;
use crate::error::ZcashError;
use crate::route::Route;
use crate::status::Status;

const READ: &str = "Zcash read";
const BROADCAST: &str = "Zcash broadcast";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
// Zelcore's public Blockbook returns HTTP 429 after about forty reads half a second apart,
// and keeps up with about thirty a minute.
const READ_SPACING: Duration = Duration::from_secs(2);

#[async_trait]
pub trait ZcashNode: Send + Sync + fmt::Debug {
    /// Fails when the response holds an `error` key.
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError>;
    /// One attempt, never repeated.
    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError>;
    /// Has the next [`Route::Status`] pass over an endpoint without this block while another
    /// one has it.
    fn expect_height(&self, _height: u32) {}
}

/// The chain the last status and block hash named. Every other read goes to an endpoint that has
/// its newest block, so an endpoint that is behind can't hide a transaction the pass should see.
#[derive(Debug, Default)]
struct View {
    expected_height: u32,
    height: u32,
    hash: Option<String>,
    endpoints: BTreeSet<EndpointLabel>,
}

#[derive(Debug)]
pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    // Serializes calls so the pause in `get` spaces reads. A broadcast takes it without the
    // pause, and identity checks run outside it.
    gate: Mutex<()>,
    view: RwLock<View>,
}

/// Counts as turned away unread, so the pool offers a broadcast to the next endpoint.
#[derive(Debug, thiserror::Error)]
#[error("the endpoint does not have the chain this request needs")]
struct Behind;

fn behind(endpoint: &HttpEndpoint) -> NetError {
    NetError::endpoint(endpoint.label(), FailureKind::RateLimited, Behind)
}

impl PooledNode {
    pub(crate) fn new(pool: Arc<Pool<HttpEndpoint>>) -> Result<Self, ZcashError> {
        if pool.chain() != CHAIN
            || pool.endpoints().is_empty()
            || pool.endpoints().iter().any(|endpoint| endpoint.transport() != Transport::Blockbook)
        {
            return Err(ZcashError::Invalid("Configure a Zcash mainnet Blockbook endpoint."));
        }
        Ok(Self { pool, gate: Mutex::new(()), view: RwLock::default() })
    }

    fn standing(&self, endpoint: &Endpoint) -> Standing {
        if self.view.read().endpoints.contains(endpoint.label()) {
            Standing::Preferred
        } else {
            Standing::Fallback
        }
    }

    /// Falls back to the best status when no endpoint has the expected block, and leaves it to
    /// the caller to judge.
    async fn status(&self) -> Result<Value, ZcashError> {
        let expected_height = self.view.read().expected_height;
        let best: RwLock<Option<(Option<u32>, EndpointLabel, Value)>> = RwLock::default();
        let standing = |endpoint: &Endpoint| self.standing(endpoint);
        let answered = self
            .pool
            .call_ranked(READ, classify, standing, async |endpoint: Arc<HttpEndpoint>| {
                let document = read(&endpoint, Route::Status, REQUEST_TIMEOUT).await?;
                let height = Status::read(&document).ok().map(|status| status.height);
                let mut best = best.write();
                if best.as_ref().is_none_or(|(known, ..)| *known <= height) {
                    *best = Some((height, endpoint.label().clone(), document));
                }
                if height.is_none_or(|height| height < expected_height) {
                    return Err(behind(&endpoint));
                }
                Ok(())
            })
            .await;
        let Some((height, label, document)) = best.into_inner() else {
            return Err(answered.map_or_else(ZcashError::from, |()| ZcashError::Protocol));
        };
        if let Some(height) = height {
            *self.view.write() = View {
                expected_height: expected_height.max(height),
                height,
                hash: None,
                endpoints: BTreeSet::from([label]),
            };
        }
        Ok(document)
    }

    async fn read_in_view(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let standing = |endpoint: &Endpoint| self.standing(endpoint);
        let (label, value) = self
            .pool
            .call_ranked(READ, classify, standing, async |endpoint: Arc<HttpEndpoint>| {
                self.require_view(&endpoint).await?;
                let value = read(&endpoint, route, REQUEST_TIMEOUT).await?;
                // Blockbook names no hash for a block it doesn't have.
                if matches!(route, Route::BlockHash(_)) && hash_of(&value) == Some("") {
                    return Err(behind(&endpoint));
                }
                Ok((endpoint.label().clone(), value))
            })
            .await?;
        if let Route::BlockHash(height) = route {
            let mut view = self.view.write();
            if view.hash.is_none() && view.height == height {
                view.hash = hash_of(&value).map(str::to_owned);
                view.endpoints = BTreeSet::from([label]);
            }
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
        let answer = read(endpoint, Route::BlockHash(height), REQUEST_TIMEOUT).await?;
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

fn classify(error: &NetError) -> Outcome {
    if error.source_of::<Behind>().is_some() { Outcome::Skip } else { Outcome::Rotate }
}

pub(crate) async fn read(
    endpoint: &HttpEndpoint,
    route: Route<'_>,
    timeout: Duration,
) -> Result<Value, NetError> {
    let (path, query) = route.path_and_query();
    fetch(endpoint, &path, &query, HttpRequest::get(timeout)).await
}

async fn fetch(
    endpoint: &HttpEndpoint,
    path: &str,
    query: &str,
    request: HttpRequest<'_>,
) -> Result<Value, NetError> {
    let body = endpoint.send_query(path, query, request).await?.into_body()?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| NetError::protocol(endpoint.label(), "invalid Zcash response"))?;
    if value.get("error").is_some() {
        return Err(NetError::protocol(endpoint.label(), "Zcash request refused"));
    }
    Ok(value)
}

#[async_trait]
impl ZcashNode for PooledNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let _guard = self.gate.lock().await;
        sleep(READ_SPACING).await;
        if matches!(route, Route::Status) {
            self.status().await
        } else {
            self.read_in_view(route).await
        }
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        let _guard = self.gate.lock().await;
        let response = self
            .pool
            .broadcast_once(BROADCAST, classify, async |endpoint: Arc<HttpEndpoint>| {
                // An endpoint stuck on an old block would keep the payment from every other node.
                self.require_view(&endpoint).await.map_err(|_| behind(&endpoint))?;
                let request =
                    HttpRequest::post_bytes("text/plain", raw_hex.as_bytes(), REQUEST_TIMEOUT);
                fetch(&endpoint, "api/v2/sendtx/", "", request).await
            })
            .await?;
        response
            .get("result")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(ZcashError::Protocol)
    }

    fn expect_height(&self, height: u32) {
        self.view.write().expected_height = height;
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        Amount, AssetId, ChainAdapter as _, Clock as _, SystemClock,
        test_util::{
            FakeEventSink, MemoryCursorStore, MemoryPinStore, TxRequestBuilder,
            WatchedAddressBuilder,
        },
    };
    use jelly_net::{
        HttpClient, HttpConnector, NetRuntime, Network, NoIdentity, PacerPolicy,
        test_util::LoopbackHttp,
    };
    use serde_json::json;
    use zcash_primitives::transaction::Transaction;
    use zcash_protocol::consensus::BranchId;

    use super::*;
    use crate::adapter::ZcashAdapter;
    use crate::client::ZcashClient;
    use crate::config::branch_at;
    use crate::entry::{ENTRY, SPEC};
    use crate::fixtures::RECIPIENT;
    use crate::identity::ZcashIdentity;

    const HEIGHT: u32 = 3_514_158;

    fn node_over(servers: &[&LoopbackHttp]) -> Arc<PooledNode> {
        let connector = HttpConnector::new(HttpClient::new(None).unwrap(), Arc::new(NoIdentity));
        let endpoints = servers
            .iter()
            .map(|server| Endpoint::parse(CHAIN, Transport::Blockbook, server.url()).unwrap())
            .collect();
        let runtime = NetRuntime::with_pacing(Arc::new(SystemClock), PacerPolicy::UNTHROTTLED);
        let pool = runtime.pool(CHAIN, Transport::Blockbook, Arc::new(connector), endpoints);
        Arc::new(PooledNode::new(Arc::new(pool)).unwrap())
    }

    fn block_hash(height: u32) -> String {
        format!("{height:064x}")
    }

    /// Has indexed up to `height` from a backend at `backend_height`. The block at `HEIGHT` was
    /// mined just now, and each one before it 75 seconds earlier.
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
                    "time":now_unix_secs - 75 * i64::from(HEIGHT - asked)}),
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
        let node = Arc::new(PooledNode::new(pool).unwrap());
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
        assert!(quote.fee.base_units() >= 10_000);
        assert!(quote.max_amount.is_some());
    }

    #[tokio::test]
    async fn bug_a_server_still_synchronizing_is_passed_over_for_a_synchronized_one() {
        let synchronizing = blockbook(HEIGHT - 5_000, HEIGHT).await;
        let synchronized = blockbook(HEIGHT, HEIGHT).await;
        let tip = ZcashClient::new(node_over(&[&synchronizing, &synchronized])).tip().await;
        assert!(
            tip.as_ref().is_ok_and(|tip| tip.height == HEIGHT),
            "expected the synchronized server to report the tip, but it was asked {} time(s): \
             {tip:?}",
            synchronized.requests().len()
        );
    }

    #[tokio::test]
    async fn bug_a_server_stuck_on_an_old_block_does_not_stop_sends_a_current_one_can_serve() {
        // Blockbook reports itself in sync with a stuck backend, however old the newest block is.
        let stuck = blockbook(HEIGHT - 96, HEIGHT - 96).await;
        let current = blockbook(HEIGHT, HEIGHT).await;
        let client = ZcashClient::new(node_over(&[&stuck, &current]));
        let mut tips = Vec::new();
        for _ in 0..2 {
            tips.push(client.signing_tip(&SystemClock).await);
        }
        assert!(
            tips.iter().any(Result::is_ok),
            "expected the up-to-date server to give a send its tip, but in two tries it was asked \
             {} time(s): {tips:?}",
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
    async fn bug_the_document_of_a_transaction_as_large_as_a_block_allows_is_read() {
        // Blockbook repeats every input beside the transaction's hex. Its document of mainnet
        // transaction c860a7e881d9291ab464fc52ec9213f69d071cc1cc540ea84fd05679b5bae6ed, which has
        // 13,538 inputs in 1,996,848 bytes, is this long.
        const DOCUMENT_BYTES: usize = 9_749_794;
        let document = json!({"hex":"0".repeat(DOCUMENT_BYTES)}).to_string();
        let server = LoopbackHttp::start(move |_| ("200 OK", document.clone())).await.unwrap();
        let read = node_over(&[&server]).get(Route::Tx(&"ab".repeat(32))).await;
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
        assert_eq!(client.tip().await.unwrap().height, HEIGHT);
        drop(current);
        node.get(Route::History { address: RECIPIENT, page: 1 }).await.unwrap_err();
        let refused = node.broadcast("00").await.unwrap_err();
        assert!(refused.is_unsent(), "{refused:?}");
        let requests = behind.requests();
        assert!(!requests.is_empty());
        for request in requests {
            assert_eq!(request.path(), format!("/api/v2/block-index/{HEIGHT}"));
        }
    }
}
