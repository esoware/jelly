use std::collections::BTreeMap;

use jelly_core::{BuildRequest, ChainId, KeyService, SecretText, Transport};
use jelly_evm::test_util::build_request_with_key;
use jelly_net::{Endpoint, ProbeFailure, ProbeReport, test_util::direct_network};
use jelly_optimism::{ENTRY, build, probe};

#[tokio::test]
async fn the_shipped_endpoints_build_an_adapter_without_indexed_history_under_a_blank_key() {
    let network = direct_network(&[ENTRY]);
    let adapter = build(&network, &build_request_with_key(ChainId::Optimism, "")).await.unwrap();
    assert_eq!(adapter.chain(), ChainId::Optimism);
    assert!(adapter.fee_bump().is_some());
    let rendered = format!("{adapter:?}");
    assert!(
        rendered.contains("indexed_history: false"),
        "a blank key means no service: {rendered}"
    );
}

#[tokio::test]
async fn an_etherscan_key_adds_indexed_history_and_another_services_key_does_not() {
    let network = direct_network(&[ENTRY]);
    let request = build_request_with_key(ChainId::Optimism, " a-key ");
    let adapter = build(&network, &request).await.unwrap();
    let rendered = format!("{adapter:?}");
    assert!(rendered.contains("indexed_history: true"), "{rendered}");
    assert!(!rendered.contains("a-key"), "the key is never printed: {rendered}");

    let other_service = BuildRequest {
        api_keys: BTreeMap::from([(KeyService::TronGrid, SecretText::new(String::from("a-key")))]),
        ..build_request_with_key(ChainId::Optimism, "")
    };
    let adapter = build(&network, &other_service).await.unwrap();
    assert!(format!("{adapter:?}").contains("indexed_history: false"), "a key is read per service");
}

#[tokio::test]
async fn a_probe_of_a_transport_the_chain_does_not_identify_asks_nothing() {
    let network = direct_network(&[ENTRY]);
    let endpoint = Endpoint::parse(
        ChainId::Optimism,
        Transport::HistoryApi,
        "https://api.etherscan.io/v2/api",
    )
    .unwrap();
    assert_eq!(
        probe(&network, &endpoint).await,
        ProbeReport::Unreachable { failure: ProbeFailure::NotProbed }
    );
}
