use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use jelly_core::{
    AddressControl, AssetId, ChainAdapter as _, ChainError, ChainId, Clock, CustomToken, SignedTx,
    SystemClock, TokenId, Transport, TxDirection, TxOutcome, TxRequest, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, balances, controls, records},
};
use jelly_evm::{EvmAdapter, EvmError, EvmParams, PooledNode};
use jelly_net::{
    Endpoint, HttpClient, HttpConnector, NetRuntime, PacerPolicy, test_util,
    test_util::LoopbackHttp,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::timeout;

use crate::common::{
    BASE, BLOCK_TIME, BSC, ETH, ETHEREUM, Harness, OWNER, PEER, POLYGON, SIGNER, Setup, TEST_KEY,
    TIP, TIP_HEX, aggregate, detail, fixture, http_pool, key_material, quantity, receipt_for,
    request, watched, word,
};

#[test]
fn a_node_over_another_chains_pool_is_refused_at_construction() {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let solana = http_pool(ChainId::Solana, &["https://one.example"]);
    assert!(matches!(
        PooledNode::new(ETHEREUM, solana, Arc::clone(&clock)),
        Err(EvmError::ForeignChain { chain: ChainId::Solana })
    ));

    let bsc = http_pool(ChainId::Bsc, &["https://one.example"]);
    assert!(matches!(
        PooledNode::new(ETHEREUM, Arc::clone(&bsc), Arc::clone(&clock)),
        Err(EvmError::ForeignChain { chain: ChainId::Bsc })
    ));

    PooledNode::new(BSC, bsc, clock).unwrap();
}

#[tokio::test]
async fn a_watch_set_from_the_other_evm_network_is_refused() {
    let harness = Harness::new(Setup::on(ETHEREUM));
    let foreign = watched(1, ChainId::Bsc, OWNER);
    let error = harness.watch(&[foreign]).await.expect_err("the other network");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}

async fn rpc_service(
    answer: impl Fn(&str, &str) -> Result<String, &'static str> + Send + 'static,
) -> LoopbackHttp {
    LoopbackHttp::json_rpc(move |method, params| {
        let result = answer(method, &params.to_string()).map_err(|message| (-32000, message))?;
        Ok(serde_json::from_str(&result).expect("a result is json"))
    })
    .await
    .expect("the loopback service starts")
}

fn made_ago(age_secs: u64) -> String {
    let now_secs = SystemClock.now_secs().expect("a clock past the epoch");
    word(u128::try_from(now_secs).expect("a time after 1970") - u128::from(age_secs))
}

fn healthy(method: &str, params: &str) -> Result<String, &'static str> {
    Ok(match method {
        "eth_call" if params.contains(BLOCK_TIME) => made_ago(5),
        "eth_blockNumber" => TIP_HEX.to_owned(),
        "eth_getLogs" => String::from("[]"),
        "eth_getTransactionCount" => quantity(0),
        "eth_getBalance" => quantity(5 * ETH),
        // `aggregate3` over `balanceOf` and `getEthBalance`.
        "eth_call" if params.contains("0x82ad56cb") => {
            let calls = params.matches("70a08231").count() + params.matches("4d2301cc").count();
            aggregate(&vec![Some(5 * ETH); calls])
        }
        "eth_call" => word(0),
        _ => return Err("the method is not served"),
    })
}

async fn native_balance(
    services: &[&LoopbackHttp],
    tokens: Vec<CustomToken>,
) -> Result<Option<u128>, ChainError> {
    let read = balances_read(services, tokens).await?;
    Ok(read
        .into_iter()
        .find_map(|(asset, balance)| (asset == ETHEREUM.native()).then_some(balance)))
}

async fn balances_read(
    services: &[&LoopbackHttp],
    tokens: Vec<CustomToken>,
) -> Result<Vec<(AssetId, u128)>, ChainError> {
    let clock = Arc::new(SystemClock);
    let urls: Vec<&str> = services.iter().map(|service| service.url()).collect();
    let as_clock = Arc::<SystemClock>::clone(&clock);
    let pool = test_util::http_pool(ChainId::Ethereum, Transport::HttpJsonrpc, as_clock, &urls);
    let node = PooledNode::new(ETHEREUM, pool, Arc::<SystemClock>::clone(&clock))
        .expect("a node over the services");
    let cursors = Arc::new(MemoryCursorStore::new());
    let deadline = clock.deadline_in(Duration::from_secs(20));
    let adapter = EvmAdapter::builder(ETHEREUM, Arc::new(node), cursors, clock)
        .config(Setup::default().one_window().config)
        .tokens(tokens)
        .build();
    let owner = watched(7, ChainId::Ethereum, OWNER);
    adapter.set_watch_set(&[owner]).await.expect("the owner is watched");
    let events = FakeEventSink::new();
    adapter.sync(deadline, &events).await?;
    Ok(balances(&events.drain())
        .into_iter()
        .map(|(_, asset, balance)| (asset, balance.base_units()))
        .collect())
}

/// `Multicall3` copies whatever a call returns and can't cap the call's gas, so one contract can
/// run a whole aggregate out of gas.
#[tokio::test]
async fn bug_a_token_whose_calls_run_out_of_gas_does_not_hide_the_other_balances() {
    const HOSTILE: &str = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";
    let burnt = HOSTILE.trim_start_matches("0x").to_ascii_lowercase();
    let service = rpc_service(move |method, params| {
        if method == "eth_call" && params.contains(&burnt) {
            return Err("out of gas");
        }
        healthy(method, params)
    })
    .await;

    let hostile = CustomToken::new(ChainId::Ethereum, HOSTILE, 18).expect("a spelled contract");
    let native = native_balance(&[&service], vec![hostile]).await;
    assert!(
        matches!(native, Ok(Some(balance)) if balance == 5 * ETH),
        "one token's contract stops the whole network's balances: {native:?}"
    );
}

#[tokio::test]
async fn an_aggregate_with_the_wrong_number_of_rows_is_read_again_as_a_batch() {
    let service = rpc_service(|method, params| match method {
        "eth_call" if params.contains("0x82ad56cb") => Ok(aggregate(&[Some(ETH)])),
        _ => healthy(method, params),
    })
    .await;
    let native = native_balance(&[&service], Vec::new()).await;
    assert!(
        matches!(native, Ok(Some(balance)) if balance == 5 * ETH),
        "one row can't answer for every asset: {native:?}"
    );
}

#[tokio::test]
async fn a_token_that_answers_two_words_is_read_from_the_first() {
    const HOLDS_100: &str = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";
    let token = HOLDS_100.trim_start_matches("0x").to_ascii_lowercase();
    let service = rpc_service(move |method, params| match method {
        // No Multicall3, so each balance is asked for on its own.
        "eth_call" if params.contains("0x82ad56cb") => Ok(String::from(r#""0x""#)),
        "eth_call" if params.contains(&token) => Ok(format!(r#""0x{:064x}{:064x}""#, 100, 0)),
        _ => healthy(method, params),
    })
    .await;
    let added = CustomToken::new(ChainId::Ethereum, HOLDS_100, 18).expect("a spelled contract");
    let read = balances_read(&[&service], vec![added]).await.expect("the pass completes");
    let held = read.into_iter().find(|(asset, _)| *asset == AssetId::Token(added.into()));
    assert_eq!(held.map(|(_, balance)| balance), Some(100));
}

/// A contract that burns the gas of the aggregate leaves none for the rows after it.
#[tokio::test]
async fn bug_a_coin_balance_the_aggregate_could_not_read_is_asked_for_on_its_own() {
    let service = rpc_service(|method, params| match method {
        "eth_call" if params.contains("0x82ad56cb") => {
            let mut rows = vec![Some(5 * ETH); params.matches("70a08231").count() + 1];
            rows[0] = None;
            Ok(aggregate(&rows))
        }
        _ => healthy(method, params),
    })
    .await;
    let native = native_balance(&[&service], Vec::new()).await;
    assert!(matches!(native, Ok(Some(balance)) if balance == 5 * ETH), "{native:?}");
}

#[tokio::test]
async fn a_pass_asks_endpoints_that_are_down_for_the_balances_once() {
    let down = LoopbackHttp::start(|request| {
        if request.body.contains("0x82ad56cb") || request.body.contains("eth_getBalance") {
            return ("502 Bad Gateway", String::new());
        }
        let calls: Value = serde_json::from_str(&request.body).expect("a json-rpc request");
        let answer = |call: &Value| {
            let method = call["method"].as_str().expect("a method");
            let result = healthy(method, &call["params"].to_string()).expect("it is served");
            let result: Value = serde_json::from_str(&result).expect("a result is json");
            serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
        };
        let answers = calls.as_array().map_or_else(
            || answer(&calls),
            |calls| calls.iter().map(answer).collect::<Vec<_>>().into(),
        );
        ("200 OK", answers.to_string())
    })
    .await
    .expect("the loopback service starts");
    native_balance(&[&down], Vec::new()).await.expect_err("nobody has the balances");
    let asked = down
        .requests()
        .iter()
        .filter(|request| {
            request.body.contains("0x82ad56cb") || request.body.contains("eth_getBalance")
        })
        .count();
    assert_eq!(
        asked, 2,
        "the lone endpoint gets a second chance, but no plain read of each balance"
    );
}

/// Pocket Network's gateway, which ships for Base, gives each call of a batch to a node of its own.
/// Asked at a block number, a node behind it refuses instead of answering with an older balance.
#[tokio::test]
async fn bug_a_balance_from_a_node_behind_the_one_that_gave_the_height_is_no_payment() {
    let tip = Arc::new(AtomicU64::new(TIP));
    let is_behind = Arc::new(AtomicBool::new(false));
    let (reached, lags) = (Arc::clone(&tip), Arc::clone(&is_behind));
    let split = rpc_service(move |method, params| {
        let head = reached.load(Ordering::SeqCst);
        let lags = lags.load(Ordering::SeqCst);
        match method {
            "eth_call" if params.contains("0x82ad56cb") => {
                if lags && params.contains(&format!("{head:#x}")) {
                    return Err("header not found");
                }
                let mut rows = vec![Some(0); params.matches("70a08231").count() + 1];
                rows[0] = Some(if lags { 5 * ETH } else { 7 * ETH });
                Ok(aggregate(&rows))
            }
            "eth_getBalance" if lags => {
                if params.contains("latest") {
                    Ok(quantity(5 * ETH))
                } else {
                    Err("header not found")
                }
            }
            _ => synced(BASE, head, method, params),
        }
    })
    .await;
    let adapter = following(BASE, &[&split]).await;
    let coin_of = |events: &[WalletEvent]| -> Vec<u128> {
        balances(events)
            .into_iter()
            .filter(|(_, asset, _)| *asset == BASE.native())
            .map(|(_, _, balance)| balance.base_units())
            .collect()
    };
    assert_eq!(coin_of(&pass(&adapter).await.drain()), [7 * ETH]);

    is_behind.store(true, Ordering::SeqCst);
    for ahead in 1..=3 {
        tip.store(TIP + ahead, Ordering::SeqCst);
        let events = FakeEventSink::new();
        let deadline = SystemClock.deadline_in(Duration::from_secs(20));
        let read = adapter.sync(deadline, &events).await;
        let events = events.drain();
        assert!(records(&events).is_empty(), "nothing was ever paid: {events:?}");
        assert_eq!(coin_of(&events), [], "the balance is from before the last payment");
        read.expect_err("no node has the balances of the tip");
    }
    is_behind.store(false, Ordering::SeqCst);
    let events = pass(&adapter).await.drain();
    assert_eq!(coin_of(&events), [7 * ETH]);
    assert!(records(&events).is_empty(), "nothing was ever paid: {events:?}");
}

/// One endpoint can report a height that no chain has.
#[tokio::test]
async fn balances_no_endpoint_has_at_the_tip_are_read_at_the_newest_block_after_ten_minutes() {
    let service = rpc_service(|method, params| {
        let is_balance =
            method == "eth_getBalance" || (method == "eth_call" && params.contains("0x82ad56cb"));
        if is_balance && !params.contains("latest") {
            return Err("block not found: 0x1ff2f000");
        }
        synced(BASE, 536_000_000, method, params)
    })
    .await;
    let clock = Arc::new(FakeClock::default());
    let pool = http_pool(ChainId::Base, &[service.url()]);
    let node = PooledNode::new(BASE, pool, Arc::<FakeClock>::clone(&clock)).expect("a node");
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter =
        EvmAdapter::builder(BASE, Arc::new(node), cursors, Arc::<FakeClock>::clone(&clock))
            .config(Setup::default().one_window().config)
            .build();
    adapter.set_watch_set(&[watched(7, ChainId::Base, OWNER)]).await.unwrap();
    for (waited_secs, is_reported) in [(0, false), (599, false), (1, true), (6, true)] {
        clock.advance(Duration::from_secs(waited_secs));
        let events = FakeEventSink::new();
        let read = adapter.sync(clock.deadline_in(Duration::from_secs(20)), &events).await;
        assert_eq!(read.is_ok(), is_reported, "{read:?}");
        assert_eq!(!balances(&events.drain()).is_empty(), is_reported);
    }
}

#[tokio::test]
async fn bug_an_endpoint_whose_answer_cannot_be_read_is_passed_over_for_the_next() {
    let broken = rpc_service(|method, params| match method {
        "eth_blockNumber" => Ok(String::from("null")),
        _ => healthy(method, params),
    })
    .await;
    let working = rpc_service(healthy).await;
    let native = native_balance(&[&broken, &working], Vec::new()).await;
    assert!(
        matches!(native, Ok(Some(balance)) if balance == 5 * ETH),
        "a block height of null is no answer, and the next endpoint has one: {native:?}"
    );
}

/// The endpoints prove their network the way shipped ones do.
async fn following(network: &'static EvmParams, services: &[&LoopbackHttp]) -> EvmAdapter {
    let clock = Arc::new(SystemClock);
    let http = HttpClient::new(None).expect("the http client builds");
    let runtime =
        NetRuntime::with_pacing(Arc::<SystemClock>::clone(&clock), PacerPolicy::UNTHROTTLED);
    let endpoints = services
        .iter()
        .map(|service| Endpoint::parse(network.chain, Transport::HttpJsonrpc, service.url()))
        .collect::<Result<_, _>>()
        .expect("the services have valid urls");
    let connector = Arc::new(HttpConnector::new(http, Arc::new(*network)));
    let pool = runtime.pool(network.chain, Transport::HttpJsonrpc, connector, endpoints);
    let node = PooledNode::new(network, Arc::new(pool), Arc::<SystemClock>::clone(&clock))
        .expect("a node over the services");
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter = EvmAdapter::builder(network, Arc::new(node), cursors, clock)
        .config(Setup::default().one_window().config)
        .build();
    adapter.set_watch_set(&[watched(7, network.chain, OWNER)]).await.expect("the owner is watched");
    adapter
}

async fn pass(adapter: &EvmAdapter) -> FakeEventSink {
    let events = FakeEventSink::new();
    adapter
        .sync(SystemClock.deadline_in(Duration::from_secs(20)), &events)
        .await
        .expect("the pass completes");
    events
}

fn synced(
    network: &EvmParams,
    head: u64,
    method: &str,
    params: &str,
) -> Result<String, &'static str> {
    match method {
        "eth_chainId" => Ok(quantity(u128::from(network.chain_id))),
        "eth_syncing" => Ok(String::from("false")),
        "eth_blockNumber" => Ok(quantity(u128::from(head))),
        _ => healthy(method, params),
    }
}

/// What one endpoint says of the owner.
#[derive(Debug)]
struct Said {
    nonce: AtomicU64,
    code: Mutex<&'static str>,
    /// Its newest state is from before the code came. A gateway can give each call to another node.
    is_behind: AtomicBool,
}

impl Said {
    fn new(nonce: u64, code: &'static str) -> Arc<Self> {
        let is_behind = AtomicBool::new(false);
        Arc::new(Self { nonce: AtomicU64::new(nonce), code: Mutex::new(code), is_behind })
    }

    async fn serve(self: &Arc<Self>, clock: &Arc<FakeClock>) -> LoopbackHttp {
        let (said, clock) = (Arc::clone(self), Arc::<FakeClock>::clone(clock));
        rpc_service(move |method, params| match method {
            "eth_call" if params.contains(BLOCK_TIME) => {
                let now_secs = clock.now_secs().expect("the time");
                Ok(word(u128::try_from(now_secs).expect("a time after 1970")))
            }
            "eth_getTransactionCount" => {
                Ok(quantity(u128::from(said.nonce.load(Ordering::SeqCst))))
            }
            "eth_getCode" if params.contains("latest") && said.is_behind.load(Ordering::SeqCst) => {
                Ok(format!("\"{NO_CODE}\""))
            }
            "eth_getCode" => Ok(format!("\"{}\"", said.code.lock())),
            _ => healthy(method, params),
        })
        .await
    }
}

const NO_CODE: &str = "0x";
const DELEGATED: &str = "0xef010063c0c19a282a1b52b07dd5a65b58948a07dae32b";

async fn watching(services: &[&LoopbackHttp], clock: &Arc<FakeClock>) -> EvmAdapter {
    let urls: Vec<&str> = services.iter().map(|service| service.url()).collect();
    let as_clock = || Arc::<FakeClock>::clone(clock);
    let pool = test_util::http_pool(ChainId::Ethereum, Transport::HttpJsonrpc, as_clock(), &urls);
    let node = PooledNode::new(ETHEREUM, pool, as_clock()).expect("a node over the services");
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter = EvmAdapter::builder(ETHEREUM, Arc::new(node), cursors, as_clock())
        .config(Setup::default().one_window().config)
        .build();
    let owner = watched(7, ChainId::Ethereum, OWNER);
    adapter.set_watch_set(&[owner]).await.expect("the owner is watched");
    adapter
}

async fn told(adapter: &EvmAdapter, clock: &FakeClock) -> Vec<(i64, AddressControl)> {
    clock.advance(Duration::from_mins(10));
    let events = FakeEventSink::new();
    let deadline = clock.deadline_in(Duration::from_secs(20));
    adapter.sync(deadline, &events).await.expect("the pass completes");
    controls(&events.drain())
}

/// One of the two endpoints can lie.
#[tokio::test]
async fn a_delegated_address_is_told_once_two_endpoints_say_so_and_so_is_its_end() {
    use AddressControl::{Shared, Sole};
    let clock = Arc::new(FakeClock::default());
    let said = [Said::new(0, NO_CODE), Said::new(0, NO_CODE)];
    let services = [said[0].serve(&clock).await, said[1].serve(&clock).await];
    let adapter = watching(&[&services[0], &services[1]], &clock).await;
    for (codes, expected) in [
        ([NO_CODE, NO_CODE], &[(7, Sole)][..]),
        ([DELEGATED, NO_CODE], &[]),
        ([NO_CODE, DELEGATED], &[]),
        ([DELEGATED, DELEGATED], &[(7, Shared)]),
        ([NO_CODE, DELEGATED], &[]),
        ([DELEGATED, NO_CODE], &[]),
        ([NO_CODE, NO_CODE], &[(7, Sole)]),
    ] {
        for (said, code) in said.iter().zip(codes) {
            said.nonce.fetch_add(1, Ordering::SeqCst);
            *said.code.lock() = code;
        }
        assert_eq!(told(&adapter, &clock).await, expected, "{codes:?}");
    }
}

#[tokio::test]
async fn an_address_that_one_endpoint_alone_calls_delegated_raises_nothing() {
    let clock = Arc::new(FakeClock::default());
    let only = Said::new(3, DELEGATED).serve(&clock).await;
    let adapter = watching(&[&only], &clock).await;
    for _ in 0..3u8 {
        assert_eq!(told(&adapter, &clock).await, []);
    }
}

/// A delegation is set and cleared at a nonce of its account.
#[tokio::test]
async fn the_code_of_an_address_is_read_again_only_after_its_nonce_moved() {
    let clock = Arc::new(FakeClock::default());
    let said = Said::new(0, NO_CODE);
    let services = [said.serve(&clock).await, said.serve(&clock).await];
    let adapter = watching(&[&services[0], &services[1]], &clock).await;
    let mut code_reads = Vec::new();
    for (nonce, code) in [(0, NO_CODE), (1, NO_CODE), (2, DELEGATED), (3, DELEGATED)] {
        said.nonce.store(nonce, Ordering::SeqCst);
        *said.code.lock() = code;
        for _ in 0..3u8 {
            told(&adapter, &clock).await;
        }
        let methods = services.iter().flat_map(asked);
        code_reads.push(methods.filter(|method| method == "eth_getCode").count());
    }
    assert_eq!(code_reads, [0, 1, 3, 4], "a change is asked of a second endpoint");
}

#[tokio::test]
async fn a_delegation_that_the_newest_state_of_a_node_lacks_is_not_missed() {
    let clock = Arc::new(FakeClock::default());
    let said = Said::new(1, NO_CODE);
    let services = [said.serve(&clock).await, said.serve(&clock).await];
    let adapter = watching(&[&services[0], &services[1]], &clock).await;
    assert_eq!(told(&adapter, &clock).await, [(7, AddressControl::Sole)]);
    said.nonce.store(2, Ordering::SeqCst);
    *said.code.lock() = DELEGATED;
    said.is_behind.store(true, Ordering::SeqCst);
    assert_eq!(told(&adapter, &clock).await, [], "no second endpoint has it yet");
    said.is_behind.store(false, Ordering::SeqCst);
    assert_eq!(told(&adapter, &clock).await, [(7, AddressControl::Shared)]);
}

#[tokio::test]
async fn a_host_that_refuses_the_code_stays_up_for_the_balances() {
    let clock = Arc::new(FakeClock::default());
    let now = u128::try_from(clock.now_secs().expect("the time")).expect("a time after 1970");
    let refusing = rpc_service(move |method, params| match method {
        "eth_call" if params.contains(BLOCK_TIME) => Ok(word(now)),
        "eth_getTransactionCount" => Ok(quantity(1)),
        "eth_getCode" => Err("not on this plan"),
        _ => healthy(method, params),
    })
    .await;
    let adapter = watching(&[&refusing], &clock).await;
    let events = FakeEventSink::new();
    let deadline = clock.deadline_in(Duration::from_secs(20));
    for _ in 0..2u8 {
        let pass = timeout(Duration::from_secs(5), adapter.sync(deadline, &events));
        pass.await.expect("no wait for the host to recover").expect("the pass completes");
        assert_eq!(native_of(&events), Some(5 * ETH));
    }
}

/// Geth reports block zero until its first sync is done: go-ethereum issue 2936.
#[tokio::test]
async fn bug_an_endpoint_still_on_its_first_sync_is_passed_over_for_the_next() {
    let syncing = rpc_service(|method, params| match method {
        "eth_syncing" => Ok(format!(
            r#"{{"startingBlock":"0x0","currentBlock":"0x0","highestBlock":{TIP_HEX}}}"#
        )),
        "eth_blockNumber" | "eth_getBalance" => Ok(quantity(0)),
        "eth_call" => Ok(String::from(r#""0x""#)),
        _ => synced(ETHEREUM, 0, method, params),
    })
    .await;
    let current = rpc_service(|method, params| synced(ETHEREUM, TIP, method, params)).await;
    let adapter = following(ETHEREUM, &[&syncing, &current]).await;
    assert_eq!(
        native_of(&pass(&adapter).await),
        Some(5 * ETH),
        "a node on block zero has none of the chain, and the next endpoint has all of it"
    );
}

/// Geth goes on answering at the last block it saw when its consensus client dies.
fn stuck(age_secs: u64, method: &str, params: &str) -> Result<String, &'static str> {
    match method {
        "eth_call" if params.contains(BLOCK_TIME) => Ok(made_ago(age_secs)),
        "eth_getBalance" => Ok(quantity(ETH)),
        "eth_call" if params.contains("0x82ad56cb") => {
            let calls = params.matches("70a08231").count() + params.matches("4d2301cc").count();
            Ok(aggregate(&vec![Some(ETH); calls]))
        }
        "eth_feeHistory" => Ok(fixture("fee_history.json", "empty_blocks")),
        _ => sending(TIP - 1_000, method, params),
    }
}

/// Serves what a send needs besides.
fn sending(head: u64, method: &str, params: &str) -> Result<String, &'static str> {
    match method {
        "eth_estimateGas" => Ok(quantity(21_000)),
        "eth_feeHistory" => Ok(fixture("fee_history.json", "result")),
        "eth_sendRawTransaction" => Ok(format!("\"0x{}\"", "ab".repeat(32))),
        "eth_getTransactionReceipt" | "eth_getTransactionByHash" => Ok(String::from("null")),
        _ => synced(ETHEREUM, head, method, params),
    }
}

fn asked(service: &LoopbackHttp) -> Vec<String> {
    let methods = |body: &str| -> Vec<String> {
        let body: Value = serde_json::from_str(body).expect("a json-rpc request");
        let calls = body.as_array().cloned().unwrap_or_else(|| vec![body]);
        calls
            .iter()
            .map(|call| call["method"].as_str().expect("a named method").to_owned())
            .filter(|method| method != "eth_chainId")
            .collect()
    };
    service.requests().iter().flat_map(|request| methods(&request.body)).collect()
}

async fn signer(adapter: &EvmAdapter) {
    let owner = watched(7, ChainId::Ethereum, SIGNER);
    adapter.set_watch_set(&[owner]).await.expect("the signer is watched");
}

fn native_of(events: &FakeEventSink) -> Option<u128> {
    balances(&events.drain())
        .into_iter()
        .rfind(|(_, asset, _)| *asset == ETHEREUM.native())
        .map(|(_, _, balance)| balance.base_units())
}

#[tokio::test]
async fn an_op_stack_quote_takes_two_requests() {
    let service = rpc_service(|method, params| match method {
        "eth_estimateGas" | "eth_feeHistory" => sending(TIP, method, params),
        _ => synced(BASE, TIP, method, params),
    })
    .await;
    let adapter = following(BASE, &[&service]).await;
    adapter.quote_fee(&request(PEER, BASE.native(), ETH)).await.expect("a quote");
    let requests = service.requests();
    let sent = requests.iter().filter(|request| !request.body.contains("eth_chainId")).count();
    assert_eq!(sent, 2, "{requests:?}");
}

#[tokio::test]
async fn a_payment_that_reverts_on_the_op_stack_is_refused_as_one_that_would_fail() {
    let service = rpc_service(|method, params| match method {
        "eth_estimateGas" => Err("execution reverted"),
        "eth_feeHistory" => sending(TIP, method, params),
        _ => synced(BASE, TIP, method, params),
    })
    .await;
    let adapter = following(BASE, &[&service]).await;
    let quote = adapter.quote_fee(&request(PEER, BASE.native(), ETH)).await;
    assert!(matches!(quote, Err(ChainError::InvalidInput { .. })), "{quote:?}");
}

const OLD_TIP: &str = "No endpoint has a block from the last two minutes";

#[tokio::test]
async fn bug_an_endpoint_stuck_on_an_old_block_is_asked_last_for_everything() {
    let old = rpc_service(|method, params| stuck(3_600, method, params)).await;
    let current = rpc_service(|method, params| sending(TIP, method, params)).await;
    let adapter = following(ETHEREUM, &[&old, &current]).await;
    signer(&adapter).await;

    let events = FakeEventSink::new();
    let deadline = SystemClock.deadline_in(Duration::from_secs(20));
    let progress = adapter.sync(deadline, &events).await.expect("the pass completes");
    assert_eq!(progress.tip_height, Some(TIP));
    assert_eq!(native_of(&events), Some(5 * ETH), "the balance of the current block");

    let unsigned = adapter.build_tx(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
    let details = &unsigned.preview.details;
    assert_eq!(detail(details, "Base fee"), "12 gwei", "the fee of the current block");
    let warnings = &unsigned.preview.warnings;
    assert!(warnings.iter().all(|warning| !warning.message.contains(OLD_TIP)), "{warnings:?}");
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    adapter.broadcast(&signed).await.expect("the payment goes out");
    pass(&adapter).await;
    assert_eq!(
        asked(&old),
        ["eth_blockNumber", "eth_call"],
        "it is asked how old its tip is and nothing more"
    );
}

#[tokio::test]
async fn endpoints_that_are_all_old_are_still_used_and_the_preview_says_so() {
    let older = rpc_service(|method, params| stuck(86_400, method, params)).await;
    let newer = rpc_service(|method, params| match method {
        "eth_call" if params.contains(BLOCK_TIME) => Ok(made_ago(600)),
        _ => sending(TIP, method, params),
    })
    .await;
    let adapter = following(ETHEREUM, &[&older, &newer]).await;
    signer(&adapter).await;
    for _ in 0..3 {
        assert_eq!(native_of(&pass(&adapter).await), Some(5 * ETH), "the newest one is used");
    }
    assert_eq!(asked(&older).len(), 2, "one look is enough");

    let unsigned = adapter.build_tx(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
    let warnings = &unsigned.preview.warnings;
    assert!(warnings.iter().any(|warning| warning.message.contains(OLD_TIP)), "{warnings:?}");
}

/// With the clock of this machine wrong, every block looks old.
#[tokio::test]
async fn endpoints_that_look_equally_old_are_not_all_asked_each_time() {
    let answer = |method: &str, params: &str| match method {
        "eth_call" if params.contains(BLOCK_TIME) => Ok(made_ago(3_600)),
        _ => synced(ETHEREUM, TIP, method, params),
    };
    let first = rpc_service(answer).await;
    let second = rpc_service(answer).await;
    let adapter = following(ETHEREUM, &[&first, &second]).await;
    pass(&adapter).await;
    let services = [&first, &second];
    let looked = services.map(|service| asked(service).len());
    for _ in 0..3 {
        pass(&adapter).await;
    }
    let idle =
        services.iter().zip(looked).filter(|(service, known)| asked(service).len() == *known);
    assert_eq!(idle.count(), 1, "either is as good as the other");
}

/// The BNB Chain data seeds answer their limit with HTTP 200, and Pocket Network has a code of its
/// own.
#[tokio::test]
async fn bug_a_broadcast_one_host_limits_goes_to_the_next() {
    for code in [-32_005, -32_097] {
        let limited = refusing("eth_sendRawTransaction", code, "limit exceeded").await;
        let open = rpc_service(|method, params| sending(TIP, method, params)).await;
        let adapter = following(ETHEREUM, &[&limited, &open]).await;
        signer(&adapter).await;
        let unsigned = adapter.build_tx(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
        let sent = adapter.broadcast(&signed).await;
        assert!(sent.is_ok(), "{code}: no node took it, and the next host would: {sent:?}");
        assert_eq!(asked(&open).last().map(String::as_str), Some("eth_sendRawTransaction"));
    }
}

/// A stored nonce can be wrong, so it only says when to ask again.
#[tokio::test]
async fn a_nonce_below_the_judged_one_is_asked_for_again_and_taken_when_all_agree() {
    let counted = [Arc::new(AtomicU64::new(13)), Arc::new(AtomicU64::new(13))];
    let service = |count: &Arc<AtomicU64>| {
        let count = Arc::clone(count);
        rpc_service(move |method, params| match method {
            "eth_getTransactionCount" => Ok(quantity(u128::from(count.load(Ordering::SeqCst)))),
            _ => sending(TIP, method, params),
        })
    };
    let first = service(&counted[0]).await;
    let second = service(&counted[1]).await;
    let adapter = following(ETHEREUM, &[&first, &second]).await;
    pass(&adapter).await;

    for (first_count, second_count, expected) in [(12, 13, "13"), (12, 12, "12")] {
        counted[0].store(first_count, Ordering::SeqCst);
        counted[1].store(second_count, Ordering::SeqCst);
        let unsigned = adapter.build_tx(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
        assert_eq!(detail(&unsigned.preview.details, "Nonce"), expected);
        adapter.pending_tracker().expect("a tracker").discard(&unsigned).await.unwrap();
    }
}

async fn refusing(refused: &'static str, code: i64, message: &'static str) -> LoopbackHttp {
    LoopbackHttp::json_rpc(move |method, params| {
        if method == refused {
            return Err((code, message));
        }
        let answered = sending(TIP, method, &params.to_string());
        let answered = answered.map_err(|message| (-32_000, message))?;
        Ok(serde_json::from_str(&answered).expect("a result is json"))
    })
    .await
    .expect("the loopback service starts")
}

/// Answers any request that holds `refused` with an HTTP status alone.
async fn refusing_by_status(
    network: &'static EvmParams,
    refused: &'static str,
    status: &'static str,
) -> LoopbackHttp {
    LoopbackHttp::start(move |request| {
        if request.body.contains(refused) {
            return (status, String::new());
        }
        let respond = |call: &Value| {
            let method = call["method"].as_str().expect("a named method");
            let params = call["params"].to_string();
            let answered = match method {
                "eth_chainId" => quantity(u128::from(network.chain_id)),
                _ => sending(TIP, method, &params).expect("a served method"),
            };
            let result: Value = serde_json::from_str(&answered).expect("a result is json");
            serde_json::json!({ "jsonrpc": "2.0", "id": call["id"], "result": result })
        };
        let asked: Value = serde_json::from_str(&request.body).expect("a json-rpc request");
        let body: Value = asked
            .as_array()
            .map_or_else(|| respond(&asked), |calls| calls.iter().map(respond).collect());
        ("200 OK", body.to_string())
    })
    .await
    .expect("the loopback service starts")
}

#[tokio::test]
async fn bug_a_host_without_a_method_does_not_stop_a_quote() {
    for code in [-32_601, -32_600, -32_602] {
        let lacking = refusing("eth_feeHistory", code, "the method does not exist").await;
        let whole = rpc_service(|method, params| sending(TIP, method, params)).await;
        let adapter = following(ETHEREUM, &[&lacking, &whole]).await;
        let quote = adapter.quote_fee(&request(PEER, ETHEREUM.native(), ETH)).await;
        assert!(quote.is_ok(), "{code}: the next host has the method: {quote:?}");
        assert!(
            asked(&whole).contains(&String::from("eth_feeHistory")),
            "{code}: {:?}",
            asked(&whole)
        );
    }
}

async fn sent_through(adapter: &EvmAdapter, nonce: Option<u64>) -> SignedTx {
    signer(adapter).await;
    let payment = TxRequest { nonce, ..request(PEER, ETHEREUM.native(), ETH) };
    let unsigned = adapter.build_tx(&payment).await.expect("the payment builds");
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).expect("the payment signs");
    adapter.broadcast(&signed).await.expect("the payment goes out");
    signed
}

/// `PublicNode` does this with every receipt.
#[tokio::test]
async fn bug_a_host_that_refuses_receipts_keeps_its_rank_for_balances() {
    let refusing = refusing_by_status(ETHEREUM, "eth_getTransactionReceipt", "403 Forbidden").await;
    let other = rpc_service(|method, params| sending(TIP, method, params)).await;
    let adapter = following(ETHEREUM, &[&refusing, &other]).await;
    sent_through(&adapter, None).await;

    // One failed request doesn't move an endpoint down.
    for _ in 0..6 {
        pass(&adapter).await;
    }
    let elsewhere = asked(&other);
    assert!(elsewhere.contains(&String::from("eth_getTransactionReceipt")), "{elsewhere:?}");
    assert!(
        !elsewhere.contains(&String::from("eth_call")),
        "the balances come from the first host: {elsewhere:?}"
    );
}

fn token_payment(token: TokenId, block: u64) -> Value {
    let logs: Value = serde_json::from_str(&fixture("get_logs.json", "result")).expect("logs");
    let mut paid = logs[0].clone();
    paid["address"] = Value::String(token.contract().to_owned());
    paid["blockNumber"] = Value::String(format!("{block:#x}"));
    paid
}

/// `QuickNode`'s free plan serves five blocks of logs, and an endpoint the user adds is asked
/// before the shipped ones.
#[tokio::test]
async fn bug_a_window_one_host_finds_too_wide_is_read_from_the_next() {
    const PAID_AT: u64 = TIP - 400;
    let narrow = refusing_by_status(POLYGON, "eth_getLogs", "413 Payload Too Large").await;
    let wide = rpc_service(|method, params| match method {
        "eth_getLogs" => {
            let window = quoted_height(params, "fromBlock")..=quoted_height(params, "toBlock");
            let paid = token_payment(TokenId::UsdcPolygon, PAID_AT);
            Ok(if window.contains(&PAID_AT) { format!("[{paid}]") } else { String::from("[]") })
        }
        _ => synced(POLYGON, TIP, method, params),
    })
    .await;
    let adapter = following(POLYGON, &[&narrow, &wide]).await;
    let recorded = pass(&adapter).await.records();
    assert!(
        recorded.iter().any(|record| record.height.value() == Some(PAID_AT)),
        "the second host serves the whole window: {recorded:?}"
    );
}

#[tokio::test]
async fn a_window_every_host_finds_too_wide_is_narrowed() {
    let read_to = Arc::new(AtomicU64::new(0));
    let widest = |blocks: u64| {
        let read_to = Arc::clone(&read_to);
        rpc_service(move |method, params| match method {
            "eth_getLogs" => {
                let from = quoted_height(params, "fromBlock");
                let to = quoted_height(params, "toBlock");
                if to - from >= blocks {
                    return Err("block range is too large");
                }
                read_to.fetch_max(to, Ordering::Relaxed);
                Ok("[]".into())
            }
            _ => synced(BASE, TIP, method, params),
        })
    };
    let (first, second) = (widest(2_500).await, widest(5_000).await);
    let adapter = following(BASE, &[&first, &second]).await;
    let events = FakeEventSink::new();
    let deadline = SystemClock.deadline_in(Duration::from_secs(20));
    adapter.sync(deadline, &events).await.expect("the pass completes");
    assert_eq!(read_to.load(Ordering::Relaxed), TIP, "the second host serves half the width");
}

/// Reth's full node keeps a transaction for longer than its receipt.
#[tokio::test]
async fn a_receipt_one_host_pruned_is_asked_of_the_others() {
    const MINED_AT: u64 = TIP - 20_000;
    let txid_in = |params: &str| {
        let [txid]: [String; 1] = serde_json::from_str(params).expect("one txid");
        txid
    };
    let pruned = rpc_service(move |method, params| match method {
        "eth_getTransactionByHash" => {
            let txid = txid_in(params);
            Ok(format!(r#"{{"hash":"{txid}","blockNumber":"{MINED_AT:#x}"}}"#))
        }
        "eth_getTransactionCount" => Ok(quantity(1)),
        _ => sending(TIP, method, params),
    })
    .await;
    let whole = rpc_service(move |method, params| match method {
        "eth_getTransactionReceipt" => {
            let landed = receipt_for(&txid_in(params), MINED_AT);
            Ok(landed.replacen(r#""status":"0x1""#, r#""status":"0x0""#, 1))
        }
        _ => sending(TIP, method, params),
    })
    .await;
    let cases: [(&[&LoopbackHttp], TxOutcome); 2] =
        [(&[&pruned, &whole], TxOutcome::Failed), (&[&pruned], TxOutcome::Unknown)];
    for (services, outcome) in cases {
        let adapter = following(ETHEREUM, services).await;
        let signed = sent_through(&adapter, Some(0)).await;
        let records = pass(&adapter).await.records();
        let sent = records.iter().find(|record| record.txid == signed.txid);
        assert_eq!(sent.map(|record| record.outcome), Some(outcome), "{records:?}");
    }
}

fn quoted_height(params: &str, bound: &str) -> u64 {
    let filter: Value = serde_json::from_str(params).expect("a log query");
    let text = filter[0][bound].as_str().expect("a bound").trim_start_matches("0x");
    u64::from_str_radix(text, 16).expect("a block height")
}

/// A gateway that gives each call of a batch to a node of its own pairs the height of one with the
/// logs of another.
#[tokio::test]
async fn bug_a_transfer_missing_from_a_node_behind_the_reported_height_is_read_again() {
    const PAID_AT: u64 = TIP - 20;
    let tip = Arc::new(AtomicU64::new(TIP));
    let newest = Arc::clone(&tip);
    let split = rpc_service(move |method, params| {
        let head = newest.load(Ordering::SeqCst);
        if method != "eth_getLogs" {
            return synced(BASE, head, method, params);
        }
        let served = if head == TIP { TIP - 30 } else { head };
        let window =
            quoted_height(params, "fromBlock")..=quoted_height(params, "toBlock").min(served);
        let paid = token_payment(TokenId::UsdcBase, PAID_AT);
        Ok(if window.contains(&PAID_AT) { format!("[{paid}]") } else { String::from("[]") })
    })
    .await;
    let adapter = following(BASE, &[&split]).await;
    assert!(pass(&adapter).await.records().is_empty(), "the node behind the logs lacks the block");
    tip.store(TIP + 30, Ordering::SeqCst);
    let recorded = pass(&adapter).await.records();
    assert!(
        recorded.iter().any(|record| record.height.value() == Some(PAID_AT)),
        "nothing asks for block {PAID_AT} again: {recorded:?}"
    );
}

/// A few nodes behind Pocket Network's gateway, which Jelly ships, answer a window that ends past
/// their head with the logs they have, not an error.
#[tokio::test]
async fn bug_a_transfer_the_node_asked_for_logs_had_not_reached_is_still_recorded() {
    const PAID_AT: u64 = TIP - 400;
    assert!(TIP - PAID_AT > BASE.rescan_overlap_blocks(), "the overlap alone would find it");
    let paid = token_payment(TokenId::UsdcBase, PAID_AT);

    let tip = Arc::new(AtomicU64::new(TIP));
    let (newest, reached) = (Arc::clone(&tip), Arc::clone(&tip));
    let current = rpc_service(move |method, params| match method {
        "eth_getLogs" => Err("limit exceeded"),
        _ => synced(BASE, newest.load(Ordering::SeqCst), method, params),
    })
    .await;
    let trailing = rpc_service(move |method, params| {
        let head = match reached.load(Ordering::SeqCst) {
            TIP => PAID_AT - 4,
            caught_up => caught_up,
        };
        if method != "eth_getLogs" {
            return synced(BASE, head, method, params);
        }
        let window =
            quoted_height(params, "fromBlock")..=quoted_height(params, "toBlock").min(head);
        Ok(if window.contains(&PAID_AT) { format!("[{paid}]") } else { String::from("[]") })
    })
    .await;

    let adapter = following(BASE, &[&current, &trailing]).await;
    let mut recorded = pass(&adapter).await.records();
    for ahead in [5, 10, 15] {
        tip.store(TIP + ahead, Ordering::SeqCst);
        recorded.extend(pass(&adapter).await.records());
    }
    assert!(
        recorded.iter().any(|record| record.height.value() == Some(PAID_AT)),
        "the node was four blocks short of the payment, and nothing asks for block {PAID_AT} \
         again: {recorded:?}"
    );
}

#[tokio::test]
async fn bug_unwrapped_ether_reads_as_weth_that_left() {
    const WITHDRAWAL: &str = "0x7fcf532c15f0a6db0bd6d0e038bea71d30d808c7d98cb3bf7268a95bf5081b65";
    let unwrapped = serde_json::json!([{
        "address": TokenId::WethBase.contract(),
        "topics": [WITHDRAWAL, format!("0x{:0>64}", OWNER.trim_start_matches("0x"))],
        "data": word(2 * ETH).trim_matches('"'),
        "blockNumber": format!("{:#x}", TIP - 100),
        "transactionHash": format!("0x{}", "d5".repeat(32)),
        "logIndex": "0x7",
        "removed": false,
    }]);
    let service = rpc_service(move |method, params| match method {
        "eth_getLogs" if params.contains(WITHDRAWAL) => Ok(unwrapped.to_string()),
        _ => synced(BASE, TIP, method, params),
    })
    .await;
    let adapter = following(BASE, &[&service]).await;
    let left: Vec<(TxDirection, u128)> = pass(&adapter)
        .await
        .records()
        .iter()
        .filter(|record| record.asset == AssetId::Token(TokenId::WethBase.into()))
        .map(|record| (record.direction, record.amount.base_units()))
        .collect();
    assert_eq!(
        left,
        [(TxDirection::Outgoing, 2 * ETH)],
        "two WETH left the balance and no record says so"
    );
}
