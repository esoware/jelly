use std::collections::BTreeMap;
use std::sync::Arc;

use jelly_core::{
    BuildError, BuildRequest, ChainId, KeyKind, KeyMaterial, Transport, test_util::build_request,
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
