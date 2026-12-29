use std::collections::BTreeSet;
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Address, ChainEntry, ChainId, ChainSpec, ChainTable, CoreError, DerivationPath, ImportedKey,
    KeyError, KeyKind, KeyMaterial, KeySource, ScriptKind, SecretText,
};
use jelly_keypair::{
    Bip32Path, PathTemplate, account_prefix, child_index, generate_key, parse_path, purpose_of,
    stored_path,
};
use jelly_mnemonic::Mnemonic;
use jelly_store::{AddressRow, NewAddress, TxFilter};
use jelly_vault::{BlobContent, EntryId, SecretBlob};
use secrecy::SecretString;
use serde::Serialize;
use tokio::time::sleep;
use zeroize::Zeroizing;

use crate::error::derivation_slot;
use crate::session::Session;
use crate::tx::is_pending_send;
use crate::wallet::ACCOUNT_INDEX;
use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::address";

const DELETE_KEY_CONFIRMATION: &str = "DELETE";

const ALLOCATION_ATTEMPTS: u32 = 8;

const SCRIPT_PROBE_RETRY: Duration = Duration::from_secs(60);

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddressRecord {
    pub id: i64,
    pub chain: ChainId,
    pub address: String,
    pub source: KeySource,
    pub script_kind: Option<ScriptKind>,
    pub label: Option<String>,
    pub derivation_index: Option<u32>,
}

impl From<AddressRow> for AddressRecord {
    fn from(row: AddressRow) -> Self {
        Self {
            id: row.id,
            chain: row.chain,
            address: row.address,
            source: row.source,
            script_kind: row.script_kind,
            label: row.label,
            derivation_index: row.derivation_index,
        }
    }
}

struct StandaloneKey {
    material: KeyMaterial,
    script_kind: Option<ScriptKind>,
    address: String,
}

impl StandaloneKey {
    fn new(
        entry: &dyn ChainEntry,
        material: KeyMaterial,
        script: Option<ScriptKind>,
    ) -> Result<Self, CoreError> {
        let script_kind = entry.spec().resolve_script(None, script)?;
        let address = entry.address(&material, script_kind)?;
        Ok(Self { material, script_kind, address })
    }
}

impl WalletEngine {
    pub async fn list_addresses(
        &self,
        chain: Option<ChainId>,
    ) -> Result<Vec<AddressRecord>, CoreError> {
        let session = self.require_session().await?;
        let rows = self.inner.store.list_addresses(session.wallet_id(), chain).await?;
        let rows = derive::verify_rows(&session, rows).await?;
        Ok(rows.into_iter().map(AddressRecord::from).collect())
    }

    pub async fn add_address(
        &self,
        chain: ChainId,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let session = self.require_session().await?;
        let spec = self.inner.table.spec(chain);
        if spec.has_subaddresses {
            return self.add_subaddress_for(&session, chain, script, label).await;
        }
        let family = family_for(spec, script);
        // TON's wallet versions share one path family, so only a same-flavor address takes
        // an index.
        let flavor = spec.resolve_script(None, script)?;
        let mut refused: Vec<DerivationPath> = Vec::new();
        loop {
            let rows = self.inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
            let used_paths =
                rows.iter().filter(|row| row.script_kind == flavor).filter_map(|row| {
                    match row.source {
                        KeySource::Derived { ref path } => Some(path),
                        KeySource::Imported { .. } | KeySource::Subaddress { .. } => None,
                    }
                });
            let path = family.path_at(family.next_index(used_paths.chain(&refused)))?;
            let held = stored_path(&path);
            let outcome = self.insert_derived(&session, chain, path, script, label.clone()).await;
            match outcome {
                // Another call took the index, or the wallet holds its address as an imported key.
                Err(CoreError::AlreadyExists { .. }) => refused.push(held),
                Ok(added) => {
                    self.adopt_used_scripts(&session, &added);
                    return Ok(added);
                }
                other => return other,
            }
        }
    }

    pub async fn add_address_at(
        &self,
        chain: ChainId,
        path: &DerivationPath,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let session = self.require_session().await?;
        if self.inner.table.spec(chain).has_subaddresses {
            return Err(CoreError::Unsupported(
                "this chain's addresses are subaddresses of the wallet account, not derivations",
            ));
        }
        let bip32_path = parse_path(path.as_str())?;
        let added = self.insert_derived(&session, chain, bip32_path, script, label).await?;
        self.adopt_used_scripts(&session, &added);
        Ok(added)
    }

    /// `(0, 0)` is the account's primary address, so the first call hands that out.
    async fn add_subaddress_for(
        &self,
        session: &Arc<Session>,
        chain: ChainId,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        // Only refuses a requested flavor, since a subaddress chain has none.
        session.entry(chain).spec().resolve_script(None, script)?;
        let major = ACCOUNT_INDEX;
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let rows = self.inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
            let minor = next_minor(&rows, major);
            match self.insert_subaddress(session, chain, major, minor, label.clone()).await {
                Err(CoreError::AlreadyExists { .. }) if attempt < ALLOCATION_ATTEMPTS => {}
                Ok(added) => {
                    self.register_subaddress(chain, major, minor).await;
                    return Ok(added);
                }
                other => return other,
            }
        }
    }

    pub(crate) async fn insert_subaddress(
        &self,
        session: &Arc<Session>,
        chain: ChainId,
        major: u32,
        minor: u32,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let address = session
            .derive(move |session| {
                let account = session.account_key(chain)?;
                Ok::<_, CoreError>(session.entry(chain).subaddress(account, major, minor)?)
            })
            .await?;
        let new = NewAddress {
            wallet_id: session.wallet_id(),
            chain,
            address,
            source: KeySource::Subaddress { major, minor },
            script_kind: None,
            derivation_index: Some(minor),
            label,
        };
        self.insert_address(new).await
    }

    pub async fn create_imported_address(
        &self,
        chain: ChainId,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let session = self.require_session().await?;
        require_standalone_keys(self.inner.table.spec(chain))?;
        let key = session
            .derive(move |session| {
                let entry = session.entry(chain);
                StandaloneKey::new(entry, generate_key(entry.spec().key_kind)?, script)
            })
            .await?;
        self.store_imported(&session, chain, key, label).await
    }

    /// `key_password` unlocks a keystore-v3 file and is ignored otherwise.
    ///
    /// With no `script`, a type the key names, like Electrum's `p2wpkh:` prefix, beats the
    /// chain default.
    pub async fn import_private_key(
        &self,
        chain: ChainId,
        input: SecretText,
        key_password: Option<SecretText>,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let session = self.require_session().await?;
        require_standalone_keys(self.inner.table.spec(chain))?;
        let table = self.inner.table;
        let slot = derivation_slot().await;
        // A keystore file's KDF can run for a second.
        let key = session
            .derive(move |session| {
                let _slot = slot;
                let ImportedKey { material, named_script } = input
                    .with_str(|input| import_key(table, chain, input, key_password.as_ref()))?;
                StandaloneKey::new(session.entry(chain), material, script.or(named_script))
            })
            .await?;
        let added = self.store_imported(&session, chain, key, label).await?;
        self.adopt_used_scripts(&session, &added);
        Ok(added)
    }

    pub async fn set_address_label(
        &self,
        address_id: i64,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let session = self.require_session().await?;
        self.require_row(session.wallet_id(), address_id).await?;
        let row = self.inner.store.set_address_label(address_id, label).await?;
        Ok(AddressRecord::from(row))
    }

    /// Whether a payment from any of these addresses has not settled yet.
    pub async fn has_pending_sends(&self, address_ids: &[i64]) -> Result<bool, CoreError> {
        let session = self.require_session().await?;
        for &address_id in address_ids {
            let filter =
                TxFilter { address_id: Some(address_id), ..TxFilter::new(session.wallet_id()) };
            if self.inner.store.list_txs(filter).await?.rows.iter().any(is_pending_send) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Refuses the last address of a standalone key, so deleting an address never loses a
    /// key.
    pub async fn delete_address(&self, address_id: i64) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        if matches!(row.source, KeySource::Subaddress { major: 0, minor: 0 })
            && self.inner.store.list_addresses(row.wallet_id, Some(row.chain)).await?.len() > 1
        {
            return Err(CoreError::invalid_input(
                "The change of every payment goes to this address, so it has to stay while the \
                 account has other addresses.",
            ));
        }
        if matches!(row.source, KeySource::Imported { .. })
            && self.key_holders(session.wallet_id(), &row).await?.len() < 2
        {
            return Err(CoreError::Unsupported("a standalone key is deleted along with its key"));
        }
        Ok(self.inner.store.delete_address(address_id).await?)
    }

    pub async fn delete_key(
        &self,
        address_id: i64,
        password: SecretString,
        confirmation: &str,
    ) -> Result<(), CoreError> {
        if confirmation != DELETE_KEY_CONFIRMATION {
            return Err(CoreError::ConfirmationRequired {
                expected: String::from(DELETE_KEY_CONFIRMATION),
            });
        }
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        let KeySource::Imported { ref vault_entry } = row.source else {
            return Err(CoreError::Unsupported("only a standalone key can be deleted"));
        };
        let entry = EntryId::parse(vault_entry)?;
        session.verify_password(password).await?;
        // Rows go first, so a failed vault write leaves an orphan entry, not a row without
        // its key.
        while let Some(holder) = self.key_holders(session.wallet_id(), &row).await?.pop() {
            self.inner.store.delete_address(holder.id).await?;
        }
        session.vault_write(move |vault| vault.remove(entry)).await?;
        tracing::warn!(target: TARGET, address_id, "standalone key deleted");
        Ok(())
    }

    pub async fn get_xpub(&self, path: &DerivationPath) -> Result<String, CoreError> {
        let session = self.require_session().await?;
        let bip32_path = parse_path(path.as_str())?;
        session.derive(move |session| session.seed().xpub_at(&bip32_path)).await
    }

    pub async fn get_xpub_for_address(&self, address_id: i64) -> Result<Option<String>, CoreError> {
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        if self.inner.table.spec(row.chain).key_kind != KeyKind::Secp256k1 {
            return Ok(None);
        }
        let KeySource::Derived { ref path } = row.source else {
            return Ok(None);
        };
        let bip32_path = parse_path(path.as_str())?;
        let Some(account) = account_prefix(&bip32_path) else {
            return Ok(None);
        };
        let format = session.entry(row.chain).account_key_format(row.script_kind);
        let account_key =
            session.derive(move |session| session.seed().account_key_at(&account, format)).await?;
        Ok(Some(account_key))
    }

    async fn key_holders(
        &self,
        wallet_id: i64,
        row: &AddressRow,
    ) -> Result<Vec<AddressRow>, CoreError> {
        let rows = self.inner.store.list_addresses(wallet_id, Some(row.chain)).await?;
        Ok(rows.into_iter().filter(|other| other.source == row.source).collect())
    }

    /// Adds the key's other script flavors that the chain shows in use, so funds another
    /// wallet put there show up. Asks until every one is answered or the wallet locks.
    fn adopt_used_scripts(&self, session: &Arc<Session>, added: &AddressRecord) {
        let (engine, opened, added) = (self.clone(), Arc::clone(session), added.clone());
        session.tasks.spawn(async move {
            let adopting = async {
                while let Err(error) = engine.try_adopt_used_scripts(&opened, &added).await {
                    tracing::warn!(
                        target: TARGET,
                        chain = added.chain.as_str(),
                        %error,
                        "could not check the other script flavors of a new key"
                    );
                    if !matches!(error, CoreError::Chain(_)) {
                        break;
                    }
                    sleep(SCRIPT_PROBE_RETRY).await;
                }
            };
            opened.cancel.run_until_cancelled(adopting).await
        });
    }

    async fn try_adopt_used_scripts(
        &self,
        session: &Arc<Session>,
        added: &AddressRecord,
    ) -> Result<(), CoreError> {
        let Ok(adapter) = self.adapter(added.chain) else {
            return Ok(());
        };
        let Some(probe) = adapter.script_probe() else {
            return Ok(());
        };
        let chain = added.chain;
        let row = self.require_row(session.wallet_id(), added.id).await?;
        if matches!(row.source, KeySource::Derived { .. }) && !probe.should_check_derived_keys() {
            return Ok(());
        }
        let rows = self.inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
        let (source, derivation_index) = (row.source.clone(), row.derivation_index);
        let unheld = session
            .derive(move |session| {
                let entry = session.entry(chain);
                let key = derive::resolve_key(session, &row)?;
                let mut unheld = Vec::new();
                for &script in entry.spec().script_kinds {
                    if row.script_kind == Some(script) {
                        continue;
                    }
                    let address = entry.address(&key, Some(script))?;
                    if rows.iter().all(|known| known.address != address) {
                        unheld.push((script, Address::assume_canonical(chain, address)));
                    }
                }
                Ok::<_, CoreError>(unheld)
            })
            .await?;
        // One at a time, so one that fails or hangs doesn't cost the others.
        let mut outcome = Ok(());
        for (script, address) in unheld {
            match probe.used(slice::from_ref(&address)).await {
                Ok(used) if used.is_empty() => continue,
                Ok(_) => {}
                Err(error) => {
                    outcome = Err(error.into());
                    continue;
                }
            }
            let new = NewAddress {
                wallet_id: session.wallet_id(),
                chain,
                address: address.into_value(),
                source: source.clone(),
                script_kind: Some(script),
                derivation_index,
                label: None,
            };
            let found = match self.insert_address(new).await {
                Ok(found) => found,
                Err(CoreError::AlreadyExists { .. }) => continue,
                Err(error) => return Err(error),
            };
            // The whole list fails on a row whose key was deleted meanwhile.
            if let Err(error) = self.require_row(session.wallet_id(), added.id).await {
                self.inner.store.delete_address(found.id).await?;
                return Err(error);
            }
        }
        outcome
    }

    pub(crate) async fn require_row(
        &self,
        wallet_id: i64,
        address_id: i64,
    ) -> Result<AddressRow, CoreError> {
        let row = self.inner.store.get_address(address_id).await?;
        if row.wallet_id == wallet_id {
            Ok(row)
        } else {
            Err(CoreError::not_found("address", address_id.to_string()))
        }
    }

    async fn insert_derived(
        &self,
        session: &Arc<Session>,
        chain: ChainId,
        path: Bip32Path,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let new = session
            .derive(move |session| {
                let entry = session.entry(chain);
                let spec = entry.spec();
                let script_kind = spec.resolve_script(purpose_of(&path), script)?;
                let key = session.seed().key_material_at(spec.key_kind, &path)?;
                let address = entry.address(&key, script_kind)?;
                // Solana's family varies a middle component. A path outside the family falls
                // back to its last component.
                let derivation_index = family_for(spec, script_kind)
                    .index_of(&path)
                    .or_else(|| path.as_ref().last().copied().map(child_index));
                Ok::<_, CoreError>(NewAddress {
                    wallet_id: session.wallet_id(),
                    chain,
                    address,
                    source: KeySource::Derived { path: stored_path(&path) },
                    script_kind,
                    derivation_index,
                    label,
                })
            })
            .await?;
        self.insert_address(new).await
    }

    async fn store_imported(
        &self,
        session: &Session,
        chain: ChainId,
        key: StandaloneKey,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let StandaloneKey { material, script_kind, address } = key;
        // Checked before the vault write, which rewrites the whole file.
        let rows = self.inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
        if rows.iter().any(|row| row.address == address) {
            return Err(CoreError::AlreadyExists { entity: "address" });
        }
        let blob = material.with_bytes(|bytes| {
            SecretBlob::new(
                BlobContent::PrivateKey(material.kind()),
                Zeroizing::new(bytes.to_vec()),
            )
        });
        let vault_entry = session.vault_write(move |vault| vault.insert(blob)).await?;
        let new = NewAddress {
            wallet_id: session.wallet_id(),
            chain,
            address,
            source: KeySource::Imported { vault_entry: vault_entry.to_string() },
            script_kind,
            derivation_index: None,
            label,
        };
        match self.insert_address(new).await {
            Ok(added) => Ok(added),
            Err(error) => {
                session.vault_write(move |vault| vault.remove(vault_entry)).await?;
                Err(error)
            }
        }
    }

    async fn insert_address(&self, new: NewAddress) -> Result<AddressRecord, CoreError> {
        let row = self.inner.store.insert_address(new).await?;
        self.inner.chains.slot(row.chain).kick();
        Ok(AddressRecord::from(row))
    }

    /// Lets the scanner recognize a new subaddress without a rescan.
    async fn register_subaddress(&self, chain: ChainId, major: u32, minor: u32) {
        let Ok(adapter) = self.adapter(chain) else {
            return;
        };
        let Some(subaddresses) = adapter.subaddresses() else {
            return;
        };
        if let Err(error) = subaddresses.register_window(major, minor).await {
            tracing::warn!(
                target: TARGET,
                %error,
                "could not widen the subaddress window"
            );
        }
    }
}

/// A TON seed uses BIP-39's words and passes as a BIP-39 phrase about once in 256 tries,
/// so the phrase check runs only after the entry refuses the input.
fn import_key(
    table: &ChainTable,
    chain: ChainId,
    input: &str,
    password: Option<&SecretText>,
) -> Result<ImportedKey, KeyError> {
    match table.import_key(chain, input, password) {
        Err(_) if Mnemonic::parse(input).is_ok() => Err(KeyError::SeedPhrase),
        outcome => outcome,
    }
}

/// Each flavor gets its purpose's family, because one path in another flavor makes
/// addresses other wallets never scan during recovery.
fn family_for(spec: &ChainSpec, script: Option<ScriptKind>) -> PathTemplate {
    match script.and_then(ScriptKind::purpose) {
        Some(purpose) => PathTemplate::bip44(purpose, spec.slip44),
        None => PathTemplate::parse(spec.default_path),
    }
}

const fn require_standalone_keys(spec: &ChainSpec) -> Result<(), CoreError> {
    if spec.can_hold_standalone_keys() {
        Ok(())
    } else {
        Err(CoreError::Unsupported("this chain holds no standalone keys"))
    }
}

fn next_minor(rows: &[AddressRow], major: u32) -> u32 {
    let taken: BTreeSet<u32> = rows
        .iter()
        .filter_map(|row| match row.source {
            KeySource::Subaddress { major: found, minor } if found == major => Some(minor),
            KeySource::Subaddress { .. }
            | KeySource::Derived { .. }
            | KeySource::Imported { .. } => None,
        })
        .collect();
    (0..=u32::MAX)
        .find(|minor| !taken.contains(minor))
        .expect("a wallet holds fewer than 2^32 subaddresses")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subaddress(minor: u32) -> AddressRow {
        AddressRow {
            id: i64::from(minor),
            wallet_id: 1,
            chain: ChainId::Monero,
            address: format!("addr{minor}"),
            source: KeySource::Subaddress { major: 0, minor },
            script_kind: None,
            derivation_index: Some(minor),
            label: None,
        }
    }

    #[test]
    fn the_first_subaddress_is_the_primary_one() {
        assert_eq!(next_minor(&[], 0), 0);
    }

    #[test]
    fn the_lowest_gap_is_filled_first() {
        let rows = [subaddress(0), subaddress(1), subaddress(3)];
        assert_eq!(next_minor(&rows, 0), 2);
    }

    #[test]
    fn a_subaddress_of_another_account_takes_no_index() {
        let mut row = subaddress(7);
        row.source = KeySource::Subaddress { major: 1, minor: 7 };
        assert_eq!(next_minor(&[row], 0), 0);
    }
}
