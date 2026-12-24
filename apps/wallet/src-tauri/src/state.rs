use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jelly_chains::AdapterFactory;
use jelly_core::ProxySetting;
use jelly_engine::{
    DatabaseRebuilt, EngineConfig, StartFailure, Started, StartupError, WalletEngine,
};
use jelly_net::HttpClient;
use serde::Serialize;
use specta::Type;
use tauri::async_runtime;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::error::IpcError;
use crate::services::{Services, ShellDeps, proxy_refused};

const TARGET: &str = "jelly::app::state";

const READY_WAIT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub(crate) enum Phase {
    Starting,
    Ready(Arc<Services>),
    Failed { error: IpcError, can_repair_proxy: bool, rebuilt: Option<DatabaseRebuilt> },
}

impl Phase {
    pub(crate) const fn is_terminal(&self) -> bool {
        !matches!(*self, Self::Starting)
    }

    pub(crate) fn status(&self) -> StartupStatus {
        match *self {
            Self::Starting => StartupStatus::Starting,
            Self::Ready(ref services) => {
                StartupStatus::Ready { rebuilt: services.rebuilt().cloned() }
            }
            Self::Failed { ref error, can_repair_proxy, ref rebuilt } => StartupStatus::Failed {
                error: error.clone(),
                can_repair_proxy,
                rebuilt: rebuilt.clone(),
            },
        }
    }
}

/// `Failed` also reports `rebuilt`, since a start can replace the database and then fail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartupStatus {
    Starting,
    #[serde(rename_all = "camelCase")]
    Ready {
        rebuilt: Option<DatabaseRebuilt>,
    },
    #[serde(rename_all = "camelCase")]
    Failed {
        error: IpcError,
        can_repair_proxy: bool,
        rebuilt: Option<DatabaseRebuilt>,
    },
}

pub struct AppState {
    deps: ShellDeps,
    phase: watch::Sender<Phase>,
    startup: TaskTracker,
    cancel_startup: CancellationToken,
    proxy_repair: Arc<AsyncMutex<()>>,
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("data_dir", &self.deps.data_dir)
            .field("phase", &self.phase.borrow().status())
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub fn new(deps: ShellDeps) -> Self {
        Self {
            deps,
            phase: watch::Sender::new(Phase::Starting),
            startup: TaskTracker::new(),
            cancel_startup: CancellationToken::new(),
            proxy_repair: Arc::new(AsyncMutex::new(())),
        }
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.deps.data_dir
    }

    pub fn status(&self) -> StartupStatus {
        self.phase.borrow().status()
    }

    pub(crate) fn phases(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    pub(crate) fn services_now(&self) -> Option<Arc<Services>> {
        match *self.phase.borrow() {
            Phase::Ready(ref services) => Some(Arc::clone(services)),
            Phase::Starting | Phase::Failed { .. } => None,
        }
    }

    pub(crate) async fn services(&self) -> Result<Arc<Services>, IpcError> {
        let mut phases = self.phases();
        let settle = async {
            match *phases.wait_for(Phase::is_terminal).await.expect("self holds the sender") {
                Phase::Ready(ref services) => Ok(Arc::clone(services)),
                Phase::Failed { ref error, .. } => Err(error.clone()),
                Phase::Starting => unreachable!("only a terminal phase ends the wait"),
            }
        };
        timeout(READY_WAIT, settle).await.unwrap_or_else(|_| Err(IpcError::starting()))
    }

    pub async fn engine(&self) -> Result<WalletEngine, IpcError> {
        self.services().await?.engine()
    }

    /// Startup stays failed until the app is reopened.
    pub async fn repair_proxy(&self, proxy: Option<ProxySetting>) -> Result<(), IpcError> {
        let repairing = Arc::clone(&self.proxy_repair).lock_owned().await;
        if self.cancel_startup.is_cancelled() {
            return Err(IpcError::shutting_down());
        }
        if !matches!(*self.phase.borrow(), Phase::Failed { can_repair_proxy: true, .. }) {
            return Err(IpcError::invalid_input("Proxy repair is not needed."));
        }
        HttpClient::new(proxy.as_ref()).map_err(|error| proxy_refused(&error))?;
        let deps = self.deps.clone();
        let phase = self.phase.clone();
        let cancel = self.cancel_startup.clone();
        self.startup
            .spawn(async move {
                let _repairing = repairing;
                let outcome = WalletEngine::start(
                    EngineConfig::default(),
                    deps.engine_deps(Arc::new(AdapterFactory::new())),
                )
                .await;
                let (outcome, replaced) = match outcome {
                    Ok(Started { engine, rebuilt }) => (Ok(engine), rebuilt),
                    Err(StartFailure { error, rebuilt }) => (Err(error), rebuilt),
                };
                if replaced.is_some() {
                    phase.send_modify(|phase| {
                        if let Phase::Failed { rebuilt, .. } = phase {
                            *rebuilt = replaced;
                        }
                    });
                }
                let engine = outcome?;
                let saved = if cancel.is_cancelled() {
                    Err(IpcError::shutting_down())
                } else {
                    engine.set_proxy(proxy).await.map_err(IpcError::from)
                };
                let stopped = engine.shutdown().await;
                saved?;
                stopped?;
                Ok(())
            })
            .await?
    }

    pub(crate) fn spawn_startup<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let cancel = self.cancel_startup.clone();
        // Tauri's `setup` runs outside the runtime, where `tokio::spawn` would panic.
        async_runtime::spawn(self.startup.track_future(cancel.run_until_cancelled_owned(task)));
    }

    /// The repair lock waits out a repair already admitted.
    pub(crate) async fn stop_startup(&self) {
        self.cancel_startup.cancel();
        let _repairing = self.proxy_repair.lock().await;
        self.startup.close();
        self.startup.wait().await;
    }

    pub fn finish(&self, outcome: Result<Arc<Services>, StartFailure>) {
        let phase = match outcome {
            Ok(services) => Phase::Ready(services),
            Err(StartFailure { error, rebuilt }) => {
                tracing::error!(target: TARGET, %error, "jelly couldn't start");
                let can_repair_proxy = matches!(error, StartupError::NetworkSettings { .. });
                Phase::Failed { error: IpcError::from(error), can_repair_proxy, rebuilt }
            }
        };
        if self.phase.borrow().is_terminal() {
            tracing::warn!(target: TARGET, "startup ran twice");
        }
        self.phase.send_replace(phase);
    }
}
