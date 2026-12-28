use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jelly_core::{
    BuildError, BuildRequest, ChainId, Deadline, EndpointOverride, KeyKind, KeyMaterial, Transport,
    test_util::{FakeEventSink, build_request, key_material},
};
use jelly_monero::{ENTRY, build, probe};
use jelly_net::{
    Endpoint, Network, ProbeReport,
    test_util::{LoopbackHttp, direct_network},
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

const CHAIN: ChainId = ChainId::Monero;

fn network() -> Arc<Network> {
    direct_network(&[ENTRY])
}

#[tokio::test]
async fn an_account_key_of_another_kind_fails_the_build() {
    let other = KeyMaterial::new(KeyKind::Secp256k1, Zeroizing::new(vec![7; 32]));
    let request = BuildRequest {
        account_keys: BTreeMap::from([(CHAIN, Arc::new(other))]),
        ..build_request(&[CHAIN])
    };
    let refused = build(&network(), &request).await;
    assert!(matches!(refused, Err(BuildError::Failed(_))));
}

/// The daemon has no blocks to give, so a scan that starts below its tip fails.
#[tokio::test]
async fn an_imported_account_is_scanned_from_the_first_ringct_block() {
    const FIRST_RINGCT_BLOCK: u64 = 1_220_516;
    const GENESIS: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";
    let server = LoopbackHttp::start(|request| {
        if request.path() == "/get_height" {
            let answer = json!({ "status": "OK", "height": FIRST_RINGCT_BLOCK });
            return ("200 OK", answer.to_string());
        }
        let call: Value = serde_json::from_str(&request.body).unwrap_or_default();
        let result = match call["method"].as_str() {
            Some("get_info") => json!({
                "status": "OK", "nettype": "mainnet", "height": FIRST_RINGCT_BLOCK,
                "target_height": 0, "synchronized": true
            }),
            Some("on_get_block_hash") => json!(GENESIS),
            _ => {
                let refused = json!({ "id": 0, "error": { "code": -32_700, "message": "" } });
                return ("200 OK", refused.to_string());
            }
        };
        let answer = json!({ "jsonrpc": "2.0", "id": call["id"], "result": result });
        ("200 OK", answer.to_string())
    })
    .await
    .unwrap();
    let account_key = Arc::new(key_material(KeyKind::MoneroSpend, 7));
    for (imported_accounts, is_reached) in
        [(BTreeSet::from([CHAIN]), true), (BTreeSet::new(), false)]
    {
        let network = network();
        let defaults = &network.registry().defaults(CHAIN).unwrap().endpoints;
        let disabled = defaults.iter().map(|endpoint| EndpointOverride {
            is_enabled: false,
            ..EndpointOverride::new(endpoint.url.clone())
        });
        let rows: Vec<_> =
            disabled.chain([EndpointOverride::new(server.url())]).map(|row| (CHAIN, row)).collect();
        assert!(network.registry().load_overrides(rows).is_empty());
        let request = BuildRequest {
            account_keys: BTreeMap::from([(CHAIN, Arc::clone(&account_key))]),
            imported_accounts,
            ..build_request(&[CHAIN])
        };
        let adapter = build(&network, &request).await.unwrap();
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(progress.is_history_complete, is_reached);
    }
}

#[tokio::test]
async fn bug_a_daemon_of_another_chain_is_not_verified_as_monero() {
    // Wownero is a Monero fork whose daemon also reports `mainnet`.
    const WOWNERO_GENESIS: &str =
        "a3fd635dd5cb55700317783469ba749b5259f0eeac2420ab2c27eb3ff5ffdc5c";
    let server = LoopbackHttp::start(|request| {
        let call: Value = serde_json::from_str(&request.body).expect("a json request");
        let result = match call["method"].as_str() {
            Some("get_info") => json!({
                "status": "OK", "mainnet": true, "nettype": "mainnet", "height": 902_605,
                "synchronized": true
            }),
            Some("on_get_block_hash") => json!(WOWNERO_GENESIS),
            _ => {
                let refused = json!({ "id": 0, "error": { "code": -32_700, "message": "" } });
                return ("200 OK", refused.to_string());
            }
        };
        let answer = json!({ "jsonrpc": "2.0", "id": call["id"], "result": result });
        ("200 OK", answer.to_string())
    })
    .await
    .unwrap();
    let endpoint = Endpoint::parse(CHAIN, Transport::MoneroRpc, server.url()).unwrap();
    assert_eq!(
        probe(&network(), &endpoint).await,
        ProbeReport::WrongNetwork,
        "a daemon whose block zero is not Monero's is refused"
    );
}
