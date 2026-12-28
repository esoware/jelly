use std::fmt;
use std::sync::Arc;

use arc_swap::ArcSwap;
use jelly_core::{BuildError, ChainId, ChainSpec, Clock, PinStore, ProxySetting, Transport};

use crate::connect::{Connect, NoIdentity};
use crate::dialer::Dialer;
use crate::endpoint::Endpoint;
use crate::error::NetError;
use crate::health::HealthTracker;
use crate::http::{HttpClient, HttpConnector, HttpEndpoint};
use crate::pool::Pool;
use crate::registry::{ChainEntries, EndpointRegistry};
use crate::runtime::NetRuntime;
use crate::ws::{WsClient, WsConnector};

const TARGET: &str = "jelly::net::network";

#[derive(Clone)]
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
    egress: ArcSwap<PreparedProxy>,
}

impl fmt::Debug for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Network")
            .field("is_proxied", &self.egress.load().proxy.is_some())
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
            egress: ArcSwap::from_pointee(PreparedProxy { http, proxy }),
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
        self.egress.load().http.clone()
    }

    pub fn proxy(&self) -> Option<ProxySetting> {
        self.egress.load().proxy.clone()
    }

    /// Lets the caller persist the setting before any traffic uses it.
    pub fn prepare_proxy(&self, proxy: Option<ProxySetting>) -> Result<PreparedProxy, NetError> {
        let current = self.egress.load();
        // A client keeps the system proxy it was built with.
        let http = if current.proxy == proxy && proxy != Some(ProxySetting::System) {
            current.http.clone()
        } else {
            HttpClient::new(proxy.as_ref())?
        };
        Ok(PreparedProxy { http, proxy })
    }

    /// Pools built before this keep the old route until rebuilt.
    pub fn apply_proxy(&self, prepared: PreparedProxy) {
        let has_changed = self.egress.load().proxy != prepared.proxy;
        self.egress.store(Arc::new(prepared));
        if has_changed {
            self.runtime.pacer().reset();
        }
    }

    /// Under the same setting this network takes the new client too, so prices follow a system
    /// proxy that changed as soon as a chain does.
    pub fn with_proxy(&self, proxy: Option<ProxySetting>) -> Result<Self, NetError> {
        let egress = self.prepare_proxy(proxy)?;
        if self.egress.load().proxy == egress.proxy {
            self.egress.store(Arc::new(egress.clone()));
        }
        Ok(Self {
            runtime: Arc::clone(&self.runtime),
            registry: Arc::clone(&self.registry),
            pins: Arc::clone(&self.pins),
            egress: ArcSwap::from_pointee(egress),
        })
    }

    pub fn ws_dialer(&self) -> Result<Dialer, NetError> {
        Dialer::ca_validated(self.proxy(), self.http().connect_timeout())
    }

    pub fn electrum_dialer(&self, chain: ChainId) -> Result<Dialer, NetError> {
        Dialer::pinned(Arc::clone(&self.pins), chain, self.proxy(), self.http().connect_timeout())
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
        let endpoints = self.registry().enabled(spec.chain, transport)?;
        if endpoints.is_empty() {
            return Err(BuildError::NoEndpoints { chain: spec.chain, transport });
        }
        Ok(Arc::new(self.runtime.pool(spec.chain, transport, Arc::new(connector), endpoints)))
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
        let connector = build_connector()?;
        Ok(Some(Arc::new(self.runtime.pool(chain, transport, Arc::new(connector), endpoints))))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hyper_util::client::proxy::matcher::Matcher;
    use jelly_core::ProxySetting;
    use url::Url;

    use super::PreparedProxy;
    use crate::http::HttpClient;
    use crate::proxy::Route;
    use crate::test_util::direct_network;

    #[test]
    fn bug_the_system_proxy_is_read_again_for_every_rebuild_and_every_save() {
        let network = direct_network(&[]);
        let target = Url::parse("https://target.invalid").expect("a url");
        let marker = Matcher::builder().all("http://marker.example").build();
        let as_read_before = PreparedProxy {
            http: HttpClient::routed(Route::System(Arc::new(marker))).expect("a client"),
            proxy: Some(ProxySetting::System),
        };
        let is_as_before = |http: HttpClient| {
            let proxy = http.route().proxy_for(&target);
            matches!(proxy, Ok(Some(proxy)) if proxy.host_str() == Some("marker.example"))
        };
        network.apply_proxy(as_read_before.clone());
        assert!(is_as_before(network.http()));

        let saved = network.prepare_proxy(Some(ProxySetting::System)).expect("a route");
        network.apply_proxy(saved);
        assert!(!is_as_before(network.http()), "a save kept the old proxy");

        network.apply_proxy(as_read_before);
        let rebuilt = network.with_proxy(Some(ProxySetting::System)).expect("a route");
        assert!(!is_as_before(rebuilt.http()), "a rebuild kept the old proxy");
        assert!(!is_as_before(network.http()), "the prices kept the old proxy");
    }
}
