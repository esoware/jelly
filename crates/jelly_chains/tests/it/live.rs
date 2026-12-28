use std::sync::Arc;

use jelly_chains::{AdapterFactory, chains, probe};
use jelly_core::{
    AdapterBuilder as _, ChainId, SystemClock, TokenFacts, TokenId,
    test_util::{MemoryPinStore, build_request},
};
use jelly_net::{EndpointStatus, Network, ProbeReport};
use tokio::task::JoinSet;

fn mainnet() -> Arc<Network> {
    let pins = Arc::new(MemoryPinStore::new());
    Network::start(Arc::new(SystemClock), pins, None, chains().entries()).expect("a network")
}

/// Hosted runners are refused by some hosts, so only a chain that lost half its rows counts.
#[tokio::test]
#[ignore = "Asks every shipped endpoint which network it serves."]
async fn live_every_shipped_endpoint_serves_its_network() {
    let network = mainnet();
    let mut probes = JoinSet::new();
    for chain in ChainId::ALL {
        for EndpointStatus { endpoint, .. } in network.registry().configured(chain).unwrap() {
            let network = Arc::clone(&network);
            probes.spawn(async move { (probe(&network, &endpoint).await, endpoint) });
        }
    }
    let reports = probes.join_all().await;
    let mut problems = Vec::new();
    for (report, endpoint) in &reports {
        let is_wrong = matches!(report, ProbeReport::WrongNetwork | ProbeReport::KeyChanged { .. });
        if is_wrong {
            problems.push(format!("{}: {} is wrong", endpoint.chain(), endpoint.label()));
        }
    }
    for chain in ChainId::ALL {
        let rows: Vec<_> = reports.iter().filter(|(_, row)| row.chain() == chain).collect();
        let silent: Vec<String> = rows
            .iter()
            .filter(|(report, _)| !matches!(report, ProbeReport::Reachable { .. }))
            .map(|(_, endpoint)| endpoint.label().to_string())
            .collect();
        if silent.len() * 2 > rows.len() {
            problems.push(format!("{chain}: no usable answer from {}", silent.join(", ")));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// What a few contracts call themselves in place of the coin's symbol.
const OWN_SYMBOLS: [(TokenId, &str); 15] = [
    (TokenId::XautErc20, "XAUt"),
    (TokenId::XautBep20, "XAUt"),
    (TokenId::XautArbitrum, "XAUt0"),
    (TokenId::XautPolygon, "XAUt0"),
    (TokenId::XautAvalanche, "XAUt0"),
    (TokenId::XautSpl, "XAUt0"),
    (TokenId::XautJetton, "XAUt0"),
    (TokenId::UsdtArbitrum, "USD\u{20ae}0"),
    (TokenId::UsdtOptimism, "USD\u{20ae}0"),
    (TokenId::UsdtPolygon, "USDT0"),
    (TokenId::UsdtAvalanche, "USDt"),
    (TokenId::UsdtJetton, "USD\u{20ae}"),
    (TokenId::WethBep20, "ETH"),
    (TokenId::WethAvalanche, "WETH.e"),
    (TokenId::LinkAvalanche, "LINK.e"),
];

fn symbol(token: TokenId) -> &'static str {
    let own = OWN_SYMBOLS.iter().find(|(named, _)| *named == token);
    own.map_or_else(|| token.coin().symbol(), |&(_, symbol)| symbol)
}

#[tokio::test]
#[ignore = "Asks every listed token's contract for its symbol and decimals."]
async fn live_every_listed_token_answers_with_its_symbol_and_decimals() {
    let factory = AdapterFactory::new();
    factory.attach(mainnet());
    let holding: Vec<ChainId> =
        ChainId::ALL.into_iter().filter(|&chain| chains().spec(chain).has_tokens).collect();
    let adapters = factory.build(&build_request(&holding)).await;
    let mut problems = Vec::new();
    for token in TokenId::ALL {
        let reader = adapters.adapter(token.chain()).and_then(|adapter| adapter.token_reader());
        match reader.expect("a chain with tokens reads them").token_facts(token.contract()).await {
            Ok(Some(TokenFacts { decimals, symbol: Some(found), .. }))
                if decimals == token.decimals() && found == symbol(token) => {}
            answer => problems.push(format!("{token}, {} decimals: {answer:?}", token.decimals())),
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
