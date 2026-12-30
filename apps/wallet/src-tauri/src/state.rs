use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jelly_engine::{DatabaseRebuilt, StartFailure, WalletEngine};
use serde::Serialize;
use specta::Type;
use tauri::async_runtime;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::error::IpcError;
use crate::services::Services;

const TARGET: &str = "jelly::app::state";

const READY_WAIT: Duration = Duration::from_secs(20);

#[derive(Debug)]
enum Phase {
    Starting,
    Ready(Arc<Services>),
    Failed { error: IpcError, rebuilt: Option<DatabaseRebuilt> },
}

impl Phase {
    const fn is_terminal(&self) -> bool {
        !matches!(*self, Self::Starting)
    }

    fn status(&self) -> StartupStatus {
        match *self {
            Self::Starting => StartupStatus::Starting,
            Self::Ready(ref services) => {
                StartupStatus::Ready { rebuilt: services.rebuilt().cloned() }
            }
            Self::Failed { ref error, ref rebuilt } => {
                StartupStatus::Failed { error: error.clone(), rebuilt: rebuilt.clone() }
            }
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
        rebuilt: Option<DatabaseRebuilt>,
    },
}

pub struct AppState {
    data_dir: PathBuf,
    phase: watch::Sender<Phase>,
    startup: TaskTracker,
    cancel_startup: CancellationToken,
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("data_dir", &self.data_dir)
            .field("phase", &self.phase.borrow().status())
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            phase: watch::Sender::new(Phase::Starting),
            startup: TaskTracker::new(),
            cancel_startup: CancellationToken::new(),
        }
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn status(&self) -> StartupStatus {
        self.phase.borrow().status()
    }

    pub(crate) fn services_now(&self) -> Option<Arc<Services>> {
        match *self.phase.borrow() {
            Phase::Ready(ref services) => Some(Arc::clone(services)),
            Phase::Starting | Phase::Failed { .. } => None,
        }
    }

    pub(crate) async fn services(&self) -> Result<Arc<Services>, IpcError> {
        let mut phases = self.phase.subscribe();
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

    pub(crate) fn spawn_startup<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let cancel = self.cancel_startup.clone();
        // Tauri's `setup` runs outside the runtime, where `tokio::spawn` would panic.
        async_runtime::spawn(self.startup.track_future(cancel.run_until_cancelled_owned(task)));
    }

    pub(crate) async fn stop_startup(&self) {
        self.cancel_startup.cancel();
        self.startup.close();
        self.startup.wait().await;
    }

    pub fn finish(&self, outcome: Result<Arc<Services>, StartFailure>) {
        let phase = match outcome {
            Ok(services) => Phase::Ready(services),
            Err(StartFailure { error, rebuilt }) => {
                tracing::error!(target: TARGET, %error, "jelly couldn't start");
                Phase::Failed { error: IpcError::from(error), rebuilt }
            }
        };
        self.phase.send_replace(phase);
    }
}
