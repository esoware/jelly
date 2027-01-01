use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::Clock;
use jelly_net::{BestAnswer, HttpEndpoint, HttpRequest, NetError, Outcome, Pool};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::RIPPLE_EPOCH_UNIX_SECONDS;
use crate::error::XrpError;
use crate::method::Method;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BYTES: usize = 4_000_000;
const MAX_NODE_LAG_SECONDS: i64 = 120;
const MAX_NODE_LEAD_SECONDS: i64 = 60;

#[async_trait]
pub trait XrpNode: Send + Sync + fmt::Debug {
    /// Returns the JSON-RPC `result`, with `actNotFound` and `txnNotFound` as `Ok`. An
    /// `account_tx` result lists the range to its end, and names a later `ledger_index_min` when no
    /// server keeps the start.
    async fn call(&self, method: Method, params: &Value) -> Result<Value, XrpError>;
    /// Submits once. With `should_fail_hard`, a server drops a transaction it can't apply instead of
    /// passing it on.
    async fn broadcast(&self, blob: &str, should_fail_hard: bool) -> Result<Value, XrpError>;
}

#[derive(Debug)]
pub(crate) struct PooledNode {
    pool: Arc<Pool<HttpEndpoint>>,
    clock: Arc<dyn Clock>,
    newest_ledger: NewestLedger,
}

impl PooledNode {
    pub(crate) fn new(pool: Arc<Pool<HttpEndpoint>>, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock, newest_ledger: NewestLedger::default() }
    }

    fn inconclusive_rank(&self, method: Method, params: &Value, result: &Value) -> Option<u64> {
        match method {
            Method::ServerState => {
                let seq = validated_seq(result);
                let is_newest = validated_close_time(result)
                    .zip(self.clock.now_secs().ok())
                    .is_some_and(|(close_time, now_unix_secs)| {
                        is_current(close_time, now_unix_secs)
                            && !self.newest_ledger.is_ahead_of(seq, close_time)
                    });
                (!is_newest).then_some(seq)
            }
            Method::AccountTx => {
                let listed = result["ledger_index_min"].as_u64()?;
                (Some(listed) > params["ledger_index_min"].as_u64()).then_some(u64::MAX - listed)
            }
            Method::ServerInfo
            | Method::AccountInfo
            | Method::AccountObjects
            | Method::DepositAuthorized
            | Method::Fee
            | Method::LedgerEntry
            | Method::Tx
            | Method::Submit => None,
        }
    }
}

const fn classify(_error: &NetError) -> Outcome {
    Outcome::Rotate
}

const fn classify_history(error: &NetError) -> Outcome {
    if matches!(error, NetError::TooLarge { .. }) { Outcome::Fail } else { Outcome::Rotate }
}

/// A higher ledger always closes later, so a lower one that closed later proves this one wrong.
#[derive(Debug, Default)]
pub(crate) struct NewestLedger(Mutex<(u64, i64)>);

impl NewestLedger {
    pub(crate) fn seq(&self) -> u64 {
        self.0.lock().0
    }

    fn is_ahead_of(&self, seq: u64, close_time: i64) -> bool {
        is_older((seq, close_time), *self.0.lock())
    }

    /// Keeps no close time ahead of the clock, since no later ledger could correct it.
    pub(crate) fn admit(&self, seq: u64, close_time: i64, now_unix_secs: i64) -> bool {
        let mut newest = self.0.lock();
        if is_older((seq, close_time), *newest) {
            return false;
        }
        if !is_ahead_of_clock(close_time, now_unix_secs) {
            *newest = (seq, close_time);
        }
        true
    }
}

const fn is_older((seq, close_time): (u64, i64), newest: (u64, i64)) -> bool {
    seq < newest.0 && close_time <= newest.1
}

fn validated_seq(result: &Value) -> u64 {
    result["state"]["validated_ledger"]["seq"].as_u64().unwrap_or(0)
}

fn validated_close_time(result: &Value) -> Option<i64> {
    result["state"]["validated_ledger"]["close_time"].as_i64()
}

pub(crate) const fn is_current(close_time: i64, now_unix_secs: i64) -> bool {
    let close_unix_secs = close_time.saturating_add(RIPPLE_EPOCH_UNIX_SECONDS);
    now_unix_secs.saturating_sub(close_unix_secs) <= MAX_NODE_LAG_SECONDS
        && !is_ahead_of_clock(close_time, now_unix_secs)
}

const fn is_ahead_of_clock(close_time: i64, now_unix_secs: i64) -> bool {
    let close_unix_secs = close_time.saturating_add(RIPPLE_EPOCH_UNIX_SECONDS);
    close_unix_secs.saturating_sub(now_unix_secs) > MAX_NODE_LEAD_SECONDS
}

/// `actNotFound` covers nothing: rippled and Clio list even a deleted or unknown account.
fn lists_to_the_end(params: &Value, result: &Value) -> bool {
    result["validated"] == true && result["ledger_index_max"] == params["ledger_index_max"]
}

#[derive(Debug, Serialize)]
struct RequestBody<'a> {
    method: Method,
    params: [&'a Value; 1],
}

pub(crate) async fn request(
    endpoint: &HttpEndpoint,
    method: Method,
    params: &Value,
    timeout: Duration,
) -> Result<Value, NetError> {
    let document = serde_json::to_string(&RequestBody { method, params: [params] })
        .expect("a request serializes");
    let request = HttpRequest::post_json(&document).with_timeout(timeout);
    let body = endpoint.send("", request.with_max_bytes(MAX_RESPONSE_BYTES)).await?.into_body()?;
    let response: Value = serde_json::from_str(&body)
        .map_err(|_| NetError::protocol(endpoint.label(), "invalid XRP response"))?;
    if method == Method::Submit && is_turned_away(&response["result"]) {
        return Err(NetError::rate_limited(endpoint.label()));
    }
    if matches!(response["result"]["error"].as_str(), Some("lgrNotFound" | "lgrIdxsInvalid")) {
        return Err(NetError::passed_over(endpoint.label(), "the XRP ledger is not there"));
    }
    let result =
        answer(method, response).map_err(|detail| NetError::protocol(endpoint.label(), detail))?;
    if method == Method::AccountTx && !lists_to_the_end(params, &result) {
        return Err(NetError::passed_over(endpoint.label(), "incomplete XRP ledger history"));
    }
    Ok(result)
}

/// rippled sends these errors before it reads the transaction. A tel code is a local refusal.
fn is_turned_away(result: &Value) -> bool {
    result["engine_result"].as_str().is_some_and(|code| code.starts_with("tel"))
        || matches!(
            result["error"].as_str(),
            Some(
                "tooBusy"
                    | "slowDown"
                    | "noNetwork"
                    | "noCurrent"
                    | "noClosed"
                    | "notSynced"
                    | "amendmentBlocked"
                    | "unlBlocked"
            )
        )
}

fn answer(method: Method, mut response: Value) -> Result<Value, &'static str> {
    let result = response.get_mut("result").ok_or("missing XRP result")?.take();
    if !result.is_object() {
        return Err("invalid XRP result");
    }
    if let Some(error) = result["error"].as_str()
        && !matches!(error, "actNotFound" | "txnNotFound")
    {
        return Err("XRP request refused");
    }
    // Another server can still answer in full.
    let needed = match method {
        // rippled reports `closed_ledger` in its place until it has synced.
        Method::ServerState => "/state/validated_ledger/hash",
        Method::AccountInfo => "/account_data/Balance",
        Method::AccountObjects => "/account_objects",
        Method::AccountTx => "/transactions",
        Method::DepositAuthorized => "/deposit_authorized",
        Method::Fee => "/drops/open_ledger_fee",
        Method::ServerInfo | Method::LedgerEntry | Method::Tx | Method::Submit => "",
    };
    if result["error"].is_null() && result.pointer(needed).is_none_or(Value::is_null) {
        return Err("incomplete XRP answer");
    }
    Ok(result)
}

#[async_trait]
impl XrpNode for PooledNode {
    async fn call(&self, method: Method, params: &Value) -> Result<Value, XrpError> {
        let best = BestAnswer::default();
        let classify = if method == Method::AccountTx { classify_history } else { classify };
        let answered = self
            .pool
            .call(method.as_str(), classify, async |endpoint: Arc<HttpEndpoint>| {
                let result = request(&endpoint, method, params, REQUEST_TIMEOUT).await?;
                match self.inconclusive_rank(method, params, &result) {
                    Some(rank) => Err(best.set_aside(endpoint.label(), rank, result)),
                    None => Ok(result),
                }
            })
            .await;
        let result = best.settle(answered)?;
        if method == Method::ServerState
            && let Some(close_time) = validated_close_time(&result)
            && let Ok(now_unix_secs) = self.clock.now_secs()
        {
            self.newest_ledger.admit(validated_seq(&result), close_time, now_unix_secs);
        }
        Ok(result)
    }

    async fn broadcast(&self, blob: &str, should_fail_hard: bool) -> Result<Value, XrpError> {
        let params = json!({"tx_blob": blob, "fail_hard": should_fail_hard});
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
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use jelly_core::{
        Amount, ChainAdapter as _, ChainError, Deadline, KeyKind, SendAmount, SystemClock,
        Transport, TxId, TxOutcome, TxRecord, TxRequest,
        test_util::{
            FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
            assert_refused, balances, key_material_of,
        },
    };
    use jelly_net::test_util::{LoopbackHttp, http_pool};

    use super::*;
    use crate::adapter::XrpAdapter;
    use crate::client::XrpClient;
    use crate::config::{CHAIN, XRP};
    use crate::entry::SPEC;

    const DELETED: &str = "rf2c74F1Z2BrvL1dV7WMHYo6Jyaw446Fre";
    const OWNER: &str = "rfxdLwsZnoespnTDDb1Xhvbc8EFNdztaoq";
    const OWNER_SECRET: &str = "a5576c0f63da10e584568c8d134569ff44017b0a249eb70657127ae04f38cc77";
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
        let read = answer(Method::AccountInfo, info).unwrap();
        assert_eq!(read["error"], "actNotFound");

        let history = json!({"result": {"account": DELETED, "ledger_index_max": 107_774_530,
            "ledger_index_min": 32_570, "limit": 10, "transactions": [], "validated": true,
            "status": "success"}});
        let listed = answer(Method::AccountTx, history).unwrap();
        assert!(lists_to_the_end(&history_params(), &listed));
    }

    #[test]
    fn a_server_that_will_not_list_a_missing_accounts_history_is_rotated_away_from() {
        let refused = json!({"result": {"account": DELETED, "error": "actNotFound",
            "status": "error", "validated": true}});
        let read = answer(Method::AccountTx, refused).unwrap();
        assert!(!lists_to_the_end(&history_params(), &read));
    }

    fn node(servers: &[&LoopbackHttp], clock: Arc<dyn Clock>) -> Arc<PooledNode> {
        let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
        let pool = http_pool(CHAIN, Transport::HttpJsonrpc, Arc::clone(&clock), &urls);
        Arc::new(PooledNode::new(pool, clock))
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

    async fn answering(answer: impl Fn(Method, &Value) -> Value + Send + 'static) -> LoopbackHttp {
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let method = call["method"].as_str().and_then(Method::parse).expect("a known method");
            let result = answer(method, &call["params"][0]);
            ("200 OK", json!({"result":result}).to_string())
        })
        .await
        .expect("a loopback server")
    }

    fn account_info(params: &Value, ledger: u64) -> Value {
        json!({"validated":true,"ledger_index":ledger,"account_data":{
            "Account":params["account"],"Balance":"10000000","Sequence":7,"OwnerCount":0,
            "Flags":0}})
    }

    fn fee() -> Value {
        json!({"drops":{"minimum_fee":"10","open_ledger_fee":"10"}})
    }

    async fn serving(
        state: Value,
        history: impl Fn(&Value) -> Value + Send + 'static,
    ) -> LoopbackHttp {
        answering(move |method, params| match method {
            Method::ServerState => json!({"state":state}),
            Method::AccountInfo => account_info(params, TIP),
            Method::Fee => fee(),
            Method::AccountTx => history(params),
            Method::ServerInfo
            | Method::AccountObjects
            | Method::DepositAuthorized
            | Method::LedgerEntry
            | Method::Tx
            | Method::Submit => panic!("the test needs no {method} call"),
        })
        .await
    }

    fn no_history(_params: &Value) -> Value {
        panic!("the test reads no history")
    }

    async fn following(
        tip: &Arc<AtomicU64>,
        held_ledgers: u64,
        engine_result: &'static str,
    ) -> LoopbackHttp {
        let tip = Arc::clone(tip);
        answering(move |method, params| {
            let number = |name: &str| params[name].as_u64().expect("the request names its range");
            let last_held = tip.load(Ordering::SeqCst);
            let first_held = last_held - held_ledgers;
            match method {
                Method::ServerState => {
                    let mut state = synced_to(FakeClock::default().now_secs().unwrap());
                    state["validated_ledger"]["seq"] = last_held.into();
                    json!({"state":state})
                }
                Method::AccountInfo => {
                    let mut info = account_info(params, last_held);
                    // Another app used the sequence of the payment once that expired.
                    info["account_data"]["Sequence"] = if last_held > TIP { 8 } else { 7 }.into();
                    info
                }
                Method::Fee => fee(),
                Method::AccountTx if number("ledger_index_max") < first_held => {
                    json!({"error":"lgrIdxsInvalid","error_code":56,"status":"error"})
                }
                Method::AccountTx => json!({"account":params["account"],"validated":true,
                    "ledger_index_min":number("ledger_index_min").max(first_held),
                    "ledger_index_max":number("ledger_index_max"),"transactions":[]}),
                Method::Tx => json!({"error":"txnNotFound"}),
                Method::Submit => json!({"engine_result":engine_result}),
                Method::AccountObjects => {
                    json!({"account":params["account"],"account_objects":[],"validated":true})
                }
                Method::ServerInfo | Method::DepositAuthorized | Method::LedgerEntry => {
                    panic!("a payment needs no {method} call")
                }
            }
        })
        .await
    }

    fn payment() -> TxRequest {
        TxRequestBuilder::new(1, RECIPIENT, XRP, Amount::from_base_units(2_000_000)).build()
    }

    fn deletion() -> TxRequest {
        TxRequest { should_delete_account: true, amount: SendAmount::Max, ..payment() }
    }

    async fn send(adapter: &XrpAdapter, request: &TxRequest) -> Result<TxId, ChainError> {
        let key = key_material_of(KeyKind::Secp256k1, hex::decode(OWNER_SECRET).unwrap());
        let unsigned = adapter.build_tx(request).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key]).unwrap();
        adapter.broadcast(&signed).await
    }

    async fn run_passes(adapter: &XrpAdapter, clock: &FakeClock) -> Vec<TxRecord> {
        let sink = FakeEventSink::new();
        for _ in 0..5 {
            clock.advance(Duration::from_secs(SPEC.poll_secs.into()));
            adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        }
        sink.records()
    }

    #[tokio::test]
    async fn bug_a_server_with_no_validated_ledger_yet_is_rotated_away_from() {
        let clock = Arc::new(FakeClock::default());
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
    async fn bug_an_answer_that_cannot_be_used_goes_to_the_next_server() {
        let account = json!({"account": OWNER, "ledger_hash": "AB".repeat(32)});
        let info = account_info(&account, TIP);
        let without = |answer: &Value, pointer: &str| {
            let mut answer = answer.clone();
            *answer.pointer_mut(pointer).expect("the answer has it") = Value::Null;
            answer
        };
        let objects = json!({"account":OWNER,"account_objects":[],"validated":true});
        let range = json!({"account":OWNER,"ledger_index_min":32_570,"ledger_index_max":TIP});
        let history = json!({"account":OWNER,"ledger_index_min":32_570,"ledger_index_max":TIP,
            "validated":true,"transactions":[]});
        let state = json!({"state":synced_to(FakeClock::default().now_secs().unwrap())});
        let authorized = json!({"deposit_authorized":true});
        for (method, params, right, wrong) in [
            (Method::AccountInfo, &account, &info, without(&info, "/account_data/Balance")),
            (Method::AccountObjects, &account, &objects, without(&objects, "/account_objects")),
            (Method::AccountTx, &range, &history, without(&history, "/transactions")),
            (
                Method::ServerState,
                &json!({}),
                &state,
                without(&state, "/state/validated_ledger/hash"),
            ),
            (Method::Fee, &json!({}), &fee(), without(&fee(), "/drops/open_ledger_fee")),
            (Method::DepositAuthorized, &account, &authorized, json!({})),
        ] {
            let answering = async |answer: &Value| {
                let answer = answer.clone();
                answering(move |_, _| answer.clone()).await
            };
            let (first, second) = (answering(&wrong).await, answering(right).await);
            let node = node(&[&first, &second], Arc::new(FakeClock::default()));
            for _ in 0..2 {
                assert_eq!(node.call(method, params).await.unwrap(), *right, "{method}");
            }
            let asked = (first.requests().len(), second.requests().len());
            assert_eq!(asked, (1, 2), "{method}: the first loses its place, after {wrong}");
        }
    }

    #[tokio::test]
    async fn bug_a_server_stuck_on_an_old_ledger_does_not_stop_sends_a_current_one_can_serve() {
        let clock = Arc::new(FakeClock::default());
        let now_unix_secs = clock.now_secs().unwrap();
        let stuck = serving(synced_to(now_unix_secs - 3_600), no_history).await;
        let current = serving(synced_to(now_unix_secs), no_history).await;
        let adapter = adapter(&[&stuck, &current], clock).await;
        let quote = adapter.quote_fee(&payment()).await;
        assert!(quote.is_ok(), "expected the up-to-date server to price it, got {quote:?}");
    }

    #[tokio::test]
    async fn bug_a_server_without_the_whole_history_is_still_the_first_asked() {
        let tip = Arc::new(AtomicU64::new(TIP));
        let recent = following(&tip, 512, "tesSUCCESS").await;
        let whole = following(&tip, TIP, "tesSUCCESS").await;
        let node = node(&[&recent, &whole], Arc::new(FakeClock::default()));
        node.call(Method::AccountInfo, &history_params()).await.expect("the first one answers");
        for _ in 0..2 {
            node.call(Method::AccountTx, &history_params()).await.expect("the second one has it");
        }
        assert_eq!(
            (recent.requests().len(), whole.requests().len()),
            (3, 2),
            "a server that only lacks old ledgers has not failed, so the next read asks it first"
        );
    }

    #[tokio::test]
    async fn bug_a_server_without_the_whole_history_still_reports_every_balance() {
        let recent = following(&Arc::new(AtomicU64::new(TIP)), 512, "tesSUCCESS").await;
        let adapter = adapter(&[&recent], Arc::new(FakeClock::default())).await;
        let both = [(1, OWNER), (2, RECIPIENT)]
            .map(|(id, address)| WatchedAddressBuilder::new(id, CHAIN, address).build());
        adapter.set_watch_set(&both).await.unwrap();
        let sink = FakeEventSink::new();
        let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert!(!progress.is_history_complete, "it lacks the old ledgers");
        let balance = Amount::from_base_units(10_000_000);
        assert_eq!(balances(&sink.drain()), [(1, XRP, balance), (2, XRP, balance)]);
    }

    #[test]
    fn a_ledger_no_server_could_have_reached_blocks_the_real_ones_only_until_the_next_close() {
        let newest = NewestLedger::default();
        let now_unix_secs = RIPPLE_EPOCH_UNIX_SECONDS + 1_000;
        assert!(newest.admit(TIP, 990, now_unix_secs));
        assert!(!newest.admit(TIP - 1, 986, now_unix_secs), "a lagging server is behind");
        assert!(newest.admit(u64::from(u32::MAX), 1_000, now_unix_secs));
        assert!(!newest.admit(TIP + 1, 994, now_unix_secs));
        assert!(newest.admit(TIP + 2, 1_004, now_unix_secs + 4));
        assert_eq!(newest.seq(), TIP + 2);
        assert!(newest.admit(u64::from(u32::MAX), 9_000, now_unix_secs + 4));
        assert_eq!(newest.seq(), TIP + 2, "a close time ahead of the clock is not kept");
    }

    #[tokio::test]
    async fn servers_that_are_all_out_of_date_still_sync_but_price_no_payment() {
        let clock = Arc::new(FakeClock::default());
        let stale = synced_to(clock.now_secs().unwrap() - 3_600);
        let mut staler = stale.clone();
        staler["validated_ledger"]["seq"] = (TIP - 1).into();
        let empty = |params: &Value| {
            json!({"account":OWNER,"validated":true,"transactions":[],
                "ledger_index_min":params["ledger_index_min"],
                "ledger_index_max":params["ledger_index_max"]})
        };
        let first = serving(staler, empty).await;
        let second = serving(stale, empty).await;
        let adapter = adapter(&[&first, &second], clock).await;
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(progress.tip_height, Some(TIP), "the newest of the stale answers stands");
        assert_refused(
            &adapter.quote_fee(&payment()).await.unwrap_err(),
            "The newest XRP ledger does not match this computer's clock. Check the clock, or try another endpoint.",
        );
    }

    #[tokio::test]
    async fn bug_a_payment_a_busy_server_turned_away_is_offered_to_another_one() {
        let tip = Arc::new(AtomicU64::new(TIP));
        let busy = following(&tip, TIP, "telINSUF_FEE_P").await;
        let idle = following(&tip, TIP, "tesSUCCESS").await;
        let adapter = adapter(&[&busy, &idle], Arc::new(FakeClock::default())).await;
        send(&adapter, &payment()).await.unwrap();
        let submissions = |server: &LoopbackHttp| {
            let submit = json!(Method::Submit).to_string();
            server.requests().iter().filter(|request| request.body.contains(&submit)).count()
        };
        assert_eq!((submissions(&busy), submissions(&idle)), (1, 1));
    }

    #[tokio::test]
    async fn a_payment_or_a_deletion_a_server_refused_for_now_may_still_land() {
        for request in [payment(), deletion()] {
            let server = following(&Arc::new(AtomicU64::new(TIP)), TIP, "telINSUF_FEE_P").await;
            let adapter = adapter(&[&server], Arc::new(FakeClock::default())).await;
            let error = send(&adapter, &request).await.unwrap_err();
            assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn bug_a_deletion_the_server_cannot_apply_is_kept_from_the_others_each_time_it_is_sent() {
        for (request, should_fail_hard) in [(payment(), false), (deletion(), true)] {
            let server = following(&Arc::new(AtomicU64::new(TIP)), TIP, "tesSUCCESS").await;
            let adapter = adapter(&[&server], Arc::new(FakeClock::default())).await;
            send(&adapter, &request).await.unwrap();
            // The server doesn't know it yet, so the pass sends it again.
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
            let flags: Vec<Value> = server
                .requests()
                .iter()
                .map(|request| serde_json::from_str::<Value>(&request.body).unwrap())
                .filter(|call| call["method"] == "submit")
                .map(|call| call["params"][0]["fail_hard"].clone())
                .collect();
            assert_eq!(flags, [should_fail_hard, should_fail_hard]);
        }
    }

    /// Its database gets the ledger its `server_state` names only after `misses` account reads.
    async fn behind_its_own_state(misses: usize) -> LoopbackHttp {
        let left = AtomicUsize::new(misses);
        answering(move |method, params| match method {
            Method::ServerState => {
                json!({"state":synced_to(FakeClock::default().now_secs().unwrap())})
            }
            Method::AccountInfo => {
                let is_missing = left
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
                    .is_ok();
                if is_missing {
                    json!({"error":"lgrNotFound","error_code":21,"status":"error",
                        "error_message":"ledgerNotFound"})
                } else {
                    account_info(params, TIP)
                }
            }
            Method::Fee => fee(),
            Method::ServerInfo
            | Method::AccountObjects
            | Method::AccountTx
            | Method::DepositAuthorized
            | Method::LedgerEntry
            | Method::Tx
            | Method::Submit => panic!("the test needs no {method} call"),
        })
        .await
    }

    #[tokio::test]
    async fn bug_a_server_without_the_ledger_asked_for_is_passed_over_and_still_asked_first() {
        let behind = behind_its_own_state(1).await;
        let current =
            serving(synced_to(FakeClock::default().now_secs().unwrap()), no_history).await;
        let client = XrpClient::new(node(&[&behind, &current], Arc::new(FakeClock::default())));
        let ledger = client.ledger().await.unwrap();
        for _ in 0..2 {
            assert!(client.account(OWNER, &ledger).await.unwrap().is_some());
        }
        assert_eq!(
            (behind.requests().len(), current.requests().len()),
            (3, 1),
            "a server a moment behind has not failed, so the next read asks it first"
        );
    }

    #[tokio::test]
    async fn bug_a_ledger_the_only_server_is_about_to_have_is_asked_for_again() {
        let server = behind_its_own_state(1).await;
        let adapter = adapter(&[&server], Arc::new(FakeClock::default())).await;
        let quote = adapter.quote_fee(&payment()).await;
        assert!(quote.is_ok(), "{quote:?}");
        let server = behind_its_own_state(usize::MAX).await;
        let client = XrpClient::new(node(&[&server], Arc::new(FakeClock::default())));
        let ledger = client.ledger().await.unwrap();
        client.account(OWNER, &ledger).await.unwrap_err();
        assert_eq!(server.requests().len(), 3, "it is asked twice and no more");
    }

    #[tokio::test]
    async fn bug_an_expired_send_a_pruned_server_cannot_rule_out_is_settled_by_one_that_can() {
        let tip = Arc::new(AtomicU64::new(TIP));
        // rippled's example config recommends keeping 512 ledgers.
        let pruned = following(&tip, 512, "tesSUCCESS").await;
        let full = following(&tip, TIP, "tesSUCCESS").await;
        let clock = Arc::new(FakeClock::default());
        let adapter = adapter(&[&pruned, &full], Arc::<FakeClock>::clone(&clock)).await;
        send(&adapter, &payment()).await.unwrap();
        tip.fetch_add(1_000, Ordering::SeqCst);
        let records = run_passes(&adapter, &clock).await;
        let outcomes: Vec<TxOutcome> = records.into_iter().map(|record| record.outcome).collect();
        assert_eq!(outcomes, [TxOutcome::Failed], "the full server lists the window");
        let next = adapter.build_tx(&payment()).await;
        assert!(
            next.is_ok(),
            "expected a payment that expired 980 ledgers ago to stop blocking the account once \
             the server that holds every ledger is asked for it, got {next:?}"
        );
    }

    #[tokio::test]
    async fn bug_history_rows_too_large_for_one_full_page_are_still_read() {
        const MINTS: u64 = 200;
        // The first 200 rows of mainnet account rh5EiJXEYczNJgx33rihYLssBuW2W9S1Jx take 4.75 MB.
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
        let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert!(progress.is_history_complete);
        let txids: HashSet<TxId> = sink.records().into_iter().map(|record| record.txid).collect();
        assert_eq!(txids.len() as u64, MINTS);
    }
}
