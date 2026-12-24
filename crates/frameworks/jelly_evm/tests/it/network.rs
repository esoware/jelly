use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CustomToken, SystemClock,
    test_util::{FakeEventSink, MemoryCursorStore, balances},
};
use jelly_evm::{EvmAdapter, EvmError, PooledNode};
use jelly_net::test_util::LoopbackHttp;
use serde_json::Value;

use crate::common::{
    BSC, ETH, ETHEREUM, Harness, NETWORKS, OWNER, PEER, Setup, TIP_HEX, aggregate, http_pool,
    http_pool_on, quantity, request, watched, word,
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

    let empty = http_pool(ChainId::Ethereum, &[]);
    assert!(
        PooledNode::new(ETHEREUM, empty).is_err(),
        "a pool with no endpoint cannot reach anything"
    );

    PooledNode::new(BSC, bsc).unwrap();
}

#[tokio::test]
async fn an_adapter_reports_the_chain_of_the_network_it_was_built_for() {
    for network in NETWORKS {
        let harness = Harness::new(Setup::on(network));
        assert_eq!(harness.adapter.chain(), network.chain);
        assert_eq!(harness.adapter.in_flight(), 0);
        let rendered = format!("{:?}", harness.adapter);
        assert!(rendered.contains(&format!("chain: {:?}", network.chain)), "{rendered}");
    }
}

#[tokio::test]
async fn a_watch_set_from_the_other_evm_network_is_refused() {
    let harness = Harness::new(Setup::on(ETHEREUM));
    let foreign = watched(1, ChainId::Bsc, OWNER);
    let error = harness.watch(&[foreign]).await.expect_err("the other network");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}

#[tokio::test]
async fn one_address_is_valid_on_both_networks_and_the_asset_is_not() {
    for (network, other) in [(ETHEREUM, BSC), (BSC, ETHEREUM)] {
        let harness = Harness::new(Setup::on(network));
        let row = watched(7, network.chain, OWNER);
        harness.watch(from_ref(&row)).await.unwrap();

        let mut foreign = request(PEER, AssetId::Native(other.chain), 1);
        foreign.from_address_ids = vec![row.id];
        let error =
            harness.adapter.quote_fee(&foreign).await.expect_err("the other network's coin");
        assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
        assert!(harness.node.calls().is_empty(), "nothing was asked of the node");
    }
}

/// Answers each JSON-RPC call with a result, or with an error message.
async fn rpc_service(
    answer: impl Fn(&str, &str) -> Result<String, &'static str> + Send + 'static,
) -> LoopbackHttp {
    LoopbackHttp::start(move |request| {
        let respond = |call: &Value| {
            let method = call["method"].as_str().expect("a method");
            let body = match answer(method, &call["params"].to_string()) {
                Ok(result) => format!(r#""result":{result}"#),
                Err(message) => format!(r#""error":{{"code":-32000,"message":"{message}"}}"#),
            };
            format!(r#"{{"jsonrpc":"2.0","id":{},{body}}}"#, call["id"])
        };
        let asked: Value = serde_json::from_str(&request.body).expect("a json-rpc request");
        let answered = match asked.as_array() {
            Some(calls) => {
                format!("[{}]", calls.iter().map(respond).collect::<Vec<_>>().join(","))
            }
            None => respond(&asked),
        };
        ("200 OK", answered)
    })
    .await
    .expect("the loopback service starts")
}

/// Every address holds five coins and nothing else has happened.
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

/// The native balance one pass over `services` reports, in the order the pool prefers them.
async fn native_balance(
    services: &[&LoopbackHttp],
    tokens: Vec<CustomToken>,
) -> Result<Option<u128>, ChainError> {
    let clock = Arc::new(SystemClock);
    let urls: Vec<&str> = services.iter().map(|service| service.url()).collect();
    let pool = http_pool_on(Arc::<SystemClock>::clone(&clock), ChainId::Ethereum, &urls);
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
    let native = balances(&events.drain())
        .into_iter()
        .find_map(|(_, asset, balance)| (asset == ETHEREUM.native()).then_some(balance));
    Ok(native.map(Amount::base_units))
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
