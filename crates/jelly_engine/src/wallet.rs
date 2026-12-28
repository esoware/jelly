use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;

use jelly_core::{
    ChainId, CoreError, KeySource, PassphrasePolicy, PhraseLength, SecretText, WalletColor,
};
use jelly_store::{AddressRow, ChainStateRow, NewWallet, WalletRow};
use jelly_vault::{BlobKind, Vault, VaultPassword, remove_leftovers};
use serde::{Deserialize, Serialize};
use tokio::sync::MutexGuard;
use zeroize::Zeroizing;

use crate::account::AccountInput;
use crate::chains::{enabled_chains, poll_overrides, restore_heights};
use crate::error::{blocking, derivation_slot};
use crate::seed::{self, NewSeed, OpenedSeed, SeedSource};
use crate::session::{LockReason, LockState, Session};
use crate::{WalletEngine, derive, secret_cursor};

const TARGET: &str = "jelly::engine::wallet";

const VAULT_DIR: &str = "vaults";

/// Each skip is a vault file or keychain master key a forgotten wallet left behind, so
/// only a machine with hundreds of orphans reaches this.
const MAX_SKIPPED_IDS: usize = 256;

pub(crate) const ACCOUNT_INDEX: u32 = 0;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletRecord {
    pub id: i64,
    pub name: String,
    pub color: WalletColor,
    pub created_at_unix_secs: i64,
    pub passphrase_policy: PassphrasePolicy,
    pub restore_heights: BTreeMap<ChainId, u64>,
    pub poll_secs: BTreeMap<ChainId, u32>,
    pub enabled_chains: Vec<ChainId>,
    /// False only for a wallet that Jelly made, or found without its entry, and whose phrase nobody
    /// has confirmed or exported since.
    pub is_backed_up: bool,
    /// Keys that the seed phrase does not restore. Those without an address count only while the
    /// wallet is open.
    pub standalone_key_count: u32,
}

pub struct CreatedWallet {
    pub wallet: WalletRecord,
    pub phrase: Zeroizing<String>,
}

impl fmt::Debug for CreatedWallet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedWallet").field("wallet", &self.wallet).finish_non_exhaustive()
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PassphraseInput {
    None,
    Stored { value: SecretText },
    Prompt { value: SecretText },
}

impl PassphraseInput {
    pub(crate) const fn policy(&self) -> PassphrasePolicy {
        match self {
            Self::None => PassphrasePolicy::None,
            Self::Stored { .. } => PassphrasePolicy::Stored,
            Self::Prompt { .. } => PassphrasePolicy::Prompt,
        }
    }

    pub(crate) const fn value(&self) -> Option<&SecretText> {
        match self {
            Self::None => None,
            Self::Stored { value } | Self::Prompt { value } => Some(value),
        }
    }
}

pub(crate) fn vault_path(data_dir: &Path, wallet_id: i64) -> PathBuf {
    data_dir.join(VAULT_DIR).join(format!("wallet-{wallet_id}.vault"))
}

fn vault_ids(data_dir: &Path) -> io::Result<BTreeSet<i64>> {
    let entries = match fs::read_dir(data_dir.join(VAULT_DIR)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    let mut ids = BTreeSet::new();
    for entry in entries {
        let name = entry?.file_name();
        let id = name
            .to_str()
            .and_then(|name| name.strip_prefix("wallet-")?.strip_suffix(".vault"))
            .and_then(|id| id.parse::<i64>().ok());
        ids.extend(id.filter(|&id| id > 0));
    }
    Ok(ids)
}

impl WalletEngine {
    pub async fn list_wallets(&self) -> Result<Vec<WalletRecord>, CoreError> {
        let rows = self.inner.store.list_wallets().await?;
        let mut wallets = Vec::with_capacity(rows.len());
        for row in rows {
            wallets.push(self.wallet_record(row).await?);
        }
        Ok(wallets)
    }

    pub(crate) async fn sweep_leftovers(&self) {
        let data_dir = self.inner.data_dir.clone();
        let swept = blocking(move || {
            // The settings hold API keys, and their leftovers are in the directory itself.
            for directory in [data_dir.join(VAULT_DIR), data_dir.clone()] {
                remove_leftovers(&directory)
                    .map_err(|error| CoreError::storage("the data directory", error))?;
            }
            Ok::<_, CoreError>(())
        });
        if let Err(error) = swept.await {
            tracing::warn!(target: TARGET, %error, "could not remove what a crash left behind");
        }
    }

    /// A vault can outlive its row, as when the database is lost, and it holds the only copy of
    /// its standalone keys. A row under the same id makes it open, rename, and delete like any
    /// other wallet.
    ///
    /// A file that isn't a whole vault stays where it is, unlisted, since only its row could be
    /// deleted again.
    pub(crate) async fn adopt_stray_vaults(&self) {
        if let Err(error) = self.try_adopt_stray_vaults().await {
            tracing::warn!(
                target: TARGET,
                %error,
                "could not look for vaults that the database doesn't name"
            );
        }
    }

    async fn try_adopt_stray_vaults(&self) -> Result<(), CoreError> {
        let data_dir = self.inner.data_dir.clone();
        let mut strays = blocking(move || {
            vault_ids(&data_dir).map_err(|error| CoreError::storage("the vault directory", error))
        })
        .await?;
        for wallet in self.inner.store.list_wallets().await? {
            strays.remove(&wallet.id);
        }
        for wallet_id in strays {
            let handle = self.vault_handle(wallet_id);
            match blocking(move || handle.check()).await {
                // Without its master key a vault only opens on the computer it came from, and
                // unlocking it says so.
                Ok(()) | Err(CoreError::MasterKeyMissing(_) | CoreError::VaultTooNew(_)) => {}
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        wallet_id,
                        %error,
                        "a vault that the database doesn't name was left alone"
                    );
                    continue;
                }
            }
            // Which passphrase opens it is known once the password has.
            let name = format!("Recovered wallet {wallet_id}");
            let policy = PassphrasePolicy::Prompt;
            self.inner.store.adopt_wallet(wallet_id, name, policy).await?;
            tracing::warn!(target: TARGET, wallet_id, "a vault without a database row was listed");
        }
        Ok(())
    }

    pub async fn create_seed_wallet(
        &self,
        name: &str,
        color: WalletColor,
        password: SecretText,
        words: PhraseLength,
        passphrase: PassphraseInput,
        account: Option<AccountInput>,
    ) -> Result<CreatedWallet, CoreError> {
        let source = SeedSource::Generate(words);
        self.create_seed(name, color, password, source, passphrase, account).await
    }

    pub async fn import_seed_wallet(
        &self,
        name: &str,
        color: WalletColor,
        password: SecretText,
        phrase: SecretText,
        passphrase: PassphraseInput,
        account: Option<AccountInput>,
    ) -> Result<WalletRecord, CoreError> {
        let source = SeedSource::Phrase(phrase);
        Ok(self.create_seed(name, color, password, source, passphrase, account).await?.wallet)
    }

    /// The user has written down the phrase that [`WalletEngine::create_seed_wallet`] returned.
    pub async fn finish_backup(&self) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        Ok(self.inner.store.set_wallet_backed_up(session.wallet_id()).await?)
    }

    /// The chain whose own wallets could have made `phrase` too. One BIP-39 phrase of 24 words in
    /// 128 has such a second reading, and restoring it as a wallet opens other addresses.
    pub async fn second_reading(&self, phrase: SecretText) -> Result<Option<ChainId>, CoreError> {
        let table = self.inner.table;
        blocking(move || Ok::<_, CoreError>(seed::chain_of_phrase(&phrase, table))).await
    }

    pub async fn unlock_wallet(
        &self,
        wallet_id: i64,
        password: SecretText,
        passphrase: Option<SecretText>,
    ) -> Result<(), CoreError> {
        let _transition = self.begin_opening().await?;
        let row = self.inner.store.get_wallet(wallet_id).await?;
        let settings = self.inner.store.get_wallet_settings(wallet_id).await?;
        self.lock_inner(LockReason::Requested).await;

        let listed_policy = settings.passphrase_policy;
        let opened = seed::unlock_vault_and_keys(
            self.vault_handle(wallet_id),
            VaultPassword::new(password),
            settings,
            passphrase,
            self.inner.table,
        )
        .await;
        if matches!(opened, Err(CoreError::PassphraseRequired)) {
            // The interface asks for a passphrase only where the listed policy says so.
            self.heal_policy(wallet_id, listed_policy, PassphrasePolicy::Prompt).await;
        }
        let OpenedSeed { vault, keys, policy } = opened?;

        let session = Arc::new(Session::new(
            row.id,
            vault,
            keys,
            self.inner.clock.as_ref(),
            self.inner.table,
        ));
        // Checked before the session is installed, so a wrong passphrase never opens
        // anything.
        self.verify_passphrase(&session, policy).await?;
        self.heal_policy(wallet_id, listed_policy, policy).await;
        if let Err(error) = self.forget_scans_without_history(&session).await {
            tracing::warn!(
                target: TARGET,
                %error,
                "could not reset a scan whose history is gone; older payments may stay unlisted"
            );
        }

        self.install_session(Arc::clone(&session), row.name);
        self.remember_opened(wallet_id).await;
        self.publish_adapters().await;
        self.resume_script_checks(&session);
        Ok(())
    }

    pub async fn change_password(
        &self,
        current: SecretText,
        new: SecretText,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        require_new_password(&new)?;
        let current = VaultPassword::new(current);
        let new = VaultPassword::new(new);
        let slot = derivation_slot().await;
        session
            .vault_write(move |vault| {
                let _slot = slot;
                vault.change_password(&current, &new)
            })
            .await
    }

    pub async fn update_wallet(
        &self,
        wallet_id: i64,
        name: &str,
        color: WalletColor,
    ) -> Result<(), CoreError> {
        let name = wallet_name(name)?;
        let _transition = self.begin_transition().await?;
        let row = self.inner.store.update_wallet(wallet_id, name, color).await?;
        if let LockState::Unlocked { wallet_id: open_id, .. } = self.inner.session.state()
            && open_id == wallet_id
        {
            self.inner.session.publish(LockState::Unlocked { wallet_id, wallet_name: row.name });
        }
        Ok(())
    }

    /// No password is asked, so a forgotten one doesn't strand the wallet. The wallet's own
    /// name is the confirmation.
    pub async fn delete_wallet(&self, wallet_id: i64, confirmation: &str) -> Result<(), CoreError> {
        let _transition = self.begin_transition().await?;
        let row = self.inner.store.get_wallet(wallet_id).await?;
        if confirmation != row.name {
            return Err(CoreError::ConfirmationRequired { expected: row.name });
        }
        let handle = self.vault_handle(wallet_id);
        blocking(move || handle.authorize_destruction()).await?;
        if self.inner.session.current().is_some_and(|session| session.wallet_id() == wallet_id) {
            self.lock_inner(LockReason::Requested).await;
        }
        let handle = self.vault_handle(wallet_id);
        blocking(move || handle.destroy()).await?;
        self.inner.store.delete_copies().await?;
        self.inner.store.delete_wallet(wallet_id).await?;
        tracing::warn!(target: TARGET, wallet_id, "wallet deleted");
        Ok(())
    }

    /// Drops a wallet whose vault file is gone or damaged from the list. No key could be deleted
    /// with it, and whatever is left on disk and in the keychain stays, so a file that comes back
    /// is found again at the next start.
    pub async fn forget_wallet(&self, wallet_id: i64, confirmation: &str) -> Result<(), CoreError> {
        let _transition = self.begin_transition().await?;
        let row = self.inner.store.get_wallet(wallet_id).await?;
        if confirmation != row.name {
            return Err(CoreError::ConfirmationRequired { expected: row.name });
        }
        if self.inner.session.current().is_some_and(|session| session.wallet_id() == wallet_id) {
            return Err(CoreError::Unsupported("an open wallet can still write its vault again"));
        }
        let handle = self.vault_handle(wallet_id);
        match blocking(move || handle.check()).await {
            Err(CoreError::VaultMissing(_) | CoreError::VaultUnreadable(_)) => {}
            Err(error) => return Err(error),
            Ok(()) => {
                return Err(CoreError::Unsupported("this wallet is deleted along with its vault"));
            }
        }
        self.inner.store.delete_wallet(wallet_id).await?;
        tracing::warn!(target: TARGET, wallet_id, "wallet forgotten; what is left of its vault stays");
        Ok(())
    }

    async fn begin_transition(&self) -> Result<MutexGuard<'_, ()>, CoreError> {
        let transition = self.inner.session.transition.lock().await;
        if self.inner.cancel.is_cancelled() {
            return Err(CoreError::Locked);
        }
        Ok(transition)
    }

    async fn begin_opening(&self) -> Result<MutexGuard<'_, ()>, CoreError> {
        let transition = self.begin_transition().await?;
        if self.inner.events.is_stopped() {
            return Err(CoreError::internal_without_source(
                "sync results can't be stored until a restart",
            ));
        }
        Ok(transition)
    }

    fn vault_handle(&self, wallet_id: i64) -> Vault {
        Vault::new(
            vault_path(&self.inner.data_dir, wallet_id),
            wallet_id.to_string(),
            Arc::clone(&self.inner.keystore),
            self.inner.config.vault_kdf,
        )
    }

    /// A rebuilt database restarts ids while old vault files and keychain keys may remain,
    /// and the vault won't create over either. Placeholder rows hold the taken ids until a
    /// free one turns up.
    async fn allocate_wallet(&self, new: &NewWallet) -> Result<WalletRow, CoreError> {
        let mut skipped: Vec<i64> = Vec::new();
        let outcome = loop {
            let row = match self.inner.store.insert_wallet(new.clone()).await {
                Ok(row) => row,
                Err(error) => break Err(CoreError::from(error)),
            };
            let handle = self.vault_handle(row.id);
            match blocking(move || handle.is_claimed()).await {
                Ok(false) => break Ok(row),
                Ok(true) => {}
                Err(error) => {
                    skipped.push(row.id);
                    break Err(error);
                }
            }
            tracing::warn!(
                target: TARGET,
                wallet_id = row.id,
                "a vault or keychain key already holds this wallet id; taking the next one"
            );
            skipped.push(row.id);
            if skipped.len() >= MAX_SKIPPED_IDS {
                break Err(CoreError::AlreadyExists { entity: "vault" });
            }
        };
        for id in skipped {
            if let Err(error) = self.inner.store.delete_wallet(id).await {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    "could not release a skipped wallet id"
                );
            }
        }
        outcome
    }

    async fn create_seed(
        &self,
        name: &str,
        color: WalletColor,
        password: SecretText,
        source: SeedSource,
        passphrase: PassphraseInput,
        account: Option<AccountInput>,
    ) -> Result<CreatedWallet, CoreError> {
        require_new_password(&password)?;
        let new = NewWallet {
            name: wallet_name(name)?,
            color,
            passphrase_policy: passphrase.policy(),
            is_backed_up: matches!(source, SeedSource::Phrase(_)),
        };
        let mut birthdays = match source {
            SeedSource::Generate(_) => self.birthdays(),
            SeedSource::Phrase(_) => BTreeMap::new(),
        };
        let account = match account {
            Some(input) => Some(self.open_account(input).await?),
            None => None,
        };
        if let Some(account) = &account {
            self.note_birthday(&mut birthdays, account);
        }
        let (phrase, seed) =
            seed::derive_seed(source, passphrase, account, self.inner.table).await?;
        let password = VaultPassword::new(password);
        let wallet = self.create_wallet(&new, password, seed, &birthdays).await?;
        Ok(CreatedWallet { wallet, phrase })
    }

    /// Where each chain that scans can start for a seed no one was paid on before now.
    fn birthdays(&self) -> BTreeMap<ChainId, u64> {
        let Ok(now_secs) = self.inner.clock.now_secs() else { return BTreeMap::new() };
        let entries = self.inner.table.entries().iter();
        entries
            .filter_map(|entry| {
                Some((entry.spec().chain, *entry.height_range_at(now_secs)?.start()))
            })
            .collect()
    }

    async fn create_wallet(
        &self,
        new: &NewWallet,
        password: VaultPassword,
        seed: NewSeed,
        birthdays: &BTreeMap<ChainId, u64>,
    ) -> Result<WalletRecord, CoreError> {
        let _transition = self.begin_opening().await?;
        self.lock_inner(LockReason::Requested).await;
        let row = self.allocate_wallet(new).await?;
        let wallet_id = row.id;
        let handle = self.vault_handle(wallet_id);
        let NewSeed { secrets, keys } = seed;
        let vault = match seed::provision(handle.clone(), password, secrets).await {
            Ok(vault) => vault,
            Err(error) => {
                self.roll_back(handle, wallet_id, &error).await;
                return Err(error);
            }
        };

        let recorded = match self.store_birthdays(wallet_id, birthdays).await {
            Ok(()) => self.wallet_record(row).await,
            Err(error) => Err(error),
        };
        let record = match recorded {
            Ok(record) => record,
            Err(error) => {
                drop(vault);
                self.roll_back(handle, wallet_id, &error).await;
                return Err(error);
            }
        };
        let session =
            Session::new(wallet_id, vault, keys, self.inner.clock.as_ref(), self.inner.table);
        self.install_session(Arc::new(session), record.name.clone());
        self.remember_opened(wallet_id).await;
        self.publish_adapters().await;
        Ok(record)
    }

    /// Logged and not reported, since the wallet is open either way.
    async fn remember_opened(&self, wallet_id: i64) {
        let written =
            self.inner.settings.update(|settings| settings.last_wallet_id = Some(wallet_id));
        if let Err(error) = written.await {
            tracing::warn!(target: TARGET, %error, "could not remember the opened wallet");
        }
    }

    async fn store_birthdays(
        &self,
        wallet_id: i64,
        birthdays: &BTreeMap<ChainId, u64>,
    ) -> Result<(), CoreError> {
        for (&chain, &height) in birthdays {
            self.inner.store.set_restore_height(wallet_id, chain, Some(height)).await?;
        }
        Ok(())
    }

    /// A failure leaves the wallet usable, so it's logged instead of reported as an unlock
    /// failure.
    async fn publish_adapters(&self) {
        if let Err(error) = self.rebuild_adapters().await {
            tracing::warn!(
                target: TARGET,
                %error,
                "could not build the adapter set"
            );
        }
    }

    /// A wrong passphrase opens a different wallet, so the seed is checked against the verifier
    /// that the vault got with it. The database can be damaged or another wallet's, so no address
    /// in it speaks against the vault.
    async fn verify_passphrase(
        &self,
        session: &Arc<Session>,
        policy: PassphrasePolicy,
    ) -> Result<(), CoreError> {
        let verifier =
            session.vault_read(|vault| Ok(vault.read_first(BlobKind::PassphraseVerifier)))?;
        if let Some(verifier) = verifier {
            let is_match = verifier.with_bytes(|tag| seed::is_verifier_match(session.seed(), tag));
            return if is_match { Ok(()) } else { Err(CoreError::WrongPassphrase) };
        }
        // Releases through 0.4.0 could die between saving the seed and its verifier, then
        // opened that wallet with any passphrase. Its subaddresses can come from several,
        // and a refusal could lock away the standalone keys it holds.
        let rows = self.inner.store.list_addresses(session.wallet_id(), None).await?;
        let mismatched_id = session
            .derive(move |session| {
                let is_derived =
                    |row: &&AddressRow| matches!(row.source, KeySource::Derived { .. });
                let checked = match rows.iter().find(is_derived) {
                    Some(derived) => slice::from_ref(derived),
                    None => rows.as_slice(),
                };
                let is_match = checked.is_empty()
                    || checked.iter().any(|row| {
                        matches!(row.source, KeySource::Imported { .. })
                            || derive::verify_row(session, row).is_ok()
                    });
                Ok::<_, CoreError>(checked.first().filter(|_| !is_match).map(|row| row.id))
            })
            .await?;
        match (mismatched_id, policy) {
            (None, _) => Ok(()),
            (Some(_), PassphrasePolicy::Prompt) => Err(CoreError::WrongPassphrase),
            // Nobody typed a passphrase that could be wrong.
            (Some(address_id), PassphrasePolicy::None | PassphrasePolicy::Stored) => {
                Err(CoreError::AddressMismatch { address_id })
            }
        }
    }

    /// A failure costs one more question at the next unlock.
    async fn heal_policy(
        &self,
        wallet_id: i64,
        listed: PassphrasePolicy,
        actual: PassphrasePolicy,
    ) {
        if listed != actual
            && let Err(error) = self.inner.store.set_passphrase_policy(wallet_id, actual).await
        {
            tracing::warn!(target: TARGET, %error, "could not correct a passphrase policy");
        }
    }

    /// A scan that lives in the vault would go on from where it was, past the history that the
    /// database lost.
    async fn forget_scans_without_history(&self, session: &Session) -> Result<(), CoreError> {
        let states = self.inner.store.list_chain_states(session.wallet_id()).await?;
        let table = self.inner.table;
        let is_scanned_from_the_vault =
            |state: &ChainStateRow| table.spec(state.chain).needs_account_key;
        if states
            .iter()
            .filter(|state| is_scanned_from_the_vault(state))
            .any(ChainStateRow::has_lost_history)
        {
            secret_cursor::forget_scans(session).await?;
        }
        Ok(())
    }

    /// Best effort, because the caller is already returning a failure and mustn't mask it.
    ///
    /// A create refused as already existing wrote nothing, and the file or keychain key
    /// that refused it belongs to another vault, so only the row is removed.
    async fn roll_back(&self, handle: Vault, wallet_id: i64, error: &CoreError) {
        if !matches!(error, CoreError::AlreadyExists { .. })
            && let Err(error) = blocking(move || handle.destroy()).await
        {
            tracing::warn!(
                target: TARGET,
                %error,
                "could not remove the vault of a half-created wallet"
            );
        }
        if let Err(error) = self.inner.store.delete_wallet(wallet_id).await {
            tracing::warn!(
                target: TARGET,
                %error,
                "could not remove the row of a half-created wallet"
            );
        }
    }

    async fn wallet_record(&self, row: WalletRow) -> Result<WalletRecord, CoreError> {
        let settings = self.inner.store.get_wallet_settings(row.id).await?;
        let states = self.inner.store.list_chain_states(row.id).await?;
        let addresses = self.inner.store.list_addresses(row.id, None).await?;
        let mut standalone_keys: BTreeSet<String> = addresses
            .into_iter()
            .filter_map(|address| match address.source {
                KeySource::Imported { vault_entry } => Some(vault_entry),
                KeySource::Derived { .. } | KeySource::Subaddress { .. } => None,
            })
            .collect();
        if let Some(session) = self.inner.session.current()
            && session.wallet_id() == row.id
        {
            session.vault_read(|vault| {
                let keys = vault.entries_of_kind(BlobKind::PrivateKey);
                standalone_keys.extend(keys.map(|(id, _)| id.to_string()));
                Ok(())
            })?;
        }
        Ok(WalletRecord {
            id: row.id,
            name: row.name,
            color: row.color,
            created_at_unix_secs: row.created_at_unix_secs,
            passphrase_policy: settings.passphrase_policy,
            restore_heights: restore_heights(&states),
            poll_secs: poll_overrides(&states),
            enabled_chains: enabled_chains(&states),
            is_backed_up: row.is_backed_up,
            standalone_key_count: u32::try_from(standalone_keys.len()).unwrap_or(u32::MAX),
        })
    }
}

fn require_new_password(password: &SecretText) -> Result<(), CoreError> {
    if password.with_str(str::is_empty) {
        return Err(CoreError::invalid_input("Enter a password."));
    }
    Ok(())
}

fn wallet_name(name: &str) -> Result<String, CoreError> {
    // Deleting a wallet asks for its name, and a page shows a run of white space as one space.
    let collapsed = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Err(CoreError::invalid_input("Name the wallet."));
    }
    Ok(collapsed)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use jelly_store::NewAddress;
    use jelly_vault::{MasterKey, MasterKeyStore, VaultError, test_util::MemoryKeyStore};
    use parking_lot::Mutex;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;
    use crate::EngineDeps;
    use crate::fixtures::{deps, harness, password, seed_wallet};
    use crate::test_util::config;

    const PASSPHRASE: &str = "eleven marmots";
    const OTHER_PASSPHRASE: &str = "twelve marmots";

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn editing_waits_for_a_lock_transition_and_keeps_the_wallet_locked() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = seed_wallet(engine, "original").await;
        let transition = engine.inner.session.transition.lock().await;
        let mut editing = Box::pin(engine.update_wallet(wallet.id, "renamed", wallet.color));
        timeout(Duration::from_millis(100), &mut editing)
            .await
            .expect_err("editing waits for the transition");

        engine.lock_inner(LockReason::Requested).await;
        drop(transition);
        editing.await.unwrap();
        assert_eq!(engine.inner.store.get_wallet(wallet.id).await.unwrap().name, "renamed");
        assert!(!engine.lock_state_now().is_unlocked());
        assert!(engine.inner.session.current().is_none());
    }

    #[derive(Debug)]
    struct PausedKeyStore {
        store: MemoryKeyStore,
        written: Notify,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl MasterKeyStore for PausedKeyStore {
        fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
            self.store.get(wallet_id)
        }

        fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
            self.store.put(wallet_id, key)?;
            let receiver = self.release.lock().take();
            if let Some(receiver) = receiver {
                self.written.notify_one();
                receiver.recv().map_err(|_| VaultError::KeychainUnavailable)?;
            }
            Ok(())
        }

        fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
            self.store.delete(wallet_id)
        }
    }

    #[tokio::test]
    async fn a_record_read_failure_rolls_back_the_new_vault() {
        let directory = tempfile::tempdir().unwrap();
        let (sender, receiver) = mpsc::channel();
        let keystore = Arc::new(PausedKeyStore {
            store: MemoryKeyStore::new(),
            written: Notify::new(),
            release: Mutex::new(Some(receiver)),
        });
        let deps = EngineDeps {
            keystore: Arc::<PausedKeyStore>::clone(&keystore),
            ..deps(directory.path())
        };
        let engine = WalletEngine::start(config(), deps).await.unwrap().engine;
        let creating = {
            let engine = engine.clone();
            tokio::spawn(async move {
                engine
                    .create_seed_wallet(
                        "doomed",
                        WalletColor::default(),
                        password(),
                        PhraseLength::Twelve,
                        PassphraseInput::None,
                        None,
                    )
                    .await
            })
        };
        keystore.written.notified().await;
        engine.inner.store.delete_wallet(1).await.unwrap();
        sender.send(()).unwrap();
        assert!(matches!(creating.await.unwrap(), Err(CoreError::NotFound { .. })));
        assert!(!vault_path(directory.path(), 1).exists());
        assert!(keystore.store.is_empty());
        assert!(engine.list_wallets().await.unwrap().is_empty());
        assert!(!engine.lock_state_now().is_unlocked());
    }

    async fn wallet_without_a_verifier(engine: &WalletEngine) -> WalletRecord {
        let passphrase = PassphraseInput::Prompt { value: SecretText::new(PASSPHRASE.to_owned()) };
        let created = engine
            .create_seed_wallet(
                "interrupted",
                WalletColor::default(),
                password(),
                PhraseLength::Twelve,
                passphrase,
                None,
            )
            .await
            .unwrap();
        let session = engine.inner.session.current().unwrap();
        session
            .vault_write(|vault| {
                let (id, _) = vault.entries_of_kind(BlobKind::PassphraseVerifier).next().unwrap();
                vault.remove(id)
            })
            .await
            .unwrap();
        created.wallet
    }

    async fn unlock(
        engine: &WalletEngine,
        wallet: &WalletRecord,
        passphrase: &str,
    ) -> Result<(), CoreError> {
        let passphrase = SecretText::new(passphrase.to_owned());
        engine.unlock_wallet(wallet.id, password(), Some(passphrase)).await
    }

    #[tokio::test]
    async fn bug_a_wrong_passphrase_is_refused_by_a_stored_subaddress_without_a_verifier() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = wallet_without_a_verifier(engine).await;
        engine.add_address(ChainId::Monero, None, None).await.unwrap();

        let wrong = unlock(engine, &wallet, OTHER_PASSPHRASE).await;
        assert!(matches!(wrong, Err(CoreError::WrongPassphrase)), "{wrong:?}");
        unlock(engine, &wallet, PASSPHRASE).await.unwrap();
    }

    async fn wallet_with_a_subaddress_of_another_passphrase(engine: &WalletEngine) -> WalletRecord {
        let wallet = wallet_without_a_verifier(engine).await;
        unlock(engine, &wallet, OTHER_PASSPHRASE).await.unwrap();
        let other = engine.add_address(ChainId::Monero, None, None).await.unwrap();
        engine.delete_address(other.id).await.unwrap();
        unlock(engine, &wallet, PASSPHRASE).await.unwrap();
        let other = NewAddress {
            wallet_id: wallet.id,
            chain: other.chain,
            address: other.address,
            source: other.source,
            script_kind: other.script_kind,
            derivation_index: other.derivation_index,
            label: other.label,
        };
        engine.inner.store.insert_address(other).await.unwrap();
        wallet
    }

    #[tokio::test]
    async fn bug_a_derived_address_outranks_a_subaddress_of_another_passphrase() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = wallet_with_a_subaddress_of_another_passphrase(engine).await;
        engine.add_address(ChainId::Solana, None, None).await.unwrap();

        unlock(engine, &wallet, PASSPHRASE).await.unwrap();
        let other = unlock(engine, &wallet, OTHER_PASSPHRASE).await;
        assert!(matches!(other, Err(CoreError::WrongPassphrase)), "{other:?}");
    }

    #[tokio::test]
    async fn bug_any_stored_subaddress_proves_its_passphrase_without_a_verifier() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = wallet_with_a_subaddress_of_another_passphrase(engine).await;
        engine.add_address(ChainId::Monero, None, None).await.unwrap();

        unlock(engine, &wallet, PASSPHRASE).await.unwrap();
        unlock(engine, &wallet, OTHER_PASSPHRASE).await.unwrap();
        let wrong = unlock(engine, &wallet, "thirteen marmots").await;
        assert!(matches!(wrong, Err(CoreError::WrongPassphrase)), "{wrong:?}");
    }

    #[tokio::test]
    async fn bug_a_standalone_key_stays_within_reach_without_a_verifier() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = wallet_with_a_subaddress_of_another_passphrase(engine).await;
        engine.create_imported_address(ChainId::Solana, None, None).await.unwrap();

        unlock(engine, &wallet, PASSPHRASE).await.unwrap();
    }

    #[tokio::test]
    async fn a_seed_with_nothing_to_check_the_passphrase_against_still_opens() {
        let harness = harness().await;
        let wallet = wallet_without_a_verifier(&harness.engine).await;
        unlock(&harness.engine, &wallet, PASSPHRASE).await.unwrap();
        assert!(harness.engine.lock_state_now().is_unlocked());
    }

    #[test]
    fn a_passphrase_input_implies_its_policy() {
        assert_eq!(PassphraseInput::None.policy(), PassphrasePolicy::None);
        assert!(PassphraseInput::None.value().is_none());
        let kept = PassphraseInput::Stored { value: SecretText::new(String::from("kept")) };
        assert_eq!(kept.policy(), PassphrasePolicy::Stored);
        assert!(kept.value().is_some_and(|value| value.with_str(|text| text == "kept")));
        let asked = PassphraseInput::Prompt { value: SecretText::new(String::from("asked")) };
        assert_eq!(asked.policy(), PassphrasePolicy::Prompt);
    }

    #[test]
    fn a_passphrase_input_deserializes_from_its_tagged_form() {
        let input: PassphraseInput =
            serde_json::from_str("{\"kind\":\"prompt\",\"value\":\"pw\"}").unwrap();
        assert_eq!(input.policy(), PassphrasePolicy::Prompt);
        assert!(input.value().is_some_and(|value| value.with_str(|text| text == "pw")));
    }
}
