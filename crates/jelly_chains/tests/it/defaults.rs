use std::collections::{BTreeSet, HashSet};
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_chains::chains;
use jelly_core::{ChainId, ProxySetting, Transport};
use jelly_net::{Connect, Endpoint, Identity, NetError, Outcome};
use tokio::time::timeout;

use crate::common::{direct_network, registry};

#[test]
fn every_chain_ships_ascii_defaults() {
    let registry = registry();
    for chain in ChainId::ALL {
        for entry in &registry.defaults(chain).unwrap().endpoints {
            assert!(entry.url.is_ascii(), "{chain:?} has a non-ascii url");
            assert!(
                entry.note.iter().all(|note| note.is_ascii()),
                "{} has a non-ascii note",
                entry.url
            );
        }
    }
}

#[test]
fn every_default_is_canonical_and_never_plaintext() {
    let registry = registry();
    for chain in ChainId::ALL {
        for entry in &registry.defaults(chain).unwrap().endpoints {
            let endpoint = Endpoint::parse(chain, entry.transport, &entry.url)
                .unwrap_or_else(|error| panic!("{chain:?} {}: {error}", entry.url));
            assert_eq!(endpoint.url(), entry.url, "{chain:?} ships a non-canonical url");
            assert!(!endpoint.is_plaintext(), "{chain:?} ships a plaintext endpoint");
        }
    }
}

#[test]
fn no_chain_ships_a_default_url_twice() {
    let registry = registry();
    for chain in ChainId::ALL {
        let mut seen: HashSet<&str> = HashSet::new();
        for entry in &registry.defaults(chain).unwrap().endpoints {
            assert!(seen.insert(entry.url.as_str()), "{chain:?} lists {} twice", entry.url);
        }
    }
}

#[test]
fn every_chain_ships_defaults_on_exactly_its_declared_transports() {
    let registry = registry();
    for chain in ChainId::ALL {
        let spec = chains().spec(chain);
        let present: BTreeSet<Transport> = registry
            .defaults(chain)
            .unwrap()
            .endpoints
            .iter()
            .map(|entry| entry.transport)
            .collect();
        for transport in &present {
            assert!(spec.transports.contains(transport), "{chain:?} ships {transport}");
        }
        for transport in spec.transports {
            // The others that take a socket make a block every second or two, so they're polled.
            let is_expected = *transport != Transport::WsJsonrpc
                || matches!(chain, ChainId::Ethereum | ChainId::Solana);
            assert_eq!(present.contains(transport), is_expected, "{chain:?}: {transport}");
        }
    }
}

#[derive(Debug)]
struct NeverConnects {
    dials: Arc<AtomicUsize>,
}

#[async_trait]
impl Connect<()> for NeverConnects {
    async fn connect(&self, _endpoint: &Endpoint) -> Result<Arc<()>, NetError> {
        self.dials.fetch_add(1, Ordering::SeqCst);
        pending().await
    }

    async fn identify(&self, _endpoint: &Endpoint, _connection: &()) -> Result<Identity, NetError> {
        Ok(Identity::Unchecked)
    }
}

#[tokio::test(start_paused = true)]
async fn only_electrum_and_monero_reads_dial_the_next_server_early_and_later_through_a_proxy() {
    let direct = direct_network();
    let socks = ProxySetting::Socks5h { url: "127.0.0.1:9050".to_owned() };
    let proxied = direct.with_proxy(Some(socks)).await.expect("a route");
    for (chain, expected) in
        [(ChainId::Bitcoin, [3, 2]), (ChainId::Monero, [3, 2]), (ChainId::Ethereum, [1, 1])]
    {
        let mut counts = Vec::new();
        for network in [direct.as_ref(), &proxied] {
            let dials = Arc::new(AtomicUsize::new(0));
            let connector = NeverConnects { dials: Arc::clone(&dials) };
            let pool = network.primary_pool(chains().spec(chain), connector).expect("endpoints");
            let asked = pool.call("head", |_| Outcome::Rotate, async |_connection| Ok(()));
            timeout(Duration::from_secs(5), asked).await.expect_err("no server answers");
            counts.push(dials.load(Ordering::SeqCst));
        }
        assert_eq!(counts, expected, "{chain:?}");
    }
}
