use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jelly_chains::{AdapterFactory, chains};
use jelly_core::{
    AdapterBuilder as _, AdapterSet, BuildRequest, ChainAdapter, ChainId, ChainOutcome,
    EndpointOverride, KeyKind, KeyMaterial, KeyService, ProxySetting, SecretText, SkipReason,
    Transport,
    test_util::{FakeEventSink, MemoryCursorStore, build_request, key_material},
};
use jelly_net::Network;
use tokio::time::timeout;

use crate::common::{direct_network, serve};

const SPEND_KEY_FILL: u8 = 0x07;
const RESTORE_HEIGHT: u64 = 3_000_000;

struct Harness {
    network: Arc<Network>,
    factory: AdapterFactory,
    account_key: Arc<KeyMaterial>,
    cursors: Arc<MemoryCursorStore>,
}

impl Harness {
    fn new() -> Self {
        let network = direct_network();
        let factory = AdapterFactory::new();
        factory.attach(Arc::clone(&network));
        Self {
            network,
            factory,
            account_key: Arc::new(key_material(KeyKind::MoneroSpend, SPEND_KEY_FILL)),
            cursors: Arc::new(MemoryCursorStore::new()),
        }
    }

    fn request(&self, chains: &[ChainId]) -> BuildRequest {
        BuildRequest {
            account_keys: BTreeMap::from([(ChainId::Monero, Arc::clone(&self.account_key))]),
            ..self.keyless(chains)
        }
    }

    fn keyless(&self, chains: &[ChainId]) -> BuildRequest {
        BuildRequest {
            cursors: Arc::<MemoryCursorStore>::clone(&self.cursors),
            ..build_request(chains)
        }
    }

    async fn build(&self, chains: &[ChainId]) -> AdapterSet {
        self.factory.build(&self.request(chains)).await
    }

    /// `load_overrides` replaces every chain's overrides, so a test loads all its rows at once.
    fn disabled_defaults(
        &self,
        chains: &[ChainId],
        should_disable: impl Fn(Transport) -> bool,
    ) -> Vec<(ChainId, EndpointOverride)> {
        let registry = self.network.registry();
        let mut rows = Vec::new();
        for &chain in chains {
            for entry in &registry.defaults(chain).expect("shipped defaults").endpoints {
                if should_disable(entry.transport) {
                    let row = EndpointOverride {
                        is_enabled: false,
                        ..EndpointOverride::new(entry.url.clone())
                    };
                    rows.push((chain, row));
                }
            }
        }
        rows
    }
}

fn api_keys(etherscan: &str, trongrid: &str) -> BTreeMap<KeyService, SecretText> {
    BTreeMap::from([
        (KeyService::Etherscan, SecretText::new(etherscan.to_owned())),
        (KeyService::TronGrid, SecretText::new(trongrid.to_owned())),
    ])
}

/// An adapter shows its chain and optional services only through `Debug`.
fn rendered(set: &AdapterSet, chain: ChainId) -> String {
    format!("{:?}", adapter(set, chain))
}

fn adapter(set: &AdapterSet, chain: ChainId) -> &Arc<dyn ChainAdapter> {
    set.adapter(chain).unwrap_or_else(|| panic!("{chain} has no adapter"))
}

fn skipped(set: &AdapterSet) -> Vec<(ChainId, SkipReason)> {
    ChainId::ALL
        .into_iter()
        .filter_map(|chain| match *set.outcome(chain)? {
            ChainOutcome::Skipped(reason) => Some((chain, reason)),
            ChainOutcome::Built(_) => None,
        })
        .collect()
}

fn every_chain_skipped_for(reason: SkipReason) -> Vec<(ChainId, SkipReason)> {
    ChainId::ALL.into_iter().map(|chain| (chain, reason)).collect()
}

#[tokio::test]
async fn every_chain_builds_from_the_curated_defaults() {
    let harness = Harness::new();
    let set = harness.build(&ChainId::ALL).await;

    assert_eq!(set.built(), ChainId::ALL.to_vec());
    assert!(skipped(&set).is_empty(), "{:?}", skipped(&set));
    for chain in ChainId::ALL {
        let printed = rendered(&set, chain);
        let is_own_adapter = printed.starts_with(&format!("{chain:?}Adapter "))
            || printed.contains(&format!("chain: {chain:?},"));
        assert!(is_own_adapter, "{chain}: {printed}");

        let spec = chains().spec(chain);
        let built = adapter(&set, chain);
        assert_eq!(built.fee_bump().is_some(), spec.can_bump_fee, "{chain}");
        assert_eq!(built.tx_cancel().is_some(), spec.can_cancel, "{chain}");
        assert_eq!(built.subaddresses().is_some(), spec.has_subaddresses, "{chain}");
        assert_eq!(built.token_reader().is_some(), spec.has_tokens, "{chain}");
        assert_eq!(built.pending_tracker().is_some(), chain != ChainId::Monero, "{chain}");
        assert_eq!(built.script_probe().is_some(), spec.script_kinds.len() > 1, "{chain}");
        // The passes of the others send a pending payment again themselves.
        let is_bitcoin_family = chain.is_utxo() && chain != ChainId::Zcash;
        assert_eq!(built.resender().is_some(), is_bitcoin_family, "{chain}");
        let has_paths = !spec.search_paths.is_empty();
        assert_eq!(built.address_search().is_some(), has_paths, "{chain}");
    }
}

#[tokio::test]
async fn only_the_chains_that_were_asked_for_appear() {
    let harness = Harness::new();
    let asked_chains = [ChainId::Bitcoin, ChainId::Solana];
    let set = harness.build(&asked_chains).await;

    assert_eq!(set.built(), asked_chains.to_vec());
    for chain in ChainId::ALL {
        assert_eq!(set.outcome(chain).is_some(), asked_chains.contains(&chain), "{chain}");
    }
}

#[tokio::test]
async fn a_factory_with_nothing_attached_skips_every_chain_as_a_failed_build() {
    let set = AdapterFactory::new().build(&build_request(&ChainId::ALL)).await;
    assert!(set.built().is_empty());
    assert_eq!(skipped(&set), every_chain_skipped_for(SkipReason::BuildFailed));
}

#[tokio::test]
async fn monero_is_the_only_chain_that_cannot_be_built_without_account_keys() {
    let harness = Harness::new();
    let set = harness.factory.build(&harness.keyless(&ChainId::ALL)).await;

    assert_eq!(skipped(&set), vec![(ChainId::Monero, SkipReason::NoKeys)]);
    assert_eq!(set.built().len(), ChainId::COUNT - 1);
}

#[tokio::test]
async fn a_chain_with_every_endpoint_disabled_is_skipped_for_having_no_endpoints() {
    let harness = Harness::new();
    harness.network.registry().load_overrides(harness.disabled_defaults(&ChainId::ALL, |_| true));
    let set = harness.build(&ChainId::ALL).await;

    assert!(set.built().is_empty());
    assert_eq!(skipped(&set), every_chain_skipped_for(SkipReason::NoEndpoints));
}

#[tokio::test]
async fn a_chain_keeps_its_adapter_when_only_its_optional_service_is_gone() {
    let harness = Harness::new();
    let chains = [ChainId::Bitcoin, ChainId::Litecoin, ChainId::Ethereum, ChainId::Bsc];
    let rows = harness.disabled_defaults(&chains, |transport| {
        matches!(transport, Transport::FeeApi | Transport::HistoryApi)
    });
    let registry = harness.network.registry();
    registry.load_overrides(rows);
    for chain in [ChainId::Bitcoin, ChainId::Litecoin] {
        assert!(registry.enabled(chain, Transport::FeeApi).unwrap().is_empty(), "{chain}");
    }
    let request =
        BuildRequest { api_keys: api_keys("test-key", ""), ..harness.request(&ChainId::ALL) };

    let set = harness.factory.build(&request).await;
    assert_eq!(set.built(), ChainId::ALL.to_vec());
    assert!(rendered(&set, ChainId::Ethereum).contains("indexed_history: false"));
}

#[tokio::test]
async fn an_etherscan_key_turns_on_indexed_evm_history_and_no_adapter_prints_a_key() {
    const NEEDS_KEY: [ChainId; 5] =
        [ChainId::Arbitrum, ChainId::Base, ChainId::Optimism, ChainId::Bsc, ChainId::Polygon];
    let harness = Harness::new();

    let tron_only = BuildRequest {
        api_keys: BTreeMap::from([(KeyService::TronGrid, SecretText::new("tron-key".to_owned()))]),
        ..harness.request(&ChainId::ALL)
    };
    let unkeyed = harness.factory.build(&tron_only).await;
    for chain in NEEDS_KEY {
        assert!(rendered(&unkeyed, chain).contains("indexed_history: false"), "{chain}");
    }

    let request = BuildRequest {
        api_keys: api_keys("test-key", "tron-key"),
        ..harness.request(&ChainId::ALL)
    };
    let keyed = harness.factory.build(&request).await;
    assert_eq!(keyed.built(), ChainId::ALL.to_vec());
    for chain in NEEDS_KEY {
        assert!(rendered(&keyed, chain).contains("indexed_history: true"), "{chain}");
    }
    for chain in [ChainId::Ethereum, ChainId::Avalanche] {
        for set in [&unkeyed, &keyed] {
            assert!(rendered(set, chain).contains("indexed_history: true"), "{chain}");
        }
    }
    for chain in ChainId::ALL {
        let printed = rendered(&keyed, chain);
        assert!(!printed.contains("test-key"), "{chain}: {printed}");
        assert!(!printed.contains("tron-key"), "{chain}: {printed}");
    }
}

#[tokio::test]
async fn a_blank_api_key_is_not_a_reason_to_lose_a_chain() {
    let harness = Harness::new();
    let request = BuildRequest { api_keys: api_keys("   ", ""), ..harness.request(&ChainId::ALL) };

    let set = harness.factory.build(&request).await;
    assert_eq!(set.built(), ChainId::ALL.to_vec());
    assert!(rendered(&set, ChainId::Polygon).contains("indexed_history: false"));
}

#[tokio::test]
async fn a_build_with_its_own_proxy_leaves_process_egress_alone() {
    let harness = Harness::new();
    assert_eq!(harness.network.proxy(), None);

    let request = BuildRequest {
        proxy: Some(ProxySetting::Socks5h { url: "socks5h://127.0.0.1:9050".to_owned() }),
        ..harness.request(&ChainId::ALL)
    };
    let set = harness.factory.build(&request).await;
    assert_eq!(set.built(), ChainId::ALL.to_vec());
    assert_eq!(harness.network.proxy(), None, "the build did not change the shared route");

    let older = harness.request(&ChainId::ALL);
    let prepared = harness.network.prepare_proxy(Some(ProxySetting::System)).unwrap();
    harness.network.apply_proxy(prepared);
    assert_eq!(harness.factory.build(&older).await.built(), ChainId::ALL.to_vec());
    assert_eq!(
        harness.network.proxy(),
        Some(ProxySetting::System),
        "an older request cannot restore its route"
    );
}

#[tokio::test]
async fn an_onion_endpoint_is_left_out_while_the_route_is_direct() {
    let harness = Harness::new();
    let mut rows = harness.disabled_defaults(&[ChainId::Bitcoin], |_| true);
    rows.push((ChainId::Bitcoin, EndpointOverride::new("tcp://example.onion:50001")));
    harness.network.registry().load_overrides(rows);

    let set = harness.build(&[ChainId::Bitcoin]).await;
    assert_eq!(skipped(&set), vec![(ChainId::Bitcoin, SkipReason::NoEndpoints)]);
    let request = BuildRequest {
        proxy: Some(ProxySetting::Tor { url: "127.0.0.1:9050".to_owned() }),
        ..harness.request(&[ChainId::Bitcoin])
    };
    assert_eq!(harness.factory.build(&request).await.built(), vec![ChainId::Bitcoin]);
}

#[tokio::test]
async fn an_egress_route_the_client_refuses_costs_every_chain() {
    let harness = Harness::new();
    let request = BuildRequest {
        proxy: Some(ProxySetting::Socks5h { url: String::new() }),
        ..harness.request(&ChainId::ALL)
    };

    let set = harness.factory.build(&request).await;
    assert!(set.built().is_empty(), "{:?}", set.built());
    assert_eq!(skipped(&set), every_chain_skipped_for(SkipReason::BuildFailed));
    assert_eq!(harness.network.proxy(), None, "the refused route was not installed");
}

#[tokio::test]
async fn the_monero_adapter_starts_at_the_requested_height_or_where_its_accounts_began() {
    let harness = Harness::new();
    let fresh = harness.build(&[ChainId::Monero]).await;
    assert!(rendered(&fresh, ChainId::Monero).contains("synced_height: 1600000"));

    let request = BuildRequest {
        restore_heights: BTreeMap::from([(ChainId::Monero, RESTORE_HEIGHT)]),
        ..harness.request(&[ChainId::Monero])
    };
    let seeded = harness.factory.build(&request).await;
    assert!(
        rendered(&seeded, ChainId::Monero).contains(&format!("synced_height: {RESTORE_HEIGHT}"))
    );
}

#[tokio::test]
async fn every_adapter_holds_the_requests_cursor_store_until_it_is_dropped() {
    let harness = Harness::new();
    let before = Arc::strong_count(&harness.cursors);
    for chain in ChainId::ALL {
        let set = harness.build(&[chain]).await;

        assert_eq!(set.built(), vec![chain]);
        assert!(Arc::strong_count(&harness.cursors) > before, "{chain} holds another store");
        drop(set);
        assert_eq!(Arc::strong_count(&harness.cursors), before, "{chain}");
    }
}

#[tokio::test]
async fn the_trongrid_key_reaches_no_other_tron_node() {
    const TRONGRID_KEY: &str = "trongrid-secret";
    const MAINNET_BLOCK_ZERO: &str =
        r#"{"blockID":"00000000000000001ebf88508a03865c71d452e25f4d51194196a1d22b6653dc"}"#;
    const NOW_BLOCK: &str = r#"{"blockID":"000000000515a651af7c721ebc0c55d84f973b989508d8f40ba10affa980fd3e","block_header":{"raw_data":{"number":85304913,"timestamp":1786585806000}}}"#;

    let server = serve(vec![("200 OK", MAINNET_BLOCK_ZERO), ("200 OK", NOW_BLOCK)]).await;

    let harness = Harness::new();
    let mut rows = harness.disabled_defaults(&[ChainId::Tron], |_| true);
    rows.push((ChainId::Tron, EndpointOverride::new(server.url())));
    harness.network.registry().load_overrides(rows);

    let request = BuildRequest {
        api_keys: BTreeMap::from([(
            KeyService::TronGrid,
            SecretText::new(TRONGRID_KEY.to_owned()),
        )]),
        ..harness.request(&[ChainId::Tron])
    };
    let set = harness.factory.build(&request).await;
    let tron = adapter(&set, ChainId::Tron);
    let deadline = harness.network.clock().deadline_in(Duration::from_secs(20));
    let events = FakeEventSink::new();
    let pass = timeout(Duration::from_secs(30), tron.sync(deadline, &events)).await;
    assert!(pass.is_ok(), "the sync pass did not finish");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let tip = requests.last().unwrap();
    assert!(tip.head.starts_with("POST /wallet/getblock "), "{}", tip.head);
    for request in &requests {
        assert!(!request.head.contains(TRONGRID_KEY), "{}", request.head);
        assert!(!request.body.contains(TRONGRID_KEY), "{}", request.body);
    }
}
