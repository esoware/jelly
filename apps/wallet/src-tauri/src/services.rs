use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use jelly_chains::AdapterFactory;
use jelly_core::{
    AdapterBuilder, ChainError, ChainId, Clock, CoreError, EndpointHealthRecord, ErrorCode,
    FiatCurrency, ProxySetting, SpkiPin, Transport,
};
use jelly_engine::{
    DatabaseRebuilt, EngineConfig, EngineDeps, LockState, StartFailure, Started, StartupError,
    WalletEngine,
};
use jelly_net::{
    Endpoint, EndpointRegistry, EndpointStatus, NetError, Network, PlaintextPolicy, ProbeReport,
};
use jelly_prices::Prices;
use jelly_tokens::TokenIndex;
use jelly_vault::MasterKeyStore;
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::error::IpcError;

const TARGET: &str = "jelly::app::services";

#[derive(Debug, Default)]
pub struct ShellConfig {
    pub engine: EngineConfig,
}

#[derive(Debug, Clone)]
pub struct ShellDeps {
    pub data_dir: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub keystore: Arc<dyn MasterKeyStore>,
}

impl ShellDeps {
    pub(crate) fn engine_deps(self, builder: Arc<dyn AdapterBuilder>) -> EngineDeps {
        let Self { data_dir, clock, keystore } = self;
        EngineDeps { data_dir, clock, keystore, builder, table: jelly_chains::chains() }
    }
}

pub struct Services {
    /// Taken at shutdown, since the engine checkpoints the WAL only from its last handle.
    engine: Mutex<Option<WalletEngine>>,
    network: Arc<Network>,
    proxy_write: AsyncMutex<()>,
    /// Held from a reload's table read to its registry write, so a stale reload can't land
    /// after a newer one.
    endpoint_reload: AsyncMutex<()>,
    prices: Prices,
    token_index: TokenIndex,
    rebuilt: Option<DatabaseRebuilt>,
    tasks: TaskTracker,
    cancel: CancellationToken,
}

impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Services")
            .field("running", &self.engine.lock().is_some())
            .field("tasks", &self.tasks.len())
            .finish_non_exhaustive()
    }
}

impl Services {
    /// The engine takes the factory, the network takes the engine's TLS pins, and only then
    /// can the factory take the network.
    pub async fn start(config: ShellConfig, deps: ShellDeps) -> Result<Arc<Self>, StartFailure> {
        let clock = Arc::clone(&deps.clock);
        let adapters = Arc::new(AdapterFactory::new());
        // A platform credential store can block.
        let keystore = Arc::clone(&deps.keystore);
        spawn_blocking(move || keystore.check_available())
            .await
            .map_err(|source| StartupError::Failed {
                context: "checking the credential store",
                source: Box::new(source),
            })
            .and_then(|checked| checked.map_err(StartupError::from))
            .map_err(|error| StartFailure { error, rebuilt: None })?;
        let Started { engine, rebuilt } = WalletEngine::start(
            config.engine,
            deps.engine_deps(Arc::<AdapterFactory>::clone(&adapters)),
        )
        .await?;
        if rebuilt.is_some() {
            tracing::warn!(
                target: TARGET,
                "the previous wallet database couldn't be used and was replaced"
            );
        }

        let wired = async {
            let settings = engine.app_settings().await;
            let network = Network::start(
                Arc::clone(&clock),
                engine.pin_store(),
                settings.proxy.clone(),
                jelly_chains::chains().entries(),
            )
            .map_err(|source| StartupError::NetworkSettings { source: Box::new(source) })?;
            adapters.attach(Arc::clone(&network));

            load_endpoint_overrides(&engine, network.registry())
                .await
                .map_err(unreadable_database)?;
            let health_records =
                engine.list_endpoint_health().await.map_err(unreadable_database)?;
            for EndpointHealthRecord { chain, url, health } in health_records {
                if matches!(network.registry().find(chain, &url), Ok(Some(_))) {
                    network.health().restore(chain, url, health);
                } else {
                    engine.delete_endpoint_health(chain, url).await.map_err(unreadable_database)?;
                }
            }
            Ok::<_, StartupError>((settings, network))
        }
        .await;
        // Shut the engine down rather than drop it. SQLite's own close never checkpoints while
        // another connection is open.
        let (settings, network) = match wired {
            Ok(wired) => wired,
            Err(error) => {
                if let Err(shutdown) = engine.shutdown().await {
                    tracing::warn!(target: TARGET, error = %shutdown, "shutdown didn't complete");
                }
                return Err(StartFailure { error, rebuilt });
            }
        };

        let (prices, price_loops) = Prices::new(
            settings.fiat_currency,
            settings.is_price_feed_enabled,
            engine.shown_tokens(),
            Arc::<Network>::clone(&network),
            clock,
        );
        let token_index = TokenIndex::new(Arc::<Network>::clone(&network), jelly_chains::chains());

        let lock_state = engine.lock_state();
        let services = Arc::new(Self {
            engine: Mutex::new(Some(engine)),
            network,
            proxy_write: AsyncMutex::new(()),
            endpoint_reload: AsyncMutex::new(()),
            prices,
            token_index,
            rebuilt,
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new(),
        });
        // The user can choose a proxy before the first wallet is open, so nothing goes out until
        // then. The loops outlast a lock, since starting over asks for every price again.
        for price_loop in price_loops {
            let mut lock_state = lock_state.clone();
            services.spawn(async move {
                if lock_state.wait_for(LockState::is_unlocked).await.is_ok() {
                    price_loop.await;
                }
            });
        }
        Ok(services)
    }

    pub(crate) const fn rebuilt(&self) -> Option<&DatabaseRebuilt> {
        self.rebuilt.as_ref()
    }

    pub fn engine(&self) -> Result<WalletEngine, IpcError> {
        self.engine.lock().clone().ok_or_else(IpcError::shutting_down)
    }

    #[cfg(feature = "test-util")]
    pub fn network(&self) -> &Network {
        &self.network
    }

    pub(crate) const fn prices(&self) -> &Prices {
        &self.prices
    }

    pub(crate) const fn token_index(&self) -> &TokenIndex {
        &self.token_index
    }

    pub(crate) async fn set_price_feed_enabled(&self, is_enabled: bool) -> Result<(), IpcError> {
        self.engine()?.set_price_feed_enabled(is_enabled).await?;
        self.prices.set_enabled(is_enabled);
        Ok(())
    }

    pub(crate) async fn set_fiat_currency(&self, currency: FiatCurrency) -> Result<(), IpcError> {
        self.engine()?.set_fiat_currency(currency).await?;
        self.prices.set_currency(currency);
        Ok(())
    }

    /// The price feed follows the route even while locked.
    pub async fn set_proxy(&self, proxy: Option<ProxySetting>) -> Result<(), IpcError> {
        let _writing = self.proxy_write.lock().await;
        let prepared =
            self.network.prepare_proxy(proxy.clone()).map_err(|error| proxy_refused(&error))?;
        self.engine()?.set_proxy(proxy).await?;
        self.network.apply_proxy(prepared);
        Ok(())
    }

    pub async fn endpoints_changed(&self, chain: ChainId) -> Result<(), IpcError> {
        let engine = self.engine()?;
        let _reloading = self.endpoint_reload.lock().await;
        load_endpoint_overrides(&engine, self.network.registry()).await?;
        engine.endpoints_changed(&[chain]);
        Ok(())
    }

    pub(crate) fn configured_endpoints(
        &self,
        chain: ChainId,
    ) -> Result<Vec<EndpointStatus>, IpcError> {
        self.network.registry().configured(chain).map_err(unreadable_registry)
    }

    pub(crate) async fn add_endpoint(
        &self,
        chain: ChainId,
        url: &str,
        should_allow_insecure: bool,
    ) -> Result<(), IpcError> {
        let plaintext = if should_allow_insecure {
            PlaintextPolicy::Allowed
        } else if self.network.is_tor() {
            PlaintextPolicy::LoopbackOrHiddenService
        } else {
            PlaintextPolicy::LoopbackOnly
        };
        let endpoint =
            self.network.registry().resolve(chain, url, plaintext).map_err(url_failure)?;
        let canonical_url = endpoint.url().to_owned();
        self.engine()?.add_endpoint(chain, canonical_url).await?;
        self.endpoints_changed(chain).await
    }

    pub(crate) async fn delete_endpoint_override(
        &self,
        chain: ChainId,
        url: &str,
    ) -> Result<(), IpcError> {
        let endpoint = self.find_listed(chain, url)?;
        let canonical_url = endpoint.url().to_owned();
        let engine = self.engine()?;
        let shipped = self.network.registry().defaults(chain).map_err(unreadable_registry)?;
        if shipped.endpoints.iter().all(|endpoint| endpoint.url != canonical_url) {
            engine.delete_endpoint_health(chain, canonical_url.clone()).await?;
            let (host, port) = endpoint.host_port();
            engine.forget_pin(chain, host.to_owned(), port).await;
        }
        engine.delete_endpoint(chain, canonical_url).await?;
        self.endpoints_changed(chain).await
    }

    pub(crate) async fn set_endpoint_enabled(
        &self,
        chain: ChainId,
        url: &str,
        is_enabled: bool,
    ) -> Result<(), IpcError> {
        let canonical_url = self.find_listed(chain, url)?.url().to_owned();
        self.engine()?.set_endpoint_enabled(chain, canonical_url, is_enabled).await?;
        self.endpoints_changed(chain).await
    }

    pub(crate) async fn set_endpoint_pinned(
        &self,
        chain: ChainId,
        url: &str,
        is_pinned: bool,
    ) -> Result<(), IpcError> {
        let canonical_url = self.find_listed(chain, url)?.url().to_owned();
        self.engine()?.set_endpoint_pinned(chain, canonical_url, is_pinned).await?;
        self.endpoints_changed(chain).await
    }

    pub(crate) async fn probe_endpoint(
        &self,
        chain: ChainId,
        url: &str,
    ) -> Result<ProbeReport, IpcError> {
        // The network outlives shutdown, so only the engine handle tells whether Jelly is
        // shutting down.
        self.engine()?;
        let endpoint = self.find_listed(chain, url)?;
        Ok(jelly_chains::probe(&self.network, &endpoint).await)
    }

    /// Pins the very key the user was shown, since the server could present another by now.
    pub(crate) async fn trust_endpoint_key(
        &self,
        chain: ChainId,
        url: &str,
        spki_sha256: &str,
    ) -> Result<(), IpcError> {
        let endpoint = self.find_listed(chain, url)?;
        let pin = SpkiPin::parse(spki_sha256)
            .filter(|_| endpoint.transport() == Transport::ElectrumSsl)
            .ok_or_else(|| IpcError::invalid_input("That is not a key of this endpoint."))?;
        let (host, port) = endpoint.host_port();
        self.engine()?.pin_store().put(chain, host, port, pin);
        self.endpoints_changed(chain).await
    }

    /// Refuses an unlisted URL, so a script in the page can't probe any host, or add one
    /// through the enable and pin upserts and skip the checks in `add_endpoint`.
    fn find_listed(&self, chain: ChainId, url: &str) -> Result<Endpoint, IpcError> {
        self.network.registry().find(chain, url).map_err(unreadable_registry)?.ok_or_else(|| {
            IpcError::new(ErrorCode::NotFound.into(), "That endpoint is not in the list.")
        })
    }

    /// Shutdown drops the task at whatever await it's parked on.
    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(self.cancel.clone().run_until_cancelled_owned(task));
    }

    pub async fn shutdown(&self) {
        self.cancel.cancel();
        self.tasks.close();
        self.tasks.wait().await;

        let Some(engine) = self.engine.lock().take() else {
            return;
        };
        let mut health_records = self.network.health().touched();
        // A request can outlive its deleted endpoint, whose URL can carry a credential.
        health_records.retain(|record| self.find_listed(record.chain, &record.url).is_ok());
        if let Err(error) = engine.put_endpoint_health(health_records).await {
            tracing::warn!(target: TARGET, %error, "endpoint health wasn't written");
        }
        if let Err(error) = engine.shutdown().await {
            tracing::warn!(target: TARGET, %error, "shutdown didn't complete");
        }
    }
}

/// Deletes a stored row the registry can't parse, since the endpoint list can't show it for
/// the user to delete.
async fn load_endpoint_overrides(
    engine: &WalletEngine,
    registry: &EndpointRegistry,
) -> Result<(), CoreError> {
    for (chain, url, validation) in registry.load_overrides(engine.list_endpoints().await?) {
        let transport = jelly_chains::chains().spec(chain).transport_for(&url);
        let deleted = async {
            engine.delete_endpoint_health(chain, url.clone()).await?;
            engine.delete_endpoint(chain, url).await
        };
        match deleted.await {
            Ok(()) => tracing::warn!(
                target: TARGET,
                chain = chain.as_str(),
                transport = transport.as_str(),
                %validation,
                "an unusable stored endpoint was deleted"
            ),
            Err(error) => tracing::warn!(
                target: TARGET,
                chain = chain.as_str(),
                transport = transport.as_str(),
                %validation,
                %error,
                "an unusable stored endpoint couldn't be deleted"
            ),
        }
    }
    Ok(())
}

fn unreadable_database(source: CoreError) -> StartupError {
    StartupError::Failed { context: "reading the wallet database", source: Box::new(source) }
}

fn url_failure(error: NetError) -> IpcError {
    if let NetError::InvalidUrl { reason } = error {
        IpcError::invalid_input(reason.message())
    } else {
        unreadable_registry(error)
    }
}

fn unreadable_registry(error: NetError) -> IpcError {
    tracing::error!(target: TARGET, %error, "the endpoint registry couldn't be read");
    IpcError::from(ChainError::from(error))
}

pub(crate) fn proxy_refused(error: &NetError) -> IpcError {
    tracing::warn!(target: TARGET, %error, "the outbound route was refused");
    IpcError::invalid_input("That proxy address cannot be used.")
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use jelly_core::EndpointHealth;
    use jelly_net::UrlRejection;

    use super::*;
    use crate::fixtures::started;

    #[test]
    fn a_rejected_url_is_invalid_input_and_a_broken_list_is_internal() {
        let reason = UrlRejection::Empty;
        let refused = url_failure(NetError::InvalidUrl { reason });
        assert_eq!(refused.code, ErrorCode::InvalidInput.into(), "{reason:?}");
        assert_eq!(refused.message, reason.message(), "{reason:?}");

        let broken = url_failure(NetError::config(
            "the endpoint list could not be read",
            io::Error::other("expected an array at line 3"),
        ));
        assert_eq!(broken.code, ErrorCode::Internal.into());
        assert!(!broken.message.contains("line 3"), "the parser's words reached the user");
    }

    #[tokio::test]
    async fn bug_a_deleted_endpoint_leaves_no_pinned_key() {
        let directory = tempfile::tempdir().unwrap();
        let services = started(directory.path()).await;
        let url = "ssl://node.example.test:50002";
        let pin = SpkiPin { sha256: [7; 32] };
        let pinned = |services: &Services| {
            let pins = services.engine().unwrap().pin_store();
            pins.get(ChainId::Bitcoin, "node.example.test", 50002)
        };
        services.add_endpoint(ChainId::Bitcoin, url, false).await.unwrap();
        let pins = services.engine().unwrap().pin_store();
        pins.put(ChainId::Bitcoin, "node.example.test", 50002, pin);
        assert_eq!(pinned(&services), Some(pin));

        services.delete_endpoint_override(ChainId::Bitcoin, url).await.unwrap();
        assert_eq!(pinned(&services), None, "in the same session");
        services.shutdown().await;

        let reopened = started(directory.path()).await;
        assert_eq!(pinned(&reopened), None, "after a restart");
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn the_key_the_user_trusts_replaces_the_pin_of_a_listed_electrum_server_only() {
        const KEY: &str = "2942cfc28196a6e2b5688567cadecbefda0dfc11eeafe2e5fa3fa1f6fee350b9";
        let directory = tempfile::tempdir().unwrap();
        let services = started(directory.path()).await;
        let url = "ssl://node.example.test:50002";
        services.trust_endpoint_key(ChainId::Bitcoin, url, KEY).await.unwrap_err();
        services.add_endpoint(ChainId::Bitcoin, url, false).await.unwrap();
        services.trust_endpoint_key(ChainId::Bitcoin, url, "2942").await.unwrap_err();
        services.trust_endpoint_key(ChainId::Bitcoin, url, KEY).await.unwrap();
        let pins = services.engine().unwrap().pin_store();
        let pinned = pins.get(ChainId::Bitcoin, "node.example.test", 50002).unwrap();
        assert_eq!(pinned.to_string(), KEY);

        let web = "https://rpc.example.test";
        services.add_endpoint(ChainId::Ethereum, web, false).await.unwrap();
        services.trust_endpoint_key(ChainId::Ethereum, web, KEY).await.unwrap_err();
        services.shutdown().await;
    }

    #[tokio::test]
    async fn an_onion_host_needs_no_permission_for_plaintext_only_behind_tor() {
        let directory = tempfile::tempdir().unwrap();
        let services = started(directory.path()).await;
        let url = "tcp://example.onion:50001";
        let refused = services.add_endpoint(ChainId::Bitcoin, url, false).await.unwrap_err();
        assert_eq!(refused.message, UrlRejection::PlaintextNotAllowed.message());

        let tor = ProxySetting::Tor { url: "127.0.0.1:9050".to_owned() };
        services.set_proxy(Some(tor)).await.unwrap();
        services.add_endpoint(ChainId::Bitcoin, url, false).await.unwrap();
        services.add_endpoint(ChainId::Bitcoin, "tcp://10.0.0.1:50001", false).await.unwrap_err();
        services.shutdown().await;
    }

    #[tokio::test]
    async fn bug_a_start_removes_the_health_record_of_an_endpoint_no_longer_listed() {
        let directory = tempfile::tempdir().unwrap();
        let services = started(directory.path()).await;
        let shipped = services.network.registry().defaults(ChainId::Ethereum).unwrap();
        let shipped = shipped.endpoints[0].url.clone();
        let removed = "https://rpc.example.test/v2?api_key=PRIVATEKEY".to_owned();
        let record = |url: &str| EndpointHealthRecord {
            chain: ChainId::Ethereum,
            url: url.to_owned(),
            health: EndpointHealth {
                score_permille: 900,
                latency_ms: None,
                last_seen_unix_secs: 1_785_000_000,
            },
        };
        let records = vec![record(&shipped), record(&removed)];
        services.engine().unwrap().put_endpoint_health(records).await.unwrap();
        services.shutdown().await;

        let reopened = started(directory.path()).await;
        let stored = reopened.engine().unwrap().list_endpoint_health().await.unwrap();
        reopened.shutdown().await;
        assert_eq!(stored, [record(&shipped)]);
    }

    #[tokio::test]
    async fn bug_a_deleted_endpoint_leaves_no_health_record_in_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let services = started(directory.path()).await;
        let url = "https://rpc.example.test/v2?api_key=PRIVATEKEY";
        services.add_endpoint(ChainId::Ethereum, url, false).await.unwrap();
        let endpoint = services.find_listed(ChainId::Ethereum, url).unwrap();
        services.network.health().record_success(&endpoint, Duration::from_millis(120));
        let saved_by_an_earlier_run = services.network.health().touched();
        services.engine().unwrap().put_endpoint_health(saved_by_an_earlier_run).await.unwrap();

        services.delete_endpoint_override(ChainId::Ethereum, url).await.unwrap();
        services.shutdown().await;

        let reopened = started(directory.path()).await;
        let stored = reopened.engine().unwrap().list_endpoint_health().await.unwrap();
        reopened.shutdown().await;
        assert!(
            stored.is_empty(),
            "the user deleted this endpoint, so its URL and the key in it should be gone, yet the \
             wallet database still holds {stored:?}"
        );
    }
}
