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
use crate::pool::{Pool, TimeoutPolicy};
use crate::registry::{ChainEntries, EndpointRegistry};
use crate::runtime::NetRuntime;
use crate::ws::{WsClient, WsConnector};

const TARGET: &str = "jelly::net::network";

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
        let http = if current.proxy == proxy {
            current.http.clone()
        } else {
            HttpClient::new(proxy.as_ref())?
        };
        Ok(PreparedProxy { http, proxy })
    }

    /// Pools built before this keep the old route until rebuilt.
    pub fn apply_proxy(&self, prepared: PreparedProxy) {
        if self.egress.load().proxy == prepared.proxy {
            return;
        }
        self.egress.store(Arc::new(prepared));
        self.runtime.pacer().reset();
    }

    pub fn with_proxy(&self, proxy: Option<ProxySetting>) -> Result<Self, NetError> {
        Ok(Self {
            runtime: Arc::clone(&self.runtime),
            registry: Arc::clone(&self.registry),
            pins: Arc::clone(&self.pins),
            egress: ArcSwap::from_pointee(self.prepare_proxy(proxy)?),
        })
    }

    pub fn ws_dialer(&self) -> Result<Dialer, NetError> {
        Dialer::ca_validated(
            self.proxy(),
            TimeoutPolicy::for_transport(Transport::WsJsonrpc).connect,
        )
    }

    pub fn electrum_dialer(&self, chain: ChainId) -> Result<Dialer, NetError> {
        Dialer::pinned(
            Arc::clone(&self.pins),
            Arc::clone(self.clock()),
            chain,
            self.proxy(),
            TimeoutPolicy::for_transport(Transport::ElectrumSsl).connect,
        )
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
        let transport = spec.primary_transport;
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
