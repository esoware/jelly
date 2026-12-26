use jelly_core::{ChainId, Transport};
use jelly_ethereum::{ENTRY, probe};
use jelly_net::{Endpoint, ProbeFailure, ProbeReport, test_util::direct_network};

#[tokio::test]
async fn a_probe_of_a_transport_the_chain_does_not_identify_asks_nothing() {
    let network = direct_network(&[ENTRY]);
    let endpoint = Endpoint::parse(
        ChainId::Ethereum,
        Transport::HistoryApi,
        "https://api.etherscan.io/v2/api",
    )
    .unwrap();
    assert_eq!(
        probe(&network, &endpoint).await,
        ProbeReport::Unreachable { failure: ProbeFailure::NotProbed }
    );
}
