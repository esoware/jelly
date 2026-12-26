use jelly_core::{ChainId, Transport};
use jelly_net::{Endpoint, ProbeFailure, ProbeReport, test_util::direct_network};
use jelly_solana::{ENTRY, probe};

#[tokio::test]
async fn a_probe_on_a_transport_solana_does_not_use_asks_nothing() {
    let network = direct_network(&[ENTRY]);
    for transport in [Transport::TronHttp, Transport::FeeApi, Transport::HistoryApi] {
        let endpoint = Endpoint::parse(ChainId::Solana, transport, "https://node.invalid").unwrap();
        assert_eq!(
            probe(&network, &endpoint).await,
            ProbeReport::Unreachable { failure: ProbeFailure::NotProbed },
            "{transport}"
        );
    }
}
