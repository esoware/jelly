use jelly_core::ChainId;
use jelly_engine::ContactRecord;
use tauri::State;

use crate::command::with_engine;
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

/// `reference` is the destination tag or comment that the contact needs.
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
