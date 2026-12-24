//! A startup timeout returns `Starting` without running the command. Work runs in a joined
//! task, so a panic becomes `Panic` instead of a promise that never settles.
//!
//! Handlers move secret arguments into `secrecy` or `zeroize` types before use.

pub(crate) mod address;
pub(crate) mod app;
pub(crate) mod chain;
pub(crate) mod contact;
pub(crate) mod endpoint;
pub(crate) mod export;
pub(crate) mod money;
pub(crate) mod setting;
pub(crate) mod token;
pub(crate) mod tx;
pub(crate) mod wallet;

use std::fmt;
use std::sync::Arc;

use jelly_core::CoreError;
use jelly_engine::WalletEngine;
use serde::{Serialize, Serializer};
use specta::Type;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use zeroize::Zeroizing;

use crate::error::IpcError;
use crate::services::Services;
use crate::state::AppState;

const TARGET: &str = "jelly::app::command";

/// Deriving a key from a password can allocate 256 MiB, and so can drawing an image. The blocking
/// pool alone would let hundreds run at once.
static LARGE_WORK: Semaphore = Semaphore::const_new(16);

#[derive(Type)]
#[specta(transparent, inline)]
pub(crate) struct RevealedSecret(#[specta(type = String)] Zeroizing<String>);

impl Serialize for RevealedSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl fmt::Debug for RevealedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RevealedSecret(<redacted>)")
    }
}

impl From<Zeroizing<String>> for RevealedSecret {
    fn from(secret: Zeroizing<String>) -> Self {
        Self(secret)
    }
}

async fn with_engine<T, Fut>(
    state: &AppState,
    work: impl FnOnce(WalletEngine) -> Fut,
) -> Result<T, IpcError>
where
    Fut: Future<Output = Result<T, CoreError>> + Send + 'static,
    T: Send + 'static,
{
    let engine = state.engine().await?;
    tokio::spawn(work(engine)).await?.map_err(IpcError::from)
}

/// For work that derives a key from a password.
async fn with_password<T, Fut>(
    state: &AppState,
    work: impl FnOnce(WalletEngine) -> Fut,
) -> Result<T, IpcError>
where
    Fut: Future<Output = Result<T, CoreError>> + Send + 'static,
    T: Send + 'static,
{
    with_engine(state, |engine| {
        let work = work(engine);
        async move {
            let _slot = LARGE_WORK.acquire().await.expect("the semaphore is never closed");
            work.await
        }
    })
    .await
}

async fn with_services<T, Fut>(
    state: &AppState,
    work: impl FnOnce(Arc<Services>) -> Fut,
) -> Result<T, IpcError>
where
    Fut: Future<Output = Result<T, IpcError>> + Send + 'static,
    T: Send + 'static,
{
    let services = state.services().await?;
    tokio::spawn(work(services)).await?
}

/// Launching the browser can block.
async fn open_explorer(url: String) -> Result<(), IpcError> {
    spawn_blocking(move || {
        tauri_plugin_opener::open_url(url, None::<&str>)
            .map_err(|_| IpcError::internal("Could not open the browser."))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::{MARKER, MARKER_PHRASE};
    use zeroize::Zeroizing;

    use super::RevealedSecret;

    #[test]
    fn debug_of_a_revealed_secret_leaves_out_the_secret() {
        let revealed = RevealedSecret::from(Zeroizing::new(String::from(MARKER_PHRASE)));
        let rendered = format!("{revealed:?}");
        assert!(!rendered.contains(MARKER), "the revealed secret reached a debug rendering");
    }

    #[test]
    fn a_revealed_secret_serializes_as_its_bare_text() {
        let revealed = RevealedSecret::from(Zeroizing::new(String::from(MARKER_PHRASE)));
        assert_eq!(serde_json::to_value(&revealed).unwrap(), MARKER_PHRASE);
    }
}
