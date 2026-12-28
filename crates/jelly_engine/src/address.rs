use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Address, AddressControl, ChainAdapter, ChainEntry, ChainId, ChainSpec, ChainTable, CoreError,
    DerivationPath, ImportedKey, KeyError, KeyKind, KeyMaterial, KeySource, ScriptKind, SecretText,
    Subaddresses,
};
use jelly_keypair::{
    Bip32Path, PathTemplate, account_prefix, child_index, generate_key, parse_path, purpose_of,
    stored_path,
};
use jelly_mnemonic::Mnemonic;
use jelly_store::{AddressRow, NewAddress};
use jelly_vault::{BlobContent, BlobKind, EntryId, SecretBlob, VaultError};
use serde::Serialize;
use tokio::join;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;
use zeroize::Zeroizing;

use crate::engine::Inner;
use crate::error::derivation_slot;
use crate::session::Session;
use crate::wallet::ACCOUNT_INDEX;
use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::address";

const DELETE_KEY_CONFIRMATION: &str = "DELETE";

const ALLOCATION_ATTEMPTS: u32 = 8;

const SCRIPT_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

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
    pub control: AddressControl,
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
            control: AddressControl::Sole,
        }
    }
}

/// A standalone key in the vault that no address names, as after the database was lost or a crash
/// came between storing the key and its address.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnlistedKey {
    pub vault_entry: String,
    /// Those a key of its kind works on. The vault doesn't say which one it was for.
    pub chains: Vec<ChainId>,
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

/// `address` as the wallet lists it if it is one of its own, or unchanged.
///
/// Zcash can pay one account under a t1, a TEX, or a unified address, and history finds the wallet's
/// own payments by text.
pub(crate) async fn own_spelling(
    inner: &Inner,
    wallet_id: i64,
    chain: ChainId,
    address: String,
) -> String {
    let listed = inner.table.entry(chain).listed_spelling(&address);
    if listed == address {
        return address;
    }
    match inner.store.list_addresses(wallet_id, Some(chain)).await {
        Ok(rows) if rows.iter().any(|row| row.address == listed) => listed,
        Ok(_) => address,
        Err(error) => {
            tracing::warn!(target: TARGET, %error, "could not tell whether a payment stays here");
            address
        }
    }
}

impl WalletEngine {
    /// Leaves out what [`WalletEngine::list_mismatched_addresses`] lists.
    pub async fn list_addresses(
        &self,
        chain: Option<ChainId>,
    ) -> Result<Vec<AddressRecord>, CoreError> {
        let (matching, _) = self.split_addresses(chain).await?;
        Ok(matching)
    }

    /// The addresses that no key of the open wallet belongs to, because their row is damaged,
    /// their key is lost, or the database is another wallet's. Paying one could lose the money.
    pub async fn list_mismatched_addresses(&self) -> Result<Vec<AddressRecord>, CoreError> {
        let (_, mismatched) = self.split_addresses(None).await?;
        Ok(mismatched)
    }

    async fn split_addresses(
        &self,
        chain: Option<ChainId>,
    ) -> Result<(Vec<AddressRecord>, Vec<AddressRecord>), CoreError> {
        let session = self.require_session().await?;
        let rows = self.inner.store.list_addresses(session.wallet_id(), chain).await?;
        let (matching, mismatched) = derive::split_rows(&session, rows).await?;
        let controls = self.inner.chains.status.controls().borrow().clone();
        let record = |row: AddressRow| {
            let control = controls.get(&row.id).copied().unwrap_or(AddressControl::Sole);
            AddressRecord { control, ..AddressRecord::from(row) }
        };
        let records = |rows: Vec<AddressRow>| rows.into_iter().map(record).collect::<Vec<_>>();
        Ok((records(matching), records(mismatched)))
    }

    pub async fn list_unlisted_keys(&self) -> Result<Vec<UnlistedKey>, CoreError> {
        let session = self.require_session().await?;
        let named = self.named_entries(&session).await?;
        let keys = session.vault_read(|vault| {
            vault
                .entries_of_kind(BlobKind::PrivateKey)
                .filter(|(id, _)| !named.contains(&id.to_string()))
                .map(|(id, _)| Ok((id, vault.key_material(id)?.kind())))
                .collect::<Result<Vec<_>, VaultError>>()
        })?;
        let chains = |kind: KeyKind| {
            let specs = self.inner.table.entries().iter().map(|entry| entry.spec());
            specs
                .filter(|spec| spec.key_kind == kind && spec.can_hold_standalone_keys())
                .map(|spec| spec.chain)
                .collect()
        };
        Ok(keys
            .into_iter()
            .map(|(id, kind)| UnlistedKey { vault_entry: id.to_string(), chains: chains(kind) })
            .collect())
    }

    /// Gives an unlisted key an address again.
    pub async fn adopt_key(
        &self,
        vault_entry: &str,
        chain: ChainId,
        script: Option<ScriptKind>,
        label: Option<String>,
    ) -> Result<AddressRecord, CoreError> {
        let session = self.require_session().await?;
        let id = self.require_unlisted(&session, vault_entry).await?;
        let spec = self.inner.table.spec(chain);
        require_standalone_keys(spec)?;
        let material = session.vault_read(|vault| vault.key_material(id))?;
        if material.kind() != spec.key_kind {
            return Err(KeyError::WrongKeyKind { chain }.into());
        }
        let StandaloneKey { script_kind, address, .. } = session
            .derive(move |session| StandaloneKey::new(session.entry(chain), material, script))
            .await?;
        let new = NewAddress {
            wallet_id: session.wallet_id(),
            chain,
            address,
            source: KeySource::Imported { vault_entry: id.to_string() },
            script_kind,
            derivation_index: None,
            label,
        };
        let added = self.insert_address(new).await?;
        self.adopt_used_scripts(&session, chain, added.id).await;
        Ok(added)
    }

    pub async fn delete_unlisted_key(
        &self,
        vault_entry: &str,
        password: SecretText,
        confirmation: &str,
    ) -> Result<(), CoreError> {
        require_delete_confirmation(confirmation)?;
        let session = self.require_session().await?;
        let id = self.require_unlisted(&session, vault_entry).await?;
        session.verify_password(password).await?;
        session.vault_write(move |vault| vault.remove(id)).await?;
        tracing::warn!(target: TARGET, "unlisted standalone key deleted");
        Ok(())
    }

    async fn named_entries(&self, session: &Session) -> Result<BTreeSet<String>, CoreError> {
        let rows = self.inner.store.list_addresses(session.wallet_id(), None).await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| match row.source {
                KeySource::Imported { vault_entry } => Some(vault_entry),
                KeySource::Derived { .. } | KeySource::Subaddress { .. } => None,
            })
            .collect())
    }

    /// Refuses a key that an address names, since the two are deleted together.
    async fn require_unlisted(
        &self,
        session: &Session,
        vault_entry: &str,
    ) -> Result<EntryId, CoreError> {
        let id = EntryId::parse(vault_entry)?;
        if self.named_entries(session).await?.contains(&id.to_string()) {
            return Err(CoreError::AlreadyExists { entity: "address" });
        }
        Ok(id)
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
                    self.adopt_used_scripts(&session, chain, added.id).await;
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
        self.adopt_used_scripts(&session, chain, added.id).await;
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
            let index = (major, minor);
            match insert_subaddress(&self.inner, session, chain, index, label.clone()).await {
                Err(CoreError::AlreadyExists { .. }) if attempt < ALLOCATION_ATTEMPTS => {}
                Ok(added) => {
                    self.register_subaddress(chain, major, minor).await;
                    return Ok(added);
                }
                other => return other,
            }
        }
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
        self.adopt_used_scripts(&session, chain, added.id).await;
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

    /// Whether a payment from any of these addresses can still fail and return its funds there, or
    /// needs Jelly to follow it.
    pub async fn has_pending_sends(&self, address_ids: &[i64]) -> Result<bool, CoreError> {
        let session = self.require_session().await?;
        for &address_id in address_ids {
            let row = self.require_row(session.wallet_id(), address_id).await?;
            if self.inner.store.has_pending_send_from(row.id).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Refuses the last address of a standalone key, so deleting an address never loses a
    /// key, and the primary address of an account in use, which gets the change of every payment.
    /// A row whose key isn't its own can go, and whatever key it names stays.
    pub async fn delete_address(&self, address_id: i64) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        if matches!(row.source, KeySource::Subaddress { major: 0, minor: 0 })
            && self.is_account_in_use(&row).await?
            && derive::verify_rows(&session, vec![row.clone()]).await.is_ok()
        {
            return Err(CoreError::invalid_input(
                "The change of every payment goes to this address. It has to stay while the account \
                 has other addresses or a balance.",
            ));
        }
        if matches!(row.source, KeySource::Imported { .. })
            && self.key_holders(session.wallet_id(), &row).await?.len() < 2
            && derive::verify_rows(&session, vec![row]).await.is_ok()
        {
            return Err(CoreError::Unsupported("a standalone key is deleted along with its key"));
        }
        Ok(self.inner.store.delete_address(address_id).await?)
    }

    pub async fn delete_key(
        &self,
        address_id: i64,
        password: SecretText,
        confirmation: &str,
    ) -> Result<(), CoreError> {
        require_delete_confirmation(confirmation)?;
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        let KeySource::Imported { ref vault_entry } = row.source else {
            return Err(CoreError::Unsupported("only a standalone key can be deleted"));
        };
        let entry = EntryId::parse(vault_entry)?;
        // A damaged row can name the key of another address.
        derive::verify_rows(&session, vec![row.clone()]).await?;
        session.verify_password(password).await?;
        // Rows go first, so a failed vault write leaves an orphan entry, not a row without
        // its key.
        for holder in self.key_holders(session.wallet_id(), &row).await? {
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

    async fn is_account_in_use(&self, primary: &AddressRow) -> Result<bool, CoreError> {
        let AddressRow { id, wallet_id, chain, .. } = *primary;
        let store = &self.inner.store;
        if store.list_addresses(wallet_id, Some(chain)).await?.len() > 1 {
            return Ok(true);
        }
        let balances = store.list_balances(wallet_id).await?;
        Ok(balances.iter().any(|row| row.address_id == id && !row.balance.is_zero()))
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
    /// wallet put there show up.
    async fn adopt_used_scripts(&self, session: &Arc<Session>, chain: ChainId, address_id: i64) {
        match session.until_locked(self.try_adopt_used_scripts(session, chain, address_id)).await {
            Ok(()) | Err(CoreError::Locked) => {}
            Err(error) => tracing::warn!(
                target: TARGET,
                chain = chain.as_str(),
                %error,
                "could not check a key's other script flavors; the next unlock tries again"
            ),
        }
    }

    /// Goes on with the checks that a failure, a slow server, or a lock cut short.
    pub(crate) fn resume_script_checks(&self, session: &Arc<Session>) {
        let engine = self.clone();
        let opened = Arc::clone(session);
        session.tasks.spawn(async move {
            let rows = match engine.inner.store.list_addresses(opened.wallet_id(), None).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        %error,
                        "the addresses with an unfinished check could not be listed"
                    );
                    return;
                }
            };
            for row in rows.into_iter().filter(|row| row.has_unchecked_scripts) {
                engine.adopt_used_scripts(&opened, row.chain, row.id).await;
            }
        });
    }

    async fn try_adopt_used_scripts(
        &self,
        session: &Arc<Session>,
        chain: ChainId,
        address_id: i64,
    ) -> Result<(), CoreError> {
        let Ok(adapter) = self.adapter(chain) else {
            return Ok(());
        };
        let row = self.require_row(session.wallet_id(), address_id).await?;
        let is_derived = matches!(row.source, KeySource::Derived { .. });
        let Some(probe) =
            adapter.script_probe().filter(|probe| !is_derived || probe.should_check_derived_keys())
        else {
            return Ok(());
        };
        // Before anything can cut the check short.
        self.inner.store.set_unchecked_scripts(address_id, true).await?;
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
        if unheld.is_empty() {
            return Ok(self.inner.store.set_unchecked_scripts(address_id, false).await?);
        }
        let addresses: Vec<Address> = unheld.iter().map(|(_, address)| address.clone()).collect();
        let (sender, mut receiver) = unbounded_channel();
        let looking = async move {
            let hand_over = |address: Address| {
                let _ = sender.send(address);
            };
            timeout(SCRIPT_PROBE_TIMEOUT, probe.find_used(&addresses, &hand_over)).await
        };
        // One at a time as they are found, since the wallet can lock while the rest are looked up.
        let adopting = async {
            while let Some(found) = receiver.recv().await {
                let asked = unheld.iter().find(|(_, address)| *address == found);
                let Some(&(script, _)) = asked else { continue };
                let new = NewAddress {
                    wallet_id: session.wallet_id(),
                    chain,
                    address: found.into_value(),
                    source: source.clone(),
                    script_kind: Some(script),
                    derivation_index,
                    label: None,
                };
                match self.insert_address(new).await {
                    Ok(_) | Err(CoreError::AlreadyExists { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        };
        let (looked, adopted) = join!(looking, adopting);
        adopted?;
        let Ok(outcome) = looked else {
            tracing::warn!(
                target: TARGET,
                chain = chain.as_str(),
                "the check of a key's other script flavors ran out of time; the next unlock tries \
                 again"
            );
            return Ok(());
        };
        outcome?;
        Ok(self.inner.store.set_unchecked_scripts(address_id, false).await?)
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
            .derive(move |session| derived_address(session, chain, &path, script, label))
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

    pub(crate) async fn insert_address(&self, new: NewAddress) -> Result<AddressRecord, CoreError> {
        let row = self.inner.store.insert_address(new).await?;
        self.wake_chain(row.chain);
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

/// Works out a key, so call it where [`Session::derive`] runs it.
pub(crate) fn derived_address(
    session: &Session,
    chain: ChainId,
    path: &Bip32Path,
    script: Option<ScriptKind>,
    label: Option<String>,
) -> Result<NewAddress, CoreError> {
    let entry = session.entry(chain);
    let spec = entry.spec();
    let script_kind = spec.resolve_script(purpose_of(path), script)?;
    let key = session.seed().key_material_at(spec.key_kind, path)?;
    let address = entry.address(&key, script_kind)?;
    // Solana's family varies a middle component. A path outside the family falls back to its last
    // component.
    let derivation_index = family_for(spec, script_kind)
        .index_of(path)
        .or_else(|| path.as_ref().last().copied().map(child_index));
    Ok(NewAddress {
        wallet_id: session.wallet_id(),
        chain,
        address,
        source: KeySource::Derived { path: stored_path(path) },
        script_kind,
        derivation_index,
        label,
    })
}

/// Adds a row for each subaddress another copy of the wallet was paid on, and for those below it.
/// Returns whether it added any.
pub(crate) async fn list_paid_subaddresses(
    inner: &Inner,
    session: &Arc<Session>,
    chain: ChainId,
    adapter: &dyn ChainAdapter,
) -> bool {
    let unlisted = adapter.subaddresses().map_or_default(Subaddresses::unlisted);
    let mut has_added = false;
    for (major, minors) in unlisted {
        for minor in minors {
            match insert_subaddress(inner, session, chain, (major, minor), None).await {
                Ok(_) => has_added = true,
                Err(CoreError::AlreadyExists { .. }) => {}
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        %error,
                        "could not list a subaddress that was paid"
                    );
                    return has_added;
                }
            }
        }
    }
    has_added
}

async fn insert_subaddress(
    inner: &Inner,
    session: &Arc<Session>,
    chain: ChainId,
    (major, minor): (u32, u32),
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
    Ok(AddressRecord::from(inner.store.insert_address(new).await?))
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

fn require_delete_confirmation(confirmation: &str) -> Result<(), CoreError> {
    if confirmation == DELETE_KEY_CONFIRMATION {
        return Ok(());
    }
    Err(CoreError::ConfirmationRequired { expected: String::from(DELETE_KEY_CONFIRMATION) })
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
            has_unchecked_scripts: false,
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
