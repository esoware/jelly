use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_net::{HttpEndpoint, HttpRequest, NetError, Outcome, Pool};
use serde_json::{Value, json};

use crate::config::CHAIN;
use crate::error::XrpError;
use crate::method::Method;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BYTES: usize = 4_000_000;

#[async_trait]
pub trait XrpNode: Send + Sync + fmt::Debug {
    /// Returns the JSON-RPC `result`, with `actNotFound` and `txnNotFound` as `Ok`. An
    /// `account_tx` result always holds a history.
    async fn call(&self, method: Method, params: Value) -> Result<Value, XrpError>;
    /// Submits once.
    async fn broadcast(&self, blob: &str) -> Result<Value, XrpError>;
}

#[derive(Debug)]
pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
}

impl PooledNode {
    pub(crate) fn new(pool: Arc<Pool<HttpEndpoint>>) -> Result<Self, XrpError> {
        if pool.chain() != CHAIN || pool.endpoints().is_empty() {
            return Err(XrpError::Invalid("Configure an XRP mainnet endpoint."));
        }
        Ok(Self { pool })
    }
}

const fn classify(_: &NetError) -> Outcome {
    Outcome::Rotate
}

pub(crate) fn covers_range(result: &Value, first_ledger: u64, last_ledger: u64) -> bool {
    result["validated"] == true
        && result["ledger_index_min"].as_u64().is_some_and(|first| first <= first_ledger)
        && result["ledger_index_max"] == last_ledger
}

pub(crate) async fn request(
    endpoint: &HttpEndpoint,
    method: Method,
    params: &Value,
    timeout: Duration,
) -> Result<Value, NetError> {
    let document = json!({"method": method.as_str(), "params": [params]}).to_string();
    let body = endpoint
        .send("", HttpRequest::post_json(&document, timeout).with_max_bytes(MAX_RESPONSE_BYTES))
        .await?
        .into_body()?;
    let response: Value = serde_json::from_str(&body)
        .map_err(|_| NetError::protocol(endpoint.label(), "invalid XRP response"))?;
    answer(method, params, response).map_err(|detail| NetError::protocol(endpoint.label(), detail))
}

fn answer(method: Method, params: &Value, mut response: Value) -> Result<Value, &'static str> {
    let result = response.get_mut("result").ok_or("missing XRP result")?.take();
    if !result.is_object() {
        return Err("invalid XRP result");
    }
    if let Some(error) = result["error"].as_str()
        && !matches!(error, "actNotFound" | "txnNotFound")
    {
        return Err("XRP request refused");
    }
    // Failing here rotates the pool past a server without the full history. That includes an
    // `actNotFound` answer, since rippled and Clio list a deleted account's history and an
    // empty one for an account that never existed.
    if method == Method::AccountTx {
        let wanted = params["ledger_index_min"].as_u64().zip(params["ledger_index_max"].as_u64());
        if wanted.is_none_or(|(first, last)| !covers_range(&result, first, last)) {
            return Err("incomplete XRP ledger history");
        }
    }
    Ok(result)
}

#[async_trait]
impl XrpNode for PooledNode {
    async fn call(&self, method: Method, params: Value) -> Result<Value, XrpError> {
        Ok(self
            .pool
            .call(method.as_str(), classify, async |endpoint: Arc<HttpEndpoint>| {
                request(&endpoint, method, &params, REQUEST_TIMEOUT).await
            })
            .await?)
    }

    async fn broadcast(&self, blob: &str) -> Result<Value, XrpError> {
        let params = json!({"tx_blob": blob, "fail_hard": false});
        Ok(self
            .pool
            .broadcast_once(
                Method::Submit.as_str(),
                classify,
                async |endpoint: Arc<HttpEndpoint>| {
                    request(&endpoint, Method::Submit, &params, REQUEST_TIMEOUT).await
                },
            )
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        Amount, ChainAdapter as _, Clock, Deadline, FeeSelection, SendAmount, SystemClock,
        Transport, TxRequest,
        test_util::{FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder},
    };
    use jelly_net::{
        Endpoint, HttpClient, HttpConnector, NetRuntime, NoIdentity, PacerPolicy,
        test_util::LoopbackHttp,
    };

    use super::*;
    use crate::adapter::XrpAdapter;
    use crate::client::XrpClient;
    use crate::config::{RIPPLE_EPOCH_UNIX_SECONDS, XRP};

    const DELETED: &str = "rf2c74F1Z2BrvL1dV7WMHYo6Jyaw446Fre";
    const OWNER: &str = "rfxdLwsZnoespnTDDb1Xhvbc8EFNdztaoq";
    const RECIPIENT: &str = "rU893viamSnsfP3zjzM2KPxjqZjXSXK6VF";
    const TIP: u64 = 90_000_000;

    fn history_params() -> Value {
        json!({"account": DELETED, "ledger_index_min": 32_570, "ledger_index_max": 107_774_530})
    }

    /// Clio's answers for the account `AccountDelete`
    /// 1AF19BF9717DA0B05A3BFC5007873E7743BA54C0311CCCCC60776AAEAC5C4635 removed from mainnet.
    #[test]
    fn a_deleted_account_is_missing_but_its_history_is_still_served() {
        let info = json!({"result": {"account": DELETED, "error": "actNotFound", "error_code": 19,
            "error_message": "Account not found.", "ledger_index": 107_774_530,
            "validated": true, "status": "error"}});
        let read = answer(Method::AccountInfo, &json!({"account": DELETED}), info).unwrap();
        assert_eq!(read["error"], "actNotFound");

        let history = json!({"result": {"account": DELETED, "ledger_index_max": 107_774_530,
            "ledger_index_min": 32_570, "limit": 10, "transactions": [], "validated": true,
            "status": "success"}});
        answer(Method::AccountTx, &history_params(), history).unwrap();
    }

    #[test]
    fn a_server_that_will_not_list_a_missing_accounts_history_is_rotated_away_from() {
        let refused = json!({"result": {"account": DELETED, "error": "actNotFound",
            "status": "error", "validated": true}});
        assert_eq!(
            answer(Method::AccountTx, &history_params(), refused),
            Err("incomplete XRP ledger history")
        );
    }

    fn node(servers: &[&LoopbackHttp], clock: Arc<dyn Clock>) -> Arc<PooledNode> {
        let http = HttpClient::new(None).expect("an http client");
        let connector = HttpConnector::new(http, Arc::new(NoIdentity));
        let endpoints = servers
            .iter()
            .map(|server| {
                Endpoint::parse(CHAIN, Transport::HttpJsonrpc, server.url())
                    .expect("an endpoint url")
            })
            .collect();
        let runtime = NetRuntime::with_pacing(clock, PacerPolicy::UNTHROTTLED);
        let pool = runtime.pool(CHAIN, Transport::HttpJsonrpc, Arc::new(connector), endpoints);
        Arc::new(PooledNode::new(Arc::new(pool)).expect("an XRP pool"))
    }

    async fn adapter(servers: &[&LoopbackHttp], clock: Arc<dyn Clock>) -> XrpAdapter {
        let node = node(servers, Arc::clone(&clock));
        let adapter = XrpAdapter::new(node, Arc::new(MemoryCursorStore::new()), clock);
        let owner = WatchedAddressBuilder::new(1, CHAIN, OWNER).build();
        adapter.set_watch_set(&[owner]).await.unwrap();
        adapter
    }

    fn synced_to(close_unix_secs: i64) -> Value {
        json!({"server_state":"full","validated_ledger":{"seq":TIP,"hash":"AB".repeat(32),
            "reserve_base":1_000_000,"reserve_inc":200_000,
            "close_time":close_unix_secs - RIPPLE_EPOCH_UNIX_SECONDS}})
    }

    async fn serving(
        state: Value,
        history: impl Fn(&Value) -> Value + Send + 'static,
    ) -> LoopbackHttp {
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let params = &call["params"][0];
            let method = call["method"].as_str().expect("a method name");
            let result = if method == Method::ServerState.as_str() {
                json!({"state":state})
            } else if method == Method::AccountInfo.as_str() {
                json!({"validated":true,"ledger_index":TIP,"account_data":{
                    "Account":params["account"],"Balance":"10000000","Sequence":7,"OwnerCount":0,
                    "Flags":0}})
            } else if method == Method::Fee.as_str() {
                json!({"drops":{"minimum_fee":"10","open_ledger_fee":"10"}})
            } else if method == Method::AccountTx.as_str() {
                history(params)
            } else {
                panic!("the test needs no {method} call")
            };
            ("200 OK", json!({"result":result}).to_string())
        })
        .await
        .expect("a loopback server")
    }

    fn no_history(_params: &Value) -> Value {
        panic!("the test reads no history")
    }

    #[tokio::test]
    async fn bug_a_server_with_no_validated_ledger_yet_is_rotated_away_from() {
        let clock = Arc::new(FakeClock::default());
        // Until rippled has synced, its server_state holds `closed_ledger` in place of
        // `validated_ledger`.
        let restarting =
            serving(json!({"server_state":"connected","closed_ledger":{"seq":3}}), no_history)
                .await;
        let synced = serving(synced_to(clock.now_secs().unwrap()), no_history).await;
        let client = XrpClient::new(node(&[&restarting, &synced], clock));
        let ledger = client.ledger().await;
        assert!(
            ledger.as_ref().is_ok_and(|ledger| u64::from(ledger.seq) == TIP),
            "expected the synced server to report the validated ledger, got {ledger:?}"
        );
    }

    #[tokio::test]
    async fn bug_a_server_stuck_on_an_old_ledger_does_not_stop_sends_a_current_one_can_serve() {
        let clock = Arc::new(FakeClock::default());
        let now_unix_secs = clock.now_secs().unwrap();
        let stuck = serving(synced_to(now_unix_secs - 3_600), no_history).await;
        let current = serving(synced_to(now_unix_secs), no_history).await;
        let adapter = adapter(&[&stuck, &current], clock).await;
        let request = TxRequest {
            from_address_ids: vec![1],
            to: RECIPIENT.to_owned(),
            destination_tag: None,
            comment: None,
            should_delete_account: false,
            asset: XRP,
            amount: SendAmount::Exact { value: Amount::from_base_units(2_000_000) },
            fee: FeeSelection::NORMAL,
            nonce: None,
            data: None,
        };
        let mut quotes = Vec::new();
        for _ in 0..3 {
            quotes.push(adapter.quote_fee(&request).await);
        }
        assert!(
            quotes.iter().any(Result::is_ok),
            "expected the up-to-date server to price the payment, but in three tries it was asked \
             {} time(s): {quotes:?}",
            current.requests().len()
        );
    }

    #[tokio::test]
    async fn bug_history_rows_too_large_for_one_full_page_are_still_read() {
        const MINTS: u64 = 200;
        // An NFTokenPage lists up to 32 tokens with their URIs. The first 200 rows of mainnet
        // account rh5EiJXEYczNJgx33rihYLssBuW2W9S1Jx take 4.75 MB.
        const PAGE_ENTRY_BYTES: usize = 24_000;
        let minter = serving(synced_to(SystemClock.now_secs().unwrap()), |params| {
            let number = |value: &Value| value.as_u64().expect("the request names its range");
            let first = number(&params["ledger_index_min"]);
            let last = number(&params["ledger_index_max"]);
            let start = params["marker"]["ledger"].as_u64().unwrap_or(first);
            let limit = usize::try_from(number(&params["limit"])).expect("a page limit fits");
            let mut ledgers =
                (50_000_000..50_000_000 + MINTS).filter(|ledger| (start..=last).contains(ledger));
            let rows: Vec<Value> = ledgers
                .by_ref()
                .take(limit)
                .map(|ledger| {
                    json!({"validated":true,"tx":{"hash":format!("{ledger:064X}"),"Account":OWNER,
                        "TransactionType":"NFTokenMint","Fee":"12","ledger_index":ledger},
                    "meta":{"TransactionResult":"tesSUCCESS","AffectedNodes":[
                        {"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                            "PreviousFields":{"Balance":"10000012"},
                            "FinalFields":{"Account":OWNER,"Balance":"10000000"}}},
                        {"ModifiedNode":{"LedgerEntryType":"NFTokenPage",
                            "FinalFields":{"NFTokens":"0".repeat(PAGE_ENTRY_BYTES)}}},
                    ]}})
                })
                .collect();
            let mut result = json!({"account":OWNER,"validated":true,"ledger_index_min":first,
                "ledger_index_max":last,"transactions":rows});
            if let Some(unreturned) = ledgers.next() {
                result["marker"] = json!({"ledger":unreturned,"seq":0});
            }
            result
        })
        .await;
        let adapter = adapter(&[&minter], Arc::new(SystemClock)).await;
        let sink = FakeEventSink::new();
        let mut passes = Vec::new();
        for _ in 0..5 {
            passes.push(adapter.sync(Deadline::NEVER, &sink).await);
        }
        assert!(
            !sink.records().is_empty(),
            "expected a history whose rows average 24 KB to be read, but five passes read none of \
             it: {passes:?}"
        );
    }
}
