use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CustomToken, SystemClock, TokenId,
    Transport, TxDirection,
    test_util::{FakeEventSink, MemoryCursorStore, balances},
};
use jelly_evm::{EvmAdapter, EvmError, EvmParams, PooledNode};
use jelly_net::{
    Endpoint, HttpClient, HttpConnector, NetRuntime, PacerPolicy, test_util,
    test_util::LoopbackHttp,
};
use serde_json::Value;

use crate::common::{
    BASE, BSC, ETH, ETHEREUM, Harness, OWNER, Setup, TIP, TIP_HEX, aggregate, fixture, http_pool,
    quantity, watched, word,
};

#[test]
fn a_node_over_another_chains_pool_is_refused_at_construction() {
    let solana = http_pool(ChainId::Solana, &["https://one.example"]);
    assert!(matches!(
        PooledNode::new(ETHEREUM, solana),
        Err(EvmError::ForeignChain { chain: ChainId::Solana })
    ));

    let bsc = http_pool(ChainId::Bsc, &["https://one.example"]);
    assert!(matches!(
        PooledNode::new(ETHEREUM, Arc::clone(&bsc)),
        Err(EvmError::ForeignChain { chain: ChainId::Bsc })
    ));

    PooledNode::new(BSC, bsc).unwrap();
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

fn healthy(method: &str, params: &str) -> Result<String, &'static str> {
    Ok(match method {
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
    let node = PooledNode::new(ETHEREUM, pool).expect("a node over the services");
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
    let node = PooledNode::new(network, Arc::new(pool)).expect("a node over the services");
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
    let native = balances(&pass(&adapter).await.drain())
        .into_iter()
        .rfind(|(_, asset, _)| *asset == ETHEREUM.native())
        .map(|(_, _, balance)| balance.base_units());
    assert_eq!(
        native,
        Some(5 * ETH),
        "a node on block zero has none of the chain, and the next endpoint has all of it"
    );
}

fn quoted_height(params: &str, bound: &str) -> u64 {
    let filter: Value = serde_json::from_str(params).expect("a log query");
    let text = filter[0][bound].as_str().expect("a bound").trim_start_matches("0x");
    u64::from_str_radix(text, 16).expect("a block height")
}

/// A few nodes behind Pocket Network's gateway, which Jelly ships, answer a window that ends past
/// their head with the logs they have, not an error.
#[tokio::test]
async fn bug_a_transfer_the_node_asked_for_logs_had_not_reached_is_still_recorded() {
    const PAID_AT: u64 = TIP - 12;
    let mut paid: Value = serde_json::from_str(&fixture("get_logs.json", "result")).unwrap();
    let mut paid = paid[0].take();
    paid["address"] = Value::String(TokenId::UsdcBase.contract().to_owned());
    paid["blockNumber"] = Value::String(format!("{PAID_AT:#x}"));

    let tip = Arc::new(AtomicU64::new(TIP));
    let (newest, reached) = (Arc::clone(&tip), Arc::clone(&tip));
    let current = rpc_service(move |method, params| match method {
        "eth_getLogs" => Err("limit exceeded"),
        _ => synced(BASE, newest.load(Ordering::SeqCst), method, params),
    })
    .await;
    let trailing = rpc_service(move |method, params| {
        let head = match reached.load(Ordering::SeqCst) {
            TIP => TIP - 16,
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
        recorded.iter().any(|record| record.height == Some(PAID_AT)),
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
