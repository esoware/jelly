use std::sync::Arc;
use std::time::Duration;

use jelly_avalanche::{PARAMS, SPEC, build};
use jelly_core::{
    ChainEntry, ChainId, Clock as _, SystemClock,
    test_util::{FakeEventSink, MemoryPinStore, WatchedAddressBuilder},
};
use jelly_evm::{EvmCodec, EvmEntry, test_util::build_request_with_key};
use jelly_net::{
    Network,
    test_util::{LoopbackHttp, ServedRequest},
};
use serde_json::{Value, json};

/// A payment on the C-Chain's first day, 23 September 2020.
const TXID: &str = "0xf2842bb5762dced8c3ea4995fef202b719d909a325698b9a5aab9a6655c8fed4";
const BLOCK: u64 = 5;
const PAYEE: &str = "0xB8b5A87d1C05676F1F966Da49151fA54DbE68c33";

fn node(request: &ServedRequest) -> (&'static str, String) {
    let answer = |call: &Value| {
        let result = match call["method"].as_str().expect("a method name") {
            "eth_chainId" => "0xa86a",
            "eth_blockNumber" => "0x632bbd3",
            // No Multicall3, so the balances come in a batch.
            "eth_call" => "0x",
            _ => "0x1",
        };
        json!({ "jsonrpc": "2.0", "id": call["id"], "result": result })
    };
    let asked: Value = serde_json::from_str(&request.body).expect("a json-rpc request");
    let body: Value =
        asked.as_array().map_or_else(|| answer(&asked), |calls| calls.iter().map(answer).collect());
    ("200 OK", body.to_string())
}

/// Answers as Routescan does, which leaves out what is below `startblock`.
fn history_service(request: &ServedRequest) -> (&'static str, String) {
    let param = |name: &str| {
        request
            .head
            .split(['?', '&', ' '])
            .find_map(|pair| pair.strip_prefix(name))
            .expect("every history request names it")
    };
    let start: u64 = param("startblock=").parse().expect("a block height");
    let rows = if param("action=") == "txlist" && start <= BLOCK {
        json!([{
            "blockNumber": BLOCK.to_string(),
            "timeStamp": "1600866891",
            "hash": TXID,
            "from": "0xfa76df8588c1033b671d1861e0e5bde3c26040c7",
            "to": PAYEE,
            "value": "100000000000000000",
            "gasUsed": "21000",
            "gasPrice": "470000000000",
            "isError": "0",
        }])
    } else {
        json!([])
    };
    ("200 OK", json!({ "status": "1", "message": "OK", "result": rows }).to_string())
}

#[tokio::test]
async fn bug_avax_received_before_the_oldest_listed_token_is_in_the_history() {
    let rpc = LoopbackHttp::start(node).await.unwrap();
    let history = LoopbackHttp::start(history_service).await.unwrap();
    let endpoints = json!({
        "chain": SPEC.chain,
        "endpoints": [
            { "url": rpc.url(), "transport": "http_jsonrpc" },
            { "url": history.url(), "transport": "history_api" },
        ],
    });
    let entry: &dyn ChainEntry = Box::leak(Box::new(EvmEntry {
        spec: &SPEC,
        params: &PARAMS,
        codec: const { &EvmCodec::new(SPEC.chain) },
        default_endpoints: endpoints.to_string().leak(),
    }));
    let network = Network::start(
        Arc::new(SystemClock),
        Arc::new(MemoryPinStore::new()),
        None,
        Box::leak(Box::new([entry])),
    )
    .unwrap();
    let adapter = build(&network, &build_request_with_key(ChainId::Avalanche, "")).await.unwrap();
    let watched = WatchedAddressBuilder::new(1, ChainId::Avalanche, PAYEE).build();
    adapter.set_watch_set(&[watched]).await.unwrap();

    let events = FakeEventSink::new();
    let deadline = SystemClock.deadline_in(Duration::from_secs(30));
    let progress = adapter.sync(deadline, &events).await.unwrap();

    assert!(progress.is_history_complete, "one pass should read the whole history: {progress:?}");
    let txids: Vec<String> =
        events.records().iter().map(|record| record.txid.value().to_owned()).collect();
    assert_eq!(txids, [TXID], "the history should hold the payment the service lists");
}
