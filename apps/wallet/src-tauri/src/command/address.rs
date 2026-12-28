use jelly_core::{
    Amount, ChainId, CoreError, DerivationPath, PaymentRequest, ScriptKind, SecretText,
};
use jelly_engine::{AddressRecord, SearchOutcome, SearchProgress, UnlistedKey};
use tauri::State;
use tauri::ipc::Channel;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;

use crate::command::{file_bytes, open_in_browser, with_engine};
use crate::error::IpcError;
use crate::qr::{self, QrError};
use crate::state::AppState;

const ADDRESS_PLACEHOLDER: &str = "{address}";

/// One can take half a gigabyte.
static QR_READINGS: Semaphore = Semaphore::const_new(1);

#[tauri::command]
#[specta::specta]
pub(crate) async fn list_addresses(
    state: State<'_, AppState>,
    chain: ChainId,
) -> Result<Vec<AddressRecord>, IpcError> {
    with_engine(&state, async move |engine| engine.list_addresses(Some(chain)).await).await
}

/// Those the wallet has no key for, on every chain. They're left out of `list_addresses`, and no
/// money should be sent to one. `delete_address` removes one.
#[tauri::command]
#[specta::specta]
pub(crate) async fn list_mismatched_addresses(
    state: State<'_, AppState>,
) -> Result<Vec<AddressRecord>, IpcError> {
    with_engine(&state, async move |engine| engine.list_mismatched_addresses().await).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn list_unlisted_keys(
    state: State<'_, AppState>,
) -> Result<Vec<UnlistedKey>, IpcError> {
    with_engine(&state, async move |engine| engine.list_unlisted_keys().await).await
}

/// Lists an unlisted key's address on one of its chains.
#[tauri::command]
#[specta::specta]
pub(crate) async fn adopt_key(
    state: State<'_, AppState>,
    vault_entry: String,
    chain: ChainId,
    script: Option<ScriptKind>,
    label: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.adopt_key(&vault_entry, chain, script, label).await.map(|_| ())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn delete_unlisted_key(
    state: State<'_, AppState>,
    vault_entry: String,
    password: SecretText,
    confirmation: String,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.delete_unlisted_key(&vault_entry, password, &confirmation).await
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn open_address_explorer(chain: ChainId, address: String) -> Result<(), IpcError> {
    let chains = jelly_chains::chains();
    let template = chains
        .spec(chain)
        .explorer_address_url
        .ok_or_else(|| IpcError::invalid_input("This chain does not have an address explorer."))?;
    let address = chains.validate_address(chain, &address).map_err(CoreError::from)?;
    open_in_browser(template.replace(ADDRESS_PLACEHOLDER, address.value())).await
}

/// Derives the lowest free index on the script's path, and answers with the new row's ID.
#[tauri::command]
#[specta::specta]
pub(crate) async fn add_address(
    state: State<'_, AppState>,
    chain: ChainId,
    script: Option<ScriptKind>,
    label: Option<String>,
) -> Result<i64, IpcError> {
    with_engine(&state, async move |engine| {
        engine.add_address(chain, script, label).await.map(|added| added.id)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn add_address_at(
    state: State<'_, AppState>,
    chain: ChainId,
    path: DerivationPath,
    script: Option<ScriptKind>,
    label: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.add_address_at(chain, &path, script, label).await.map(|_| ())
    })
    .await
}

/// The seed phrase can't restore the new key.
#[tauri::command]
#[specta::specta]
pub(crate) async fn create_imported_address(
    state: State<'_, AppState>,
    chain: ChainId,
    script: Option<ScriptKind>,
    label: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.create_imported_address(chain, script, label).await.map(|_| ())
    })
    .await
}

/// `key_password` is the keystore-v3 password. Every other format ignores it.
#[tauri::command]
#[specta::specta]
pub(crate) async fn import_private_key(
    state: State<'_, AppState>,
    chain: ChainId,
    input: SecretText,
    key_password: Option<SecretText>,
    script: Option<ScriptKind>,
    label: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.import_private_key(chain, input, key_password, script, label).await.map(|_| ())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn set_address_label(
    state: State<'_, AppState>,
    address_id: i64,
    label: Option<String>,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.set_address_label(address_id, label).await.map(|_| ())
    })
    .await
}

/// Whether a payment from any of these addresses has not settled yet.
#[tauri::command]
#[specta::specta]
pub(crate) async fn has_pending_sends(
    state: State<'_, AppState>,
    address_ids: Vec<i64>,
) -> Result<bool, IpcError> {
    with_engine(&state, async move |engine| engine.has_pending_sends(&address_ids).await).await
}

/// Refused for the last address on a standalone key, which only `delete_key` removes.
#[tauri::command]
#[specta::specta]
pub(crate) async fn delete_address(
    state: State<'_, AppState>,
    address_id: i64,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.delete_address(address_id).await).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn delete_key(
    state: State<'_, AppState>,
    address_id: i64,
    password: SecretText,
    confirmation: String,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| {
        engine.delete_key(address_id, password, &confirmation).await
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn read_payment_request(
    chain: ChainId,
    value: String,
) -> Result<PaymentRequest, IpcError> {
    Ok(jelly_chains::chains().payment_request(chain, &value).map_err(CoreError::from)?)
}

/// The link that asks for `amount` of the coin, for a chain with `hasPaymentLinks`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn write_payment_link(
    chain: ChainId,
    address: String,
    amount: Amount,
) -> Result<String, IpcError> {
    Ok(jelly_chains::chains().payment_link(chain, &address, amount).map_err(CoreError::from)?)
}

/// `image` is a PNG or JPEG file as a `data:` URL. The text of its code is unchecked.
#[tauri::command]
#[specta::specta]
pub(crate) async fn read_qr_code(image: String) -> Result<String, IpcError> {
    let slot = QR_READINGS.acquire().await.expect("the semaphore is never closed");
    let read = spawn_blocking(move || {
        let _slot = slot;
        qr::read(&file_bytes(&image).ok_or(QrError::Unreadable)?)
    });
    read.await?.map_err(|error| IpcError::invalid_input(error.copy()))
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn get_xpub(
    state: State<'_, AppState>,
    path: DerivationPath,
) -> Result<String, IpcError> {
    with_engine(&state, async move |engine| engine.get_xpub(&path).await).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn get_xpub_for_address(
    state: State<'_, AppState>,
    address_id: i64,
) -> Result<Option<String>, IpcError> {
    with_engine(&state, async move |engine| engine.get_xpub_for_address(address_id).await).await
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, ErrorCode};

    use super::open_address_explorer;
    use crate::error::IpcError;

    #[tokio::test]
    async fn an_address_that_could_change_the_explorer_destination_is_refused() {
        for chain in ChainId::ALL {
            for address in [
                "",
                "..",
                "../address/other",
                "abc?redirect=elsewhere",
                "abc#other",
                "abc%2fother",
                "abc\\other",
                "abc\" --other",
                "abc & other",
                "https://example.invalid/",
                "file:///C:/example",
                "abc\nother",
                "abc\0other",
                "\u{200b}abc",
            ] {
                let error = open_address_explorer(chain, address.to_owned()).await.unwrap_err();
                assert_eq!(error.code, ErrorCode::InvalidInput.into());
            }
        }
    }

    #[tokio::test]
    async fn a_chain_without_an_address_explorer_is_refused() {
        let error = open_address_explorer(ChainId::Monero, String::new()).await.unwrap_err();
        assert_eq!(error, IpcError::invalid_input("This chain does not have an address explorer."));
    }
}

/// Proves control of the address and moves nothing. Takes the wallet password even while the wallet
/// is open.
#[tauri::command]
#[specta::specta]
pub(crate) async fn sign_message(
    state: State<'_, AppState>,
    address_id: i64,
    text: String,
    password: SecretText,
) -> Result<String, IpcError> {
    with_engine(&state, async move |engine| engine.sign_message(address_id, text, password).await)
        .await
}

/// Adds the addresses of the phrase that the chain shows in use, and runs until the search ends,
/// which can take minutes. It shows servers which addresses belong together.
#[tauri::command]
#[specta::specta]
pub(crate) async fn find_used_addresses(
    state: State<'_, AppState>,
    chain: ChainId,
    progress: Channel<SearchProgress>,
) -> Result<SearchOutcome, IpcError> {
    with_engine(&state, async move |engine| {
        // A page that is gone has nothing left to update.
        let report = |step| drop(progress.send(step));
        engine.find_used_addresses(chain, report).await
    })
    .await
}

/// What the search added stays.
#[tauri::command]
#[specta::specta]
pub(crate) async fn stop_address_search(
    state: State<'_, AppState>,
    chain: ChainId,
) -> Result<(), IpcError> {
    with_engine(&state, async move |engine| engine.stop_address_search(chain).await).await
}
