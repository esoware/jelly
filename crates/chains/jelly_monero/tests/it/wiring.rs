use std::collections::BTreeMap;
use std::sync::Arc;

use jelly_core::{
    BuildError, BuildRequest, ChainId, KeyKind, KeyMaterial, Transport, test_util::build_request,
};
use jelly_monero::{ENTRY, build, probe};
use jelly_net::{
    Endpoint, Network, ProbeFailure, ProbeReport,
    test_util::{LoopbackHttp, direct_network},
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::common::hd_account;

const CHAIN: ChainId = ChainId::Monero;

fn network() -> Arc<Network> {
    direct_network(&[ENTRY])
}

fn request(account_key: Option<KeyMaterial>) -> BuildRequest {
    BuildRequest {
        restore_heights: BTreeMap::from([(CHAIN, 3_000_000)]),
        account_keys: account_key.map_or_default(|key| BTreeMap::from([(CHAIN, Arc::new(key))])),
        ..build_request(&[CHAIN])
    }
}

#[tokio::test]
async fn the_adapter_builds_from_the_account_key_and_the_curated_endpoints() {
    let adapter = build(&network(), &request(Some(hd_account(0)))).await.unwrap();
    assert_eq!(adapter.chain(), CHAIN);
}

#[tokio::test]
async fn a_wallet_without_the_account_key_has_no_adapter() {
    let refused = build(&network(), &request(None)).await;
    assert!(matches!(refused, Err(BuildError::NoKeys { chain: ChainId::Monero })));
}

#[tokio::test]
async fn an_account_key_of_another_kind_fails_the_build() {
    let other = KeyMaterial::new(KeyKind::Secp256k1, Zeroizing::new(vec![7; 32]));
    let refused = build(&network(), &request(Some(other))).await;
    assert!(matches!(refused, Err(BuildError::Failed(_))));
}

#[tokio::test]
async fn an_endpoint_on_a_transport_the_chain_does_not_use_is_not_probed() {
    let endpoint = Endpoint::parse(CHAIN, Transport::HttpJsonrpc, "https://node.invalid").unwrap();
    assert_eq!(
        probe(&network(), &endpoint).await,
        ProbeReport::Unreachable { failure: ProbeFailure::NotProbed }
    );
}

#[tokio::test]
async fn bug_a_daemon_of_another_chain_is_not_verified_as_monero() {
    // Wownero is a Monero fork whose daemon also reports `mainnet`. Monero's block zero is
    // 418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3.
    const WOWNERO_GENESIS: &str =
        "a3fd635dd5cb55700317783469ba749b5259f0eeac2420ab2c27eb3ff5ffdc5c";
    let server = LoopbackHttp::start(|request| {
        let call: Value = serde_json::from_str(&request.body).expect("a json request");
        let result = match call["method"].as_str() {
            Some("get_info") => json!({
                "status": "OK", "mainnet": true, "nettype": "mainnet", "height": 902_605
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
    let report = probe(&network(), &endpoint).await;
    assert!(
        !matches!(report, ProbeReport::Verified { .. }),
        "expected a daemon whose block zero is not Monero's to be refused, got {report:?}"
    );
}
