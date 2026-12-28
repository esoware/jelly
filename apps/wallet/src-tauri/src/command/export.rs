use jelly_core::{ChainId, SecretText, TxId};
use tauri::{State, WebviewWindow};

use crate::command::{RevealedSecret, TARGET, with_engine};
use crate::error::IpcError;
use crate::state::AppState;

/// Takes the wallet password even while the wallet is open. The frontend must protect the
/// window while it shows the phrase.
#[tauri::command]
#[specta::specta]
pub(crate) async fn export_seed_phrase(
    state: State<'_, AppState>,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_seed_phrase(password).await.map(RevealedSecret::from)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn export_seed_passphrase(
    state: State<'_, AppState>,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_seed_passphrase(password).await.map(RevealedSecret::from)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn export_seed_entropy_hex(
    state: State<'_, AppState>,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_seed_entropy_hex(password).await.map(RevealedSecret::from)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn export_account_seed(
    state: State<'_, AppState>,
    chain: ChainId,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_account_seed(chain, password).await.map(RevealedSecret::from)
    })
    .await
}

/// Shows every payment to the account and spends nothing.
#[tauri::command]
#[specta::specta]
pub(crate) async fn export_account_view_key(
    state: State<'_, AppState>,
    chain: ChainId,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_account_view_key(chain, password).await.map(RevealedSecret::from)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn export_private_key(
    state: State<'_, AppState>,
    address_id: i64,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_private_key(address_id, password).await.map(RevealedSecret::from)
    })
    .await
}

/// Proves what the payment sent to the address it paid, and spends nothing.
#[tauri::command]
#[specta::specta]
pub(crate) async fn export_tx_key(
    state: State<'_, AppState>,
    txid: TxId,
    password: SecretText,
) -> Result<RevealedSecret, IpcError> {
    with_engine(&state, async move |engine| {
        engine.export_tx_key(&txid, password).await.map(RevealedSecret::from)
    })
    .await
}

/// The component that shows the secret turns protection off on cleanup.
// Not async, so Tauri runs it on the main thread, where calls keep their order and the window is
// protected before this answers.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri passes a command its window by value")]
pub(crate) fn set_secret_screen(window: WebviewWindow, is_protected: bool) -> Result<(), IpcError> {
    window.set_content_protected(is_protected).map_err(|error| {
        tracing::warn!(target: TARGET, %error, is_protected, "screen capture protection was refused");
        IpcError::internal("The window could not change screen capture protection.")
    })
}
