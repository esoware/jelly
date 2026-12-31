use std::fmt;
use std::mem::replace;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    BuildError, ChainId, ChainSpec, Clock, PinStore, ProxySetting, Transport, random_bytes,
};
use parking_lot::RwLock;
use tokio::task::spawn_blocking;

use crate::connect::{Connect, NoIdentity};
use crate::dialer::Dialer;
use crate::endpoint::{Endpoint, EndpointOrigin};
use crate::error::NetError;
use crate::health::HealthTracker;
use crate::http::{CONNECT_TIMEOUT, HttpClient, HttpConnector, HttpEndpoint};
use crate::pool::Pool;
use crate::proxy::PROXIED_CONNECT_TIMEOUT;
use crate::registry::{ChainEntries, EndpointRegistry};
use crate::runtime::NetRuntime;
use crate::ws::{WsClient, WsConnector};

const TARGET: &str = "jelly::net::network";

/// Keyless Routescan allows two requests a second, and a free Etherscan key three.
const HISTORY_INTERVAL: Duration = Duration::from_millis(500);

/// An Electrum server 350 ms away takes 1.9 s to connect and answer a first call.
const NEXT_DIAL_DELAY: Duration = Duration::from_secs(2);

const PROXIED_NEXT_DIAL_DELAY: Duration = Duration::from_secs(4);

pub struct PreparedProxy {
    http: HttpClient,
    proxy: Option<ProxySetting>,
}

impl fmt::Debug for PreparedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedProxy")
            .field("is_proxied", &self.proxy.is_some())
            .finish_non_exhaustive()
    }
}

pub struct Network {
    runtime: Arc<NetRuntime>,
    registry: Arc<EndpointRegistry>,
    pins: Arc<dyn PinStore>,
    egress: RwLock<Arc<PreparedProxy>>,
}

impl fmt::Debug for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Network")
            .field("is_proxied", &self.egress.read().proxy.is_some())
            .finish_non_exhaustive()
    }
}

impl Network {
    pub fn start(
        clock: Arc<dyn Clock>,
        pins: Arc<dyn PinStore>,
        proxy: Option<ProxySetting>,
        chains: ChainEntries,
    ) -> Result<Arc<Self>, NetError> {
        let http = HttpClient::new(proxy.as_ref())?;
        Ok(Arc::new(Self {
            runtime: NetRuntime::new(clock),
            registry: Arc::new(EndpointRegistry::new(chains)),
            pins,
            egress: RwLock::new(Arc::new(PreparedProxy { http, proxy })),
        }))
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        self.runtime.clock()
    }

    pub fn health(&self) -> &HealthTracker {
        self.runtime.health()
    }

    pub fn registry(&self) -> &EndpointRegistry {
        &self.registry
    }

    pub fn http(&self) -> HttpClient {
        self.egress.read().http.clone()
    }

    #[cfg(feature = "test-util")]
    pub fn proxy(&self) -> Option<ProxySetting> {
        self.egress.read().proxy.clone()
    }

    /// Lets the caller persist the setting before any traffic uses it.
    ///
    /// Always a new client. An old one keeps the system proxy it was built with, and connections
    /// that can have died while the computer slept.
    pub async fn prepare_proxy(proxy: Option<ProxySetting>) -> Result<PreparedProxy, NetError> {
        // On macOS reading the system proxy runs a program.
        spawn_blocking(move || Ok(PreparedProxy { http: HttpClient::new(proxy.as_ref())?, proxy }))
            .await
            .map_err(|source| NetError::config("the http client could not be built", source))?
    }

    /// Pools built before this keep the old route until rebuilt.
    pub fn apply_proxy(&self, prepared: PreparedProxy) {
        let prepared = Arc::new(prepared);
        let replaced = replace(&mut *self.egress.write(), Arc::clone(&prepared));
        if replaced.proxy != prepared.proxy {
            self.runtime.pacer().reset();
        }
    }

    pub async fn with_proxy(&self, proxy: Option<ProxySetting>) -> Result<Self, NetError> {
        let current = self.egress();
        let prepared = Arc::new(Self::prepare_proxy(proxy).await?);
        if prepared.proxy == current.proxy {
            let mut shared = self.egress.write();
            if Arc::ptr_eq(&shared, &current) {
                *shared = Arc::clone(&prepared);
            }
        }
        Ok(Self {
            runtime: Arc::clone(&self.runtime),
            registry: Arc::clone(&self.registry),
            pins: Arc::clone(&self.pins),
            egress: RwLock::new(prepared),
        })
    }

    fn egress(&self) -> Arc<PreparedProxy> {
        Arc::clone(&self.egress.read())
    }

    fn connect_timeout(&self) -> Duration {
        let is_proxied = self.egress.read().proxy.is_some();
        if is_proxied { PROXIED_CONNECT_TIMEOUT } else { CONNECT_TIMEOUT }
    }

    pub fn ws_dialer(&self) -> Result<Dialer, NetError> {
        Dialer::ca_validated(self.egress().proxy.as_ref(), self.connect_timeout())
    }

    pub fn electrum_dialer(&self, chain: ChainId) -> Result<Dialer, NetError> {
        let pins = Arc::clone(&self.pins);
        Dialer::pinned(pins, chain, self.egress().proxy.as_ref(), self.connect_timeout())
    }

    pub fn primary_pool<C, K>(
        &self,
        spec: &ChainSpec,
        connector: K,
    ) -> Result<Arc<Pool<C>>, BuildError>
    where
        C: Send + Sync + 'static,
        K: Connect<C> + 'static,
    {
        let transport = spec.primary_transport();
        let mut endpoints = self.registry().enabled(spec.chain, transport)?;
        if endpoints.is_empty() {
            return Err(BuildError::NoEndpoints { chain: spec.chain, transport });
        }
        for entry in &self.registry().defaults(spec.chain)?.endpoints {
            if let Some(millis) = entry.min_interval_millis {
                let interval = Duration::from_millis(millis);
                self.runtime.pacer().set_min_interval(&entry.url, Some(interval));
            }
        }
        let is_volunteer_run = matches!(transport, Transport::ElectrumSsl | Transport::MoneroRpc);
        if is_volunteer_run {
            shuffle_shipped(&mut endpoints);
        }
        let mut pool = self.runtime.pool(spec.chain, transport, Arc::new(connector), endpoints);
        // Many of these are down, or on a port that a public network blocks.
        if is_volunteer_run {
            let is_proxied = self.egress.read().proxy.is_some();
            let delay = if is_proxied { PROXIED_NEXT_DIAL_DELAY } else { NEXT_DIAL_DELAY };
            pool.set_next_dial_delay(delay);
        }
        Ok(Arc::new(pool))
    }

    pub fn rest_pool(
        &self,
        chain: ChainId,
        transport: Transport,
    ) -> Result<Option<Arc<Pool<HttpEndpoint>>>, BuildError> {
        self.optional_pool(chain, transport, || {
            Ok(HttpConnector::new(self.http(), Arc::new(NoIdentity)))
        })
    }

    pub fn ws_pool(
        &self,
        chain: ChainId,
        build_connector: impl FnOnce() -> Result<WsConnector, NetError>,
    ) -> Result<Option<Arc<Pool<WsClient>>>, BuildError> {
        self.optional_pool(chain, Transport::WsJsonrpc, build_connector)
    }

    fn optional_pool<C, K>(
        &self,
        chain: ChainId,
        transport: Transport,
        build_connector: impl FnOnce() -> Result<K, NetError>,
    ) -> Result<Option<Arc<Pool<C>>>, BuildError>
    where
        C: Send + Sync + 'static,
        K: Connect<C> + 'static,
    {
        let endpoints: Vec<Endpoint> = self.registry().enabled(chain, transport)?;
        if endpoints.is_empty() {
            tracing::debug!(
                target: TARGET,
                chain = chain.as_str(),
                transport = transport.as_str(),
                "no endpoint is configured for this transport"
            );
            return Ok(None);
        }
        if transport == Transport::HistoryApi {
            for endpoint in &endpoints {
                self.runtime.pacer().set_min_interval(endpoint.url(), Some(HISTORY_INTERVAL));
            }
        }
        let connector = build_connector()?;
        Ok(Some(Arc::new(self.runtime.pool(chain, transport, Arc::new(connector), endpoints))))
    }
}

/// Or every wallet would ask the server listed first. The user's own rows stay ahead, in order.
fn shuffle_shipped(endpoints: &mut [Endpoint]) {
    endpoints.sort_by_cached_key(|endpoint| {
        (endpoint.origin() == EndpointOrigin::Default)
            .then(|| random_bytes::<8>().ok().map(|bytes| *bytes))
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use hyper_util::client::proxy::matcher::Matcher;
    use jelly_core::EndpointLabel;
    use tokio::net::TcpListener;

    use super::*;
    use crate::http::HttpRequest;
    use crate::proxy::HttpRoute;
    use crate::test_util::direct_network;

    #[tokio::test]
    async fn bug_a_system_proxy_that_is_saved_again_is_read_again() {
        let old_proxy = TcpListener::bind("127.0.0.1:0").await.expect("a loopback port");
        let address = old_proxy.local_addr().expect("a bound address");
        let stale = Matcher::builder().all(format!("http://{address}")).build();
        let http = HttpClient::routed(HttpRoute::System(Arc::new(stale.into()))).expect("a client");
        let network = direct_network(&[]);
        let proxy = Some(ProxySetting::System);
        for is_rebuild in [false, true] {
            network.apply_proxy(PreparedProxy { http: http.clone(), proxy: proxy.clone() });
            if is_rebuild {
                network.with_proxy(proxy.clone()).await.expect("a route");
            } else {
                let prepared = Network::prepare_proxy(proxy.clone()).await;
                network.apply_proxy(prepared.expect("a route"));
            }

            let label = EndpointLabel::new("http", "target.invalid", None);
            let request = HttpRequest::get().with_timeout(Duration::from_secs(1));
            let http = network.http();
            tokio::select! {
                _ = http.send_to(&label, "http://target.invalid", request) => {}
                _ = old_proxy.accept() => panic!("the old proxy was asked"),
            }
        }
    }

    #[tokio::test]
    async fn bug_a_connection_through_a_proxy_gets_longer_than_a_direct_one() {
        let direct = direct_network(&[]);
        let socks = ProxySetting::Socks5h { url: "127.0.0.1:9050".to_owned() };
        let proxied = direct.with_proxy(Some(socks)).await.expect("a route");
        assert!(proxied.connect_timeout() > direct.connect_timeout());
    }

    #[test]
    fn bug_wallets_start_at_different_shipped_servers() {
        let row = |url: &str, origin| {
            let parsed = Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, url);
            parsed.expect("a url").with_origin(origin)
        };
        let own = row("ssl://own.invalid:50002", EndpointOrigin::User);
        let shipped = ["ssl://a.invalid:50002", "ssl://b.invalid:50002"];
        let mut endpoints = vec![own.clone()];
        endpoints.extend(shipped.map(|url| row(url, EndpointOrigin::Default)));
        let mut firsts = BTreeSet::new();
        for _ in 0..100 {
            shuffle_shipped(&mut endpoints);
            assert_eq!(endpoints[0], own);
            firsts.insert(endpoints[1].url().to_owned());
        }
        assert_eq!(firsts, BTreeSet::from(shipped.map(ToOwned::to_owned)));
    }
}
