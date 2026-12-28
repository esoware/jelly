use jelly_core::{FeeQuote, FeeSelection, PendingTxId, SecretText, TxId, TxRequest};
use jelly_engine::{PendingChange, PreparedTx, TxPage, TxQuery};
use tauri::{AppHandle, State};

use crate::command::{open_in_browser, save_file, with_engine};
use crate::error::IpcError;
use crate::state::AppState;

const TXID_PLACEHOLDER: &str = "{txid}";

const MAX_TXID_BYTES: usize = 128;

/// Builds nothing and reserves no funds.
#[tauri::command]
#[specta::specta]
pub(crate) async fn quote_fees(
    state: State<'_, AppState>,
    request: TxRequest,
) -> Result<FeeQuote, IpcError> {
    with_engine(&state, async move |engine| engine.quote_fees(request).await).await
}

/// Builds a transaction. Its ID authorizes what the returned preview shows, once.
#[tauri::command]
#[specta::specta]
pub(crate) async fn prepare_tx(
    state: State<'_, AppState>,
    request: TxRequest,
) -> Result<PreparedTx, IpcError> {
    with_engine(&state, async move |engine| engine.prepare_tx(request).await).await
}

/// A wrong password or a signing failure leaves the authorization usable, and a failed broadcast
/// consumes it.
#[tauri::command]
#[specta::specta]
pub(crate) async fn submit_tx(
    state: State<'_, AppState>,
    pending_id: PendingTxId,
    password: SecretText,
) -> Result<TxId, IpcError> {
    with_engine(&state, async move |engine| engine.submit_tx(pending_id, password).await).await
}

/// Reserves no funds. A fee level is raised to the network's minimum for the change.
#[tauri::command]
#[specta::specta]
pub(crate) async fn quote_change(
    state: State<'_, AppState>,
    txid: TxId,
    change: PendingChange,
    fee: FeeSelection,
) -> Result<FeeQuote, IpcError> {
    with_engine(&state, async move |engine| engine.quote_change(&txid, change, &fee).await).await
}

/// Takes only the price from `fee`. Everything else comes from the original transaction.
#[tauri::command]
#[specta::specta]
pub(crate) async fn prepare_change(
    state: State<'_, AppState>,
    txid: TxId,
    change: PendingChange,
    fee: FeeSelection,
) -> Result<PreparedTx, IpcError> {
    with_engine(&state, async move |engine| engine.prepare_change(&txid, change, &fee).await).await
}

/// Releases whatever the adapter reserved.
#[tauri::command]
#[specta::specta]
pub(crate) async fn delete_pending_tx(
    state: State<'_, AppState>,
    pending_id: PendingTxId,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.delete_pending_tx(pending_id).await).await
}

/// One keyset page.
#[tauri::command]
#[specta::specta]
pub(crate) async fn list_txs(
    state: State<'_, AppState>,
    query: TxQuery,
) -> Result<TxPage, IpcError> {
    with_engine(&state, async move |engine| engine.list_txs(query).await).await
}

/// Sends a payment again that no server has shown for a while. It stays pending whatever this
/// answers.
#[tauri::command]
#[specta::specta]
pub(crate) async fn resend_tx(state: State<'_, AppState>, txid: TxId) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.resend_tx(&txid).await).await
}

/// An empty note takes the stored one away.
#[tauri::command]
#[specta::specta]
pub(crate) async fn set_tx_note(
    state: State<'_, AppState>,
    txid: TxId,
    note: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.set_tx_note(txid, note.as_deref()).await).await
}

/// Writes every mined transaction to a CSV file in the downloads folder, shows the file in the
/// file manager, and returns its name.
#[tauri::command]
#[specta::specta]
pub(crate) async fn save_history_file(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, IpcError> {
    save_file(&app, &state, async move |engine, directory| {
        engine.save_history_file(directory).await
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn open_tx_explorer(txid: TxId) -> Result<(), IpcError> {
    let value = txid.value();
    let is_plain = !value.is_empty()
        && value.len() <= MAX_TXID_BYTES
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric());
    let template =
        jelly_chains::chains().spec(txid.chain()).explorer_tx_url.filter(|_| is_plain).ok_or_else(
            || IpcError::invalid_input("This transaction does not have a valid explorer link."),
        )?;
    open_in_browser(template.replace(TXID_PLACEHOLDER, value)).await
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, TxId};

    use super::{MAX_TXID_BYTES, open_tx_explorer};
    use crate::error::IpcError;

    #[tokio::test]
    async fn a_txid_that_could_change_the_explorer_destination_is_refused() {
        let oversized = "a".repeat(MAX_TXID_BYTES + 1);
        for chain in ChainId::ALL {
            for value in [
                "",
                "..",
                "../address/other",
                "abc?redirect=elsewhere",
                "abc#other",
                "abc%2fother",
                "abc\\other",
                "abc\" --other",
                "abc & other",
                "delta:0xabc:123",
                "https://example.invalid/",
                "file:///C:/example",
                "abc\nother",
                "abc\0other",
                "\u{200b}abc",
                &oversized,
            ] {
                let error = open_tx_explorer(TxId::new(chain, value)).await.unwrap_err();
                assert_eq!(
                    error,
                    IpcError::invalid_input(
                        "This transaction does not have a valid explorer link."
                    )
                );
            }
        }
    }
}
