use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::Clock;
use jelly_net::{BestAnswer, HttpEndpoint, HttpRequest, NetError, Outcome, Pool};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::config::{CHAIN, RIPPLE_EPOCH_UNIX_SECONDS};
use crate::error::XrpError;
use crate::method::Method;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BYTES: usize = 4_000_000;
const MAX_NODE_LAG_SECONDS: i64 = 120;
const MAX_NODE_LEAD_SECONDS: i64 = 60;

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
    clock: Arc<dyn Clock>,
    newest_ledger: NewestLedger,
}

impl PooledNode {
    pub(crate) fn new(
        pool: Arc<Pool<HttpEndpoint>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, XrpError> {
        if pool.chain() != CHAIN || pool.endpoints().is_empty() {
            return Err(XrpError::Invalid("Configure an XRP mainnet endpoint."));
        }
        Ok(Self { pool, clock, newest_ledger: NewestLedger::default() })
    }

    /// `None` if no other server could do better. Of the rest, the highest ranked stands once every
    /// server has fallen short.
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
            Method::Tx => {
                // Until the range has closed, no server can have searched all of it.
                let has_closed = params["max_ledger"]
                    .as_u64()
                    .is_some_and(|last| last <= self.newest_ledger.seq());
                let is_proof = result["validated"] == true || result["searched_all"] == true;
                (has_closed && !is_proof).then(|| u64::from(result["error"].is_null()))
            }
            Method::ServerInfo
            | Method::AccountInfo
            | Method::AccountObjects
            | Method::AccountTx
            | Method::DepositAuthorized
            | Method::Fee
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

/// The newest validated ledger read. A higher ledger always closes later, so a lower one that
/// closed later proves this one was wrong and takes its place.
#[derive(Debug, Default)]
pub(crate) struct NewestLedger(Mutex<(u64, i64)>);

impl NewestLedger {
    fn seq(&self) -> u64 {
        self.0.lock().0
    }

    fn is_ahead_of(&self, seq: u64, close_time: i64) -> bool {
        let (newest_seq, newest_close_time) = *self.0.lock();
        seq < newest_seq && close_time <= newest_close_time
    }

    /// False if the ledger is behind. A close time ahead of the clock is never kept, since no later
    /// ledger could correct it.
    pub(crate) fn admit(&self, seq: u64, close_time: i64, now_unix_secs: i64) -> bool {
        if self.is_ahead_of(seq, close_time) {
            return false;
        }
        if !is_ahead_of_clock(close_time, now_unix_secs) {
            *self.0.lock() = (seq, close_time);
        }
        true
    }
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
    if method == Method::Submit && is_turned_away(&response["result"]) {
        return Err(NetError::rate_limited(endpoint.label()));
    }
    let result =
        answer(method, response).map_err(|detail| NetError::protocol(endpoint.label(), detail))?;
    if method == Method::AccountTx && !has_history(params, &result) {
        return Err(NetError::passed_over(endpoint.label(), "incomplete XRP ledger history"));
    }
    Ok(result)
}

/// An `actNotFound` answer has none, since rippled and Clio list a deleted account's history and an
/// empty one for an account that never existed.
fn has_history(params: &Value, result: &Value) -> bool {
    params["ledger_index_min"]
        .as_u64()
        .zip(params["ledger_index_max"].as_u64())
        .is_some_and(|(first, last)| covers_range(result, first, last))
}

/// rippled answers with one of these errors before it reads the transaction, and with a tel code
/// when only the local server won't take it.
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
    // rippled reports `closed_ledger` in its place until it has synced.
    if method == Method::ServerState && result.pointer("/state/validated_ledger").is_none() {
        return Err("no validated XRP ledger");
    }
    Ok(result)
}

#[async_trait]
impl XrpNode for PooledNode {
    async fn call(&self, method: Method, params: Value) -> Result<Value, XrpError> {
        let best = BestAnswer::default();
        let classify = if method == Method::AccountTx { classify_history } else { classify };
        let answered = self
            .pool
            .call(method.as_str(), classify, async |endpoint: Arc<HttpEndpoint>| {
                let result = request(&endpoint, method, &params, REQUEST_TIMEOUT).await?;
                match self.inconclusive_rank(method, &params, &result) {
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use jelly_core::{
        Amount, ChainAdapter as _, ChainError, Deadline, KeyKind, SystemClock, Transport, TxId,
        TxRequest,
        test_util::{
            FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
            assert_refused, balances, key_material_of,
        },
    };
    use jelly_net::test_util::{LoopbackHttp, http_pool};

    use super::*;
    use crate::adapter::XrpAdapter;
    use crate::client::XrpClient;
    use crate::config::XRP;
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
        assert!(has_history(&history_params(), &listed));
    }

    #[test]
    fn a_server_that_will_not_list_a_missing_accounts_history_is_rotated_away_from() {
        let refused = json!({"result": {"account": DELETED, "error": "actNotFound",
            "status": "error", "validated": true}});
        let read = answer(Method::AccountTx, refused).unwrap();
        assert!(!has_history(&history_params(), &read));
    }

    fn node(servers: &[&LoopbackHttp], clock: Arc<dyn Clock>) -> Arc<PooledNode> {
        let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
        let pool = http_pool(CHAIN, Transport::HttpJsonrpc, Arc::clone(&clock), &urls);
        Arc::new(PooledNode::new(pool, clock).expect("an XRP pool"))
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
            | Method::Tx
            | Method::Submit => panic!("the test needs no {method} call"),
        })
        .await
    }

    fn no_history(_params: &Value) -> Value {
        panic!("the test reads no history")
    }

    /// Holds the last `held_ledgers` of a network at `tip` that never applies a payment.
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
                Method::AccountInfo => account_info(params, last_held),
                Method::Fee => fee(),
                Method::AccountTx => json!({"account":params["account"],"validated":true,
                    "ledger_index_min":number("ledger_index_min").max(first_held),
                    "ledger_index_max":number("ledger_index_max"),"transactions":[]}),
                Method::Tx => {
                    let has_searched_all =
                        number("min_ledger") >= first_held && number("max_ledger") <= last_held;
                    json!({"error":"txnNotFound","searched_all":has_searched_all})
                }
                Method::Submit => json!({"engine_result":engine_result}),
                Method::ServerInfo | Method::AccountObjects | Method::DepositAuthorized => {
                    panic!("a payment needs no {method} call")
                }
            }
        })
        .await
    }

    fn payment() -> TxRequest {
        TxRequestBuilder::new(1, RECIPIENT, XRP, Amount::from_base_units(2_000_000)).build()
    }

    async fn send(adapter: &XrpAdapter) -> Result<TxId, ChainError> {
        let key = key_material_of(KeyKind::Secp256k1, hex::decode(OWNER_SECRET).unwrap());
        let unsigned = adapter.build_tx(&payment()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key]).unwrap();
        adapter.broadcast(&signed).await
    }

    async fn run_passes(adapter: &XrpAdapter, clock: &FakeClock) {
        for _ in 0..5 {
            clock.advance(Duration::from_secs(SPEC.poll_secs.into()));
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        }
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
        let mut quotes = Vec::new();
        for _ in 0..3 {
            quotes.push(adapter.quote_fee(&payment()).await);
        }
        assert!(
            quotes.iter().any(Result::is_ok),
            "expected the up-to-date server to price the payment, but in three tries it was asked \
             {} time(s): {quotes:?}",
            current.requests().len()
        );
    }

    #[tokio::test]
    async fn bug_a_server_without_the_whole_history_is_still_the_first_asked() {
        let since = |first_ledger: u64| {
            move |params: &Value| {
                json!({"account":params["account"],"validated":true,"transactions":[],
                    "ledger_index_min":first_ledger,"ledger_index_max":params["ledger_index_max"]})
            }
        };
        let recent = serving(Value::Null, since(100_000_000)).await;
        let whole = serving(Value::Null, since(32_570)).await;
        let node = node(&[&recent, &whole], Arc::new(FakeClock::default()));
        node.call(Method::AccountInfo, history_params()).await.expect("the first one answers");
        for _ in 0..2 {
            node.call(Method::AccountTx, history_params()).await.expect("the second one has it");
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
        adapter.sync(Deadline::NEVER, &sink).await.expect_err("it lacks the old ledgers");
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
            "The XRP node is not up to date. Try again shortly.",
        );
    }

    #[tokio::test]
    async fn bug_a_payment_a_busy_server_turned_away_is_offered_to_another_one() {
        let tip = Arc::new(AtomicU64::new(TIP));
        // A tel code is an error of the local server, and another one could take the payment:
        // xrpl.org/docs/references/protocol/transactions/transaction-results/tel-codes.
        let busy = following(&tip, TIP, "telINSUF_FEE_P").await;
        let idle = following(&tip, TIP, "tesSUCCESS").await;
        let clock = Arc::new(FakeClock::default());
        let adapter = adapter(&[&busy, &idle], Arc::<FakeClock>::clone(&clock)).await;
        let _ = send(&adapter).await;
        run_passes(&adapter, &clock).await;
        let submissions = |server: &LoopbackHttp| {
            let submit = json!(Method::Submit).to_string();
            server.requests().iter().filter(|request| request.body.contains(&submit)).count()
        };
        assert!(
            submissions(&idle) > 0,
            "expected the other server to be offered the payment before it expires, but the busy \
             one was asked all {} times",
            submissions(&busy)
        );
    }

    #[tokio::test]
    async fn bug_an_expired_send_a_pruned_server_cannot_rule_out_is_settled_by_one_that_can() {
        let tip = Arc::new(AtomicU64::new(TIP));
        // rippled's example config recommends keeping 512 ledgers, and `searched_all` is false for
        // a range that is not all there: xrpl.org's `tx` method.
        let pruned = following(&tip, 512, "tesSUCCESS").await;
        let full = following(&tip, TIP, "tesSUCCESS").await;
        let clock = Arc::new(FakeClock::default());
        let adapter = adapter(&[&pruned, &full], Arc::<FakeClock>::clone(&clock)).await;
        send(&adapter).await.unwrap();
        tip.fetch_add(1_000, Ordering::SeqCst);
        run_passes(&adapter, &clock).await;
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
