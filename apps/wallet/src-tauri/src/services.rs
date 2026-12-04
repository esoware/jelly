use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use jelly_chains::AdapterFactory;
use jelly_core::{
    AdapterBuilder, AssetId, Clock, CoreError, EndpointHealthRecord, FiatCurrency, ProxySetting,
};
use jelly_engine::{
    DatabaseRebuilt, EngineConfig, EngineDeps, StartFailure, Started, StartupError, WalletEngine,
};
use jelly_net::{EndpointRegistry, NetError, Network};
use jelly_prices::{
    CandleInterval, Fetch, PriceChart, PriceCharts, PriceFeed, PriceFeedConfig, PriceHistoryFeed,
};
use jelly_vault::MasterKeyStore;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::error::IpcError;

const TARGET: &str = "jelly::app::services";

#[derive(Debug, Default)]
pub struct ShellConfig {
    pub engine: EngineConfig,
    pub prices: PriceFeedConfig,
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
    prices: PriceFeed,
    price_history: PriceHistoryFeed,
    price_charts: PriceCharts,
    price_feed_switch: watch::Sender<bool>,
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

            load_endpoint_overrides(&engine, network.registry()).await.map_err(unreadable)?;
            let health_records = engine.list_endpoint_health().await.map_err(unreadable)?;
            for EndpointHealthRecord { chain, url, health } in health_records {
                network.health().restore(chain, url, health);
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

        let fetch: Arc<dyn Fetch> = Arc::<Network>::clone(&network);
        let (price_history, history_loader) =
            PriceHistoryFeed::new(&config.prices, Arc::clone(&fetch), Arc::clone(&clock));
        let price_charts = PriceCharts::new(&config.prices, Arc::clone(&fetch), Arc::clone(&clock));
        let (prices, poller) = PriceFeed::new(&config.prices, settings.fiat_currency, fetch, clock);
        let (price_feed_switch, enabled) = watch::channel(settings.is_price_feed_enabled);

        let services = Arc::new(Self {
            engine: Mutex::new(Some(engine)),
            network,
            proxy_write: AsyncMutex::new(()),
            endpoint_reload: AsyncMutex::new(()),
            prices,
            price_history,
            price_charts,
            price_feed_switch,
            rebuilt,
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new(),
        });
        services.spawn(history_loader.run(enabled.clone()));
        services.spawn(poller.run(enabled));
        Ok(services)
    }

    pub(crate) const fn rebuilt(&self) -> Option<&DatabaseRebuilt> {
        self.rebuilt.as_ref()
    }

    pub fn engine(&self) -> Result<WalletEngine, IpcError> {
        self.engine.lock().clone().ok_or_else(IpcError::shutting_down)
    }

    pub fn network(&self) -> &Network {
        &self.network
    }

    pub const fn prices(&self) -> &PriceFeed {
        &self.prices
    }

    pub(crate) const fn price_history(&self) -> &PriceHistoryFeed {
        &self.price_history
    }

    pub(crate) async fn price_chart(
        &self,
        asset: AssetId,
        interval: CandleInterval,
    ) -> Result<PriceChart, IpcError> {
        if !*self.price_feed_switch.borrow() {
            return Err(IpcError::prices_unavailable());
        }
        self.price_charts.chart(asset, interval, self.prices.currency()).await.map_err(|error| {
            tracing::warn!(target: TARGET, %error, "a price chart wasn't loaded");
            IpcError::prices_unavailable()
        })
    }

    pub(crate) async fn set_price_feed_enabled(&self, is_enabled: bool) -> Result<(), IpcError> {
        self.engine()?.set_price_feed_enabled(is_enabled).await?;
        self.price_feed_switch.send_replace(is_enabled);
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

    pub async fn endpoints_changed(&self) -> Result<(), IpcError> {
        let engine = self.engine()?;
        let _reloading = self.endpoint_reload.lock().await;
        load_endpoint_overrides(&engine, self.network.registry()).await?;
        engine.endpoints_changed();
        Ok(())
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
        if let Err(error) = engine.put_endpoint_health(self.network.health().touched()).await {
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
    let mut overrides = Vec::new();
    for (chain, endpoint) in engine.list_endpoints().await? {
        let Err(validation) = registry.parse_stored(chain, &endpoint.url) else {
            overrides.push((chain, endpoint));
            continue;
        };
        let transport = jelly_chains::chains().spec(chain).transport_for(&endpoint.url);
        match engine.delete_endpoint(chain, endpoint.url).await {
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
    registry.load_overrides(overrides);
    Ok(())
}

fn unreadable(source: CoreError) -> StartupError {
    StartupError::Failed { context: "reading the wallet database", source: Box::new(source) }
}

pub(crate) fn proxy_refused(error: &NetError) -> IpcError {
    tracing::warn!(target: TARGET, %error, "the outbound route was refused");
    IpcError::invalid_input("That proxy address cannot be used.")
}
