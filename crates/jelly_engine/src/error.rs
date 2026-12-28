use std::io;

use jelly_core::{BoxedSource, CoreError};
use jelly_store::StoreError;
use jelly_vault::VaultError;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::{JoinError, spawn_blocking};

/// Each one can allocate 256 MiB, and the blocking pool alone would run hundreds at once.
static DERIVATIONS: Semaphore = Semaphore::const_new(8);

/// Startup never panics, so every failure it can hit is a variant here.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error("The wallet database is schema v{found}, but this build supports v{supported}.")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("Another program is using Jelly's files. Close any other copy of Jelly and try again.")]
    DatabaseLocked,
    #[error("The data directory cannot be written to.")]
    DataDirUnwritable {
        #[source]
        source: io::Error,
    },
    #[error("The platform credential store did not start.")]
    KeychainUnavailable,
    #[error("The wallet database is damaged, and Jelly could not replace it.")]
    Corrupt,
    #[error("The settings file is not valid.")]
    SettingsInvalid {
        #[source]
        source: BoxedSource,
    },
    #[error("The saved network settings cannot be used.")]
    NetworkSettings {
        #[source]
        source: BoxedSource,
    },
    #[error("Startup failed while {context}.")]
    Failed {
        context: &'static str,
        #[source]
        source: BoxedSource,
    },
}

impl From<StoreError> for StartupError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::SchemaTooNew { found, supported } => {
                Self::SchemaTooNew { found, supported }
            }
            StoreError::Corrupt => Self::Corrupt,
            StoreError::Busy => Self::DatabaseLocked,
            StoreError::Io { source, .. } => Self::DataDirUnwritable { source },
            other @ (StoreError::NotFound { .. }
            | StoreError::AlreadyExists { .. }
            | StoreError::MissingReference { .. }
            | StoreError::Rejected { .. }
            | StoreError::Decode { .. }
            | StoreError::Overflow { .. }
            | StoreError::DiskFull
            | StoreError::ReadOnly
            | StoreError::Clock(_)
            | StoreError::Sqlite { .. }
            | StoreError::Internal { .. }
            | StoreError::Task(_)) => {
                Self::Failed { context: "opening the wallet database", source: Box::new(other) }
            }
        }
    }
}

impl From<VaultError> for StartupError {
    fn from(error: VaultError) -> Self {
        match error {
            VaultError::KeychainUnavailable | VaultError::Keychain(_) => Self::KeychainUnavailable,
            other @ (VaultError::WrongPassword
            | VaultError::FileNotFound(_)
            | VaultError::AlreadyExists(_)
            | VaultError::KeychainMissing
            | VaultError::KeychainOccupied
            | VaultError::KeychainMalformed
            | VaultError::Malformed(_)
            | VaultError::Corrupt { .. }
            | VaultError::UnsupportedVersion { .. }
            | VaultError::UnsupportedPayloadVersion { .. }
            | VaultError::WeakKdfParams { .. }
            | VaultError::KdfParams(_)
            | VaultError::InvalidEntryId
            | VaultError::EntryNotFound(_)
            | VaultError::NoEntryOfKind(_)
            | VaultError::NotKeyMaterial(_)
            | VaultError::Io { .. }
            | VaultError::Entropy(_)
            | VaultError::Internal { .. }) => {
                Self::Failed { context: "checking the credential store", source: Box::new(other) }
            }
        }
    }
}

pub(crate) fn task_error(error: JoinError) -> CoreError {
    CoreError::internal("an engine background task did not finish", error)
}

/// The blocking closure has to hold it, since dropping the caller doesn't stop the derivation.
pub(crate) async fn derivation_slot() -> SemaphorePermit<'static> {
    DERIVATIONS.acquire().await.expect("the semaphore is never closed")
}

pub(crate) async fn blocking<T, E>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, CoreError>
where
    T: Send + 'static,
    E: Send + 'static,
    CoreError: From<E>,
{
    Ok(spawn_blocking(work).await.map_err(task_error)??)
}
