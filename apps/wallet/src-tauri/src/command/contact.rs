use jelly_core::ChainId;
use jelly_engine::ContactRecord;
use tauri::{AppHandle, Manager as _, State};
use tokio::task::spawn_blocking;

use crate::command::{TARGET, with_engine};
use crate::error::IpcError;
use crate::state::AppState;

/// Sorted by chain, then address.
#[tauri::command]
#[specta::specta]
pub(crate) async fn list_contacts(
    state: State<'_, AppState>,
) -> Result<Vec<ContactRecord>, IpcError> {
    with_engine(&state, async move |engine| engine.list_contacts().await).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn add_contact(
    state: State<'_, AppState>,
    chain: ChainId,
    address: String,
    name: String,
    note: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.add_contact(chain, &address, &name, note.as_deref()).await.map(|_| ())
    })
    .await
}

/// The contact keeps its chain.
#[tauri::command]
#[specta::specta]
pub(crate) async fn update_contact(
    state: State<'_, AppState>,
    contact_id: i64,
    address: String,
    name: String,
    note: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.update_contact(contact_id, &address, &name, note.as_deref()).await.map(|_| ())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn delete_contact(
    state: State<'_, AppState>,
    contact_id: i64,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.delete_contact(contact_id).await).await
}

/// Writes the contacts and address labels to the downloads folder, shows the file in the file
/// manager, and returns its name.
#[tauri::command]
#[specta::specta]
pub(crate) async fn save_contacts_file(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, IpcError> {
    // Linux names no downloads folder without an XDG configuration.
    let directory =
        app.path().download_dir().or_else(|_| app.path().home_dir()).map_err(|_| {
            IpcError::internal("Jelly could not find a folder to save the file in.")
        })?;
    let path =
        with_engine(&state, async move |engine| engine.save_contacts_file(directory).await).await?;
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    spawn_blocking(move || {
        if tauri_plugin_opener::reveal_item_in_dir(&path).is_err() {
            tracing::warn!(target: TARGET, "the file manager could not show the exported contacts");
        }
    })
    .await?;
    Ok(name)
}
