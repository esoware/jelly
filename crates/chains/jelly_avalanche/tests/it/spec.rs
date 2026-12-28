use jelly_avalanche::{ENTRY, PARAMS};
use jelly_core::{TokenId, Transport};
use jelly_net::DefaultEndpoints;

#[test]
fn no_token_is_a_bridged_or_wrapped_copy() {
    let bridged_or_wrapped = [
        "0xc7198437980c041c805A1EDcbA50c1Ce5db95118",
        "0xA7D7079b0FEaD91F3e65f86E8915Cb59c1a4C664",
        "0xd586E7F844cEa2F87f50152665BCbc2C279D8d70",
        "0x142cdc44890978B506e745bB3Bd11607B7f7faEf",
    ];
    for token in TokenId::on(PARAMS.chain) {
        assert!(!bridged_or_wrapped.contains(&token.contract()), "{token:?} is not the issuer's");
    }
}

/// Etherscan serves the C-Chain only on paid plans.
#[test]
fn every_shipped_history_service_answers_without_a_key() {
    let file: DefaultEndpoints = serde_json::from_str(ENTRY.default_endpoints()).unwrap();
    let services: Vec<&str> = file
        .endpoints
        .iter()
        .filter(|endpoint| endpoint.transport == Transport::HistoryApi)
        .map(|endpoint| endpoint.url.as_str())
        .collect();
    assert_eq!(
        services,
        [
            "https://api.routescan.io/v2/network/mainnet/evm/43114/etherscan/api",
            "https://api.snowtrace.io/api"
        ]
    );
}
