//! A startup timeout returns `Starting` without running the command. Work runs in a joined
//! task, so a panic becomes `Panic` instead of a promise that never settles.
//!
//! A handler takes a secret argument as `SecretText`, so nothing has to convert it before use.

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
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::CoreError;
use jelly_engine::WalletEngine;
use serde::{Serialize, Serializer};
use specta::Type;
use tauri::{AppHandle, Manager as _};
use tokio::task::spawn_blocking;
use zeroize::Zeroizing;

use crate::error::IpcError;
use crate::services::Services;
use crate::state::AppState;

const TARGET: &str = "jelly::app::command";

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

/// Of a file that the page read as a `data:` URL.
fn file_bytes(data_url: &str) -> Option<Vec<u8>> {
    let encoded = data_url.rsplit_once(',').map_or(data_url, |(_, encoded)| encoded);
    BASE64.decode(encoded).ok()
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

/// Hands `write` the downloads folder, shows the file it wrote in the file manager, and returns
/// the file's name.
async fn save_file<Fut>(
    app: &AppHandle,
    state: &AppState,
    write: impl FnOnce(WalletEngine, PathBuf) -> Fut,
) -> Result<String, IpcError>
where
    Fut: Future<Output = Result<PathBuf, CoreError>> + Send + 'static,
{
    // Linux names no downloads folder without an XDG configuration.
    let directory =
        app.path().download_dir().or_else(|_| app.path().home_dir()).map_err(|_| {
            IpcError::internal("Jelly could not find a folder to save the file in.")
        })?;
    let path = with_engine(state, |engine| write(engine, directory)).await?;
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    spawn_blocking(move || {
        if tauri_plugin_opener::reveal_item_in_dir(&path).is_err() {
            tracing::warn!(target: TARGET, "the file manager could not show the saved file");
        }
    })
    .await?;
    Ok(name)
}

/// Launching the browser can block.
async fn open_in_browser(url: String) -> Result<(), IpcError> {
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
}
