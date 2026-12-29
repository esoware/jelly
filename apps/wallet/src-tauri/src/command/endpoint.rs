use jelly_core::{ChainId, Transport};
use jelly_net::{EndpointOrigin, EndpointStatus, PlaintextPolicy, ProbeReport};
use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::command::with_services;
use crate::error::IpcError;
use crate::state::AppState;

/// `url` is the canonical key the other endpoint commands take.
#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EndpointRecord {
    url: String,
    transport: Transport,
    origin: EndpointOrigin,
    note: Option<String>,
    is_enabled: bool,
}

impl From<&EndpointStatus> for EndpointRecord {
    fn from(status: &EndpointStatus) -> Self {
        Self {
            url: status.endpoint.url().to_owned(),
            transport: status.endpoint.transport(),
            origin: status.endpoint.origin(),
            note: status.endpoint.note().map(ToOwned::to_owned),
            is_enabled: status.is_enabled,
        }
    }
}

/// Includes disabled endpoints, pinned first, then custom, then shipped.
#[tauri::command]
#[specta::specta]
pub(crate) async fn list_endpoints(
    state: State<'_, AppState>,
    chain: ChainId,
) -> Result<Vec<EndpointRecord>, IpcError> {
    with_services(&state, async move |services| {
        Ok(services.configured_endpoints(chain)?.iter().map(EndpointRecord::from).collect())
    })
    .await
}

/// Re-enables a listed URL instead of adding it twice, and leaves its pin alone.
///
/// Plaintext outside loopback needs `should_allow_insecure`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn add_endpoint(
    state: State<'_, AppState>,
    chain: ChainId,
    url: String,
    should_allow_insecure: bool,
) -> Result<(), IpcError> {
    let plaintext = if should_allow_insecure {
        PlaintextPolicy::Allowed
    } else {
        PlaintextPolicy::LoopbackOnly
    };
    with_services(&state, async move |services| services.add_endpoint(chain, &url, plaintext).await)
        .await
}

/// Removes a custom endpoint, or restores a shipped one's defaults.
#[tauri::command]
#[specta::specta]
pub(crate) async fn delete_endpoint_override(
    state: State<'_, AppState>,
    chain: ChainId,
    url: String,
) -> Result<(), IpcError> {
    with_services(&state, async move |services| {
        services.delete_endpoint_override(chain, &url).await
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn set_endpoint_enabled(
    state: State<'_, AppState>,
    chain: ChainId,
    url: String,
    is_enabled: bool,
) -> Result<(), IpcError> {
    with_services(&state, async move |services| {
        services.set_endpoint_enabled(chain, &url, is_enabled).await
    })
    .await
}

/// A pinned endpoint is listed first, and a read tries it first unless it failed a moment ago.
#[tauri::command]
#[specta::specta]
pub(crate) async fn set_endpoint_pinned(
    state: State<'_, AppState>,
    chain: ChainId,
    url: String,
    is_pinned: bool,
) -> Result<(), IpcError> {
    with_services(&state, async move |services| {
        services.set_endpoint_pinned(chain, &url, is_pinned).await
    })
    .await
}

/// Checks which network the endpoint serves, or only that a REST service answers.
#[tauri::command]
#[specta::specta]
pub(crate) async fn probe_endpoint(
    state: State<'_, AppState>,
    chain: ChainId,
    url: String,
) -> Result<ProbeReport, IpcError> {
    with_services(&state, async move |services| services.probe_endpoint(chain, &url).await).await
}

/// Takes the key a [`ProbeReport::KeyChanged`] named, once the user confirmed it.
#[tauri::command]
#[specta::specta]
pub(crate) async fn trust_endpoint_key(
    state: State<'_, AppState>,
    chain: ChainId,
    url: String,
    spki_sha256: String,
) -> Result<(), IpcError> {
    with_services(&state, async move |services| {
        services.trust_endpoint_key(chain, &url, &spki_sha256).await
    })
    .await
}
