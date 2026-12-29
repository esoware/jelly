use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use jelly_core::{AdapterBuilder, ChainTable, Clock, CoreError, PinStore, WalletEvent};
use jelly_store::{Recovered, Store};
use jelly_vault::{MasterKeyStore, remove_leftovers};
use serde::Serialize;
use tokio::sync::{Mutex, broadcast};
use tokio::task::spawn_blocking;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::chains::Chains;
use crate::config::EngineConfig;
use crate::error::StartupError;
use crate::events::Events;
use crate::pending::PendingTxs;
use crate::pin::{self, PinCache};
use crate::pump;
use crate::session::{LockReason, SessionSlot};
use crate::settings::{Settings, StoredSettings};
use crate::wallet::VAULT_DIR;

#[derive(Debug, Clone)]
pub struct EngineDeps {
    pub data_dir: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub keystore: Arc<dyn MasterKeyStore>,
    pub builder: Arc<dyn AdapterBuilder>,
    pub table: &'static ChainTable,
}

/// The vault files survive and are listed again, but nothing else is, so the user has to be told.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseRebuilt {
    /// Inside the data directory, which the app already shows.
    pub moved_to: String,
}

#[derive(Debug)]
pub struct Started {
    pub engine: WalletEngine,
    pub rebuilt: Option<DatabaseRebuilt>,
}

/// The next start opens the replacement and has nothing to report, so this is the only
/// chance to tell the user.
#[derive(Debug)]
pub struct StartFailure {
    pub error: StartupError,
    pub rebuilt: Option<DatabaseRebuilt>,
}

#[derive(Clone)]
pub struct WalletEngine {
    pub(crate) inner: Arc<Inner>,
}

impl fmt::Debug for WalletEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalletEngine")
            .field("is_unlocked", &self.inner.session.state().is_unlocked())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Inner {
    pub(crate) store: Store,
    pub(crate) settings: Settings,
    pub(crate) pins: Arc<PinCache>,
    pub(crate) keystore: Arc<dyn MasterKeyStore>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) builder: Arc<dyn AdapterBuilder>,
    pub(crate) table: &'static ChainTable,
    pub(crate) config: EngineConfig,
    pub(crate) data_dir: PathBuf,
    pub(crate) session: SessionSlot,
    pub(crate) chains: Chains,
    pub(crate) pending: PendingTxs,
    /// Serializes a send against adapter rebuilds and locks.
    pub(crate) sends: Arc<Mutex<()>>,
    pub(crate) events: Events,
    pub(crate) tasks: TaskTracker,
    pub(crate) cancel: CancellationToken,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner").field("data_dir", &self.data_dir).finish_non_exhaustive()
    }
}

impl WalletEngine {
    pub async fn start(config: EngineConfig, deps: EngineDeps) -> Result<Started, StartFailure> {
        let EngineDeps { data_dir, clock, keystore, builder, table } = deps;
        let (store, recovered) = Store::open(&data_dir, Arc::clone(&clock))
            .await
            .map_err(|error| StartFailure { error: error.into(), rebuilt: None })?;
        let rebuilt = match recovered {
            Recovered::No => None,
            Recovered::Rebuilt { moved_to } => {
                Some(DatabaseRebuilt { moved_to: moved_to.display().to_string() })
            }
        };
        let loaded = async {
            let settings_dir = data_dir.clone();
            let settings = spawn_blocking(move || {
                remove_leftovers(&settings_dir);
                remove_leftovers(&settings_dir.join(VAULT_DIR));
                Settings::load(&settings_dir)
            })
            .await
            .map_err(|source| StartupError::Failed {
                context: "loading the settings",
                source: Box::new(source),
            })??;
            let (pins, pin_writes) = pin::load(&store).await?;
            Ok::<_, StartupError>((settings, pins, pin_writes))
        }
        .await;
        let (settings, pins, pin_writes) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => return Err(StartFailure { error, rebuilt }),
        };
        let auto_lock = settings.read(StoredSettings::auto_lock).await;
        let (events, inbound) = Events::new(config.event_capacity.get());

        let inner = Arc::new(Inner {
            store,
            settings,
            pins,
            keystore,
            clock,
            builder,
            table,
            config,
            data_dir,
            session: SessionSlot::new(auto_lock),
            chains: Chains::default(),
            pending: PendingTxs::default(),
            sends: Arc::new(Mutex::new(())),
            events,
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new(),
        });

        let engine = Self { inner };
        if let Err(error) = engine.list_stray_vaults().await {
            tracing::warn!(target: "jelly::engine", %error, "could not look for lost wallets");
        }
        engine.inner.tasks.spawn(pump::run(
            Arc::downgrade(&engine.inner),
            inbound,
            engine.inner.config.clone(),
            engine.inner.cancel.clone(),
        ));
        engine.inner.tasks.spawn(pin::persist(
            Arc::downgrade(&engine.inner),
            pin_writes,
            engine.inner.cancel.clone(),
        ));
        Ok(Started { engine, rebuilt })
    }

    /// Holds no engine handle, so it can outlive the engine.
    pub fn pin_store(&self) -> Arc<dyn PinStore> {
        Arc::<PinCache>::clone(&self.inner.pins)
    }

    /// A slow subscriber lags instead of stalling the sync pass.
    pub fn subscribe(&self) -> broadcast::Receiver<WalletEvent> {
        self.inner.events.subscribe()
    }

    /// Locking comes first, so the keys are wiped even if a task never finishes.
    pub async fn shutdown(self) -> Result<(), CoreError> {
        {
            let _transition = self.inner.session.transition.lock().await;
            self.lock_inner(LockReason::Requested).await;
            self.inner.cancel.cancel();
        }
        self.inner.tasks.close();
        self.inner.tasks.wait().await;

        let Self { inner } = self;
        let Ok(inner) = Arc::try_unwrap(inner) else {
            tracing::warn!(
                target: "jelly::engine",
                "the database was left open because another engine handle survives"
            );
            return Ok(());
        };
        Ok(inner.store.close().await?)
    }
}

const fn assert_send_sync<T: Send + Sync>() {}
const _: () = assert_send_sync::<WalletEngine>();
const _: () = assert_send_sync::<Started>();
