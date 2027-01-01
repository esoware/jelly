use jelly_core::ChainId;
use jelly_engine::{LoadingChains, StaleChain};
use tauri::State;

use crate::command::with_engine;
use crate::error::IpcError;
use crate::state::AppState;

/// Wakes sync loops instead of starting a pass, so passes can't overlap. Returns the chains
/// it woke.
#[tauri::command]
pub(crate) async fn sync_now(
    state: State<'_, AppState>,
    chain: Option<ChainId>,
) -> Result<Vec<ChainId>, IpcError> {
    with_engine(&state, async move |engine| engine.sync_now(chain).await).await
}

/// Wakes only the sync and price loops that wait out a failure.
#[tauri::command]
pub(crate) async fn network_returned(state: State<'_, AppState>) -> Result<(), IpcError> {
    if let Some(services) = state.services_now() {
        services.network_returned();
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn list_enabled_chains(
    state: State<'_, AppState>,
) -> Result<Vec<ChainId>, IpcError> {
    with_engine(&state, async move |engine| engine.list_enabled_chains().await).await
}

/// The chains whose history isn't all read yet, with the blocks a scan has left where they are
/// known.
#[tauri::command]
pub(crate) async fn list_loading_chains(
    state: State<'_, AppState>,
) -> Result<LoadingChains, IpcError> {
    with_engine(&state, async move |engine| Ok(engine.loading_chains().borrow().clone())).await
}

/// The chains that keep failing to sync.
#[tauri::command]
pub(crate) async fn list_stale_chains(
    state: State<'_, AppState>,
) -> Result<Vec<StaleChain>, IpcError> {
    with_engine(&state, async move |engine| Ok(engine.stale_chains().borrow().clone())).await
}

#[tauri::command]
pub(crate) async fn set_chain_enabled(
    state: State<'_, AppState>,
    chain: ChainId,
    is_enabled: bool,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.set_chain_enabled(chain, is_enabled).await).await
}

/// `None` restores the shipped interval for the chain.
#[tauri::command]
pub(crate) async fn set_poll_interval(
    state: State<'_, AppState>,
    chain: ChainId,
    poll_secs: Option<u32>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.set_poll_interval(chain, poll_secs).await).await
}

/// `None` starts the scan from block zero.
#[tauri::command]
pub(crate) async fn set_restore_height(
    state: State<'_, AppState>,
    chain: ChainId,
    height: Option<u64>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.set_restore_height(chain, height).await).await
}

/// Stores a height some months before the date, since a block's time is only estimated.
#[tauri::command]
pub(crate) async fn set_restore_date(
    state: State<'_, AppState>,
    chain: ChainId,
    first_used_unix_secs: i64,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.set_restore_date(chain, first_used_unix_secs).await
    })
    .await
}

/// Adds what earlier reads missed and deletes nothing.
#[tauri::command]
pub(crate) async fn read_history_again(
    state: State<'_, AppState>,
    chain: ChainId,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.read_history_again(chain).await).await
}
