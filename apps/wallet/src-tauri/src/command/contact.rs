use jelly_core::ChainId;
use jelly_engine::ContactRecord;
use tauri::{AppHandle, State};

use crate::command::{save_file, with_engine};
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

/// `reference` is the destination tag or comment that the contact needs, which a payment link in
/// `address` can carry too.
#[tauri::command]
#[specta::specta]
pub(crate) async fn add_contact(
    state: State<'_, AppState>,
    chain: ChainId,
    address: String,
    reference: Option<String>,
    name: String,
    note: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        let (reference, note) = (reference.as_deref(), note.as_deref());
        engine.add_contact(chain, &address, reference, &name, note).await.map(|_| ())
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
    reference: Option<String>,
    name: String,
    note: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        let (reference, note) = (reference.as_deref(), note.as_deref());
        engine.update_contact(contact_id, &address, reference, &name, note).await.map(|_| ())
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
    save_file(&app, &state, async move |engine, directory| {
        engine.save_contacts_file(directory).await
    })
    .await
}
