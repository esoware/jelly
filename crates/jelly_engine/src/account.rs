use std::collections::BTreeMap;
use std::sync::Arc;

use jelly_core::{ChainId, CoreError, ImportedAccount, KeyMaterial, SecretText};
use serde::{Deserialize, Serialize};

use crate::WalletEngine;
use crate::error::blocking;

/// The account of a chain's own wallet, which replaces the one the seed phrase derives.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInput {
    pub chain: ChainId,
    pub words: SecretText,
    pub passphrase: Option<SecretText>,
    /// The one [`WalletEngine::preview_account`] answered with, so a wallet never gets an account
    /// that the user didn't see.
    pub address: String,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPreview {
    pub address: String,
    /// `None` for words that don't say when they were made.
    pub birthday_unix_secs: Option<i64>,
}

/// Can't be swapped later, because the scan and the sends in the vault are the account's.
pub(crate) struct ReplacedAccount {
    pub(crate) chain: ChainId,
    pub(crate) key: Arc<KeyMaterial>,
    birthday_unix_secs: Option<i64>,
}

impl WalletEngine {
    /// Saves nothing.
    pub async fn preview_account(
        &self,
        chain: ChainId,
        words: SecretText,
        passphrase: Option<SecretText>,
    ) -> Result<AccountPreview, CoreError> {
        let (account, address) = self.read_account(chain, words, passphrase).await?;
        Ok(AccountPreview { address, birthday_unix_secs: account.birthday_unix_secs })
    }

    /// The chains whose account the seed phrase doesn't restore.
    pub async fn list_imported_accounts(&self) -> Result<Vec<ChainId>, CoreError> {
        let session = self.require_session().await?;
        Ok(session.imported_accounts().iter().copied().collect())
    }

    pub(crate) async fn open_account(
        &self,
        input: AccountInput,
    ) -> Result<ReplacedAccount, CoreError> {
        let AccountInput { chain, words, passphrase, address } = input;
        let (account, opened) = self.read_account(chain, words, passphrase).await?;
        if opened != address {
            return Err(CoreError::invalid_input(
                "The account's words or passphrase have changed. Check its address again.",
            ));
        }
        let ImportedAccount { key, birthday_unix_secs } = account;
        Ok(ReplacedAccount { chain, key: Arc::new(key), birthday_unix_secs })
    }

    async fn read_account(
        &self,
        chain: ChainId,
        words: SecretText,
        passphrase: Option<SecretText>,
    ) -> Result<(ImportedAccount, String), CoreError> {
        let entry = self.inner.table.entry(chain);
        let (mut account, address) = blocking(move || {
            let account =
                words.with_str(|words| entry.import_account(words, passphrase.as_ref()))?;
            let address = entry.address(&account.key, None)?;
            Ok::<_, CoreError>((account, address))
        })
        .await?;
        // One from a clock set wrong would start the scan past the account's payments.
        let now_secs = self.inner.clock.now_secs().ok();
        account.birthday_unix_secs = account
            .birthday_unix_secs
            .filter(|&birthday| now_secs.is_some_and(|now_secs| birthday <= now_secs));
        Ok((account, address))
    }

    /// The birthday of a new seed says nothing about an account from elsewhere.
    pub(crate) fn note_birthday(
        &self,
        birthdays: &mut BTreeMap<ChainId, u64>,
        account: &ReplacedAccount,
    ) {
        birthdays.remove(&account.chain);
        let entry = self.inner.table.entry(account.chain);
        let heights = account.birthday_unix_secs.and_then(|secs| entry.height_range_at(secs));
        birthdays.extend(heights.map(|heights| (account.chain, *heights.start())));
    }
}
