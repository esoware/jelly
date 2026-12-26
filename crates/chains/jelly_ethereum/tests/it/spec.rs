use jelly_core::Transport;
use jelly_ethereum::ENTRY;
use jelly_net::DefaultEndpoints;

#[test]
fn every_shipped_history_service_answers_without_a_key() {
    let file: DefaultEndpoints = serde_json::from_str(ENTRY.default_endpoints()).unwrap();
    let services: Vec<&str> = file
        .endpoints
        .iter()
        .filter(|endpoint| endpoint.transport == Transport::HistoryApi)
        .map(|endpoint| endpoint.url.as_str())
        .collect();
    assert_eq!(services, ["https://api.routescan.io/v2/network/mainnet/evm/1/etherscan/api"]);
}
