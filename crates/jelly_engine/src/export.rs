use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use jelly_core::{ChainId, CoreError, KeySource, SecretText, TxId};
use jelly_mnemonic::Mnemonic;
use jelly_vault::{BlobKind, SecretBlob, VaultPassword};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::error::blocking;
use crate::{WalletEngine, derive, seed};

const TARGET: &str = "jelly::engine::export";

#[derive(Serialize)]
struct ExportedContacts {
    contacts: Vec<ExportedContact>,
    labels: Vec<ExportedLabel>,
}

#[derive(Serialize)]
struct ExportedContact {
    chain: ChainId,
    address: String,
    reference: Option<String>,
    name: String,
    note: Option<String>,
}

#[derive(Serialize)]
struct ExportedLabel {
    chain: ChainId,
    address: String,
    label: String,
}

impl WalletEngine {
    pub async fn export_seed_phrase(
        &self,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let entropy = self.reauthed_export(password, BlobKind::SeedEntropy).await?;
        let phrase = blocking(move || {
            entropy.with_bytes(Mnemonic::from_entropy).map(|mnemonic| mnemonic.phrase())
        })
        .await?;
        tracing::warn!(target: TARGET, "seed phrase exported");
        self.note_backup().await;
        Ok(phrase)
    }

    pub async fn export_seed_passphrase(
        &self,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let blob = self.reauthed_export(password, BlobKind::SeedPassphrase).await?;
        let passphrase = blob.with_bytes(seed::passphrase_text)?;
        tracing::warn!(target: TARGET, "seed passphrase exported");
        Ok(passphrase)
    }

    pub async fn export_seed_entropy_hex(
        &self,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let entropy = self.reauthed_export(password, BlobKind::SeedEntropy).await?;
        tracing::warn!(target: TARGET, "seed entropy exported");
        self.note_backup().await;
        Ok(entropy.with_bytes(|bytes| Zeroizing::new(hex::encode(bytes))))
    }

    pub async fn export_account_seed(
        &self,
        chain: ChainId,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let session = self.require_session().await?;
        session.verify_password(password).await?;
        let account = session.account_key(chain)?;
        let seed = session.entry(chain).account_seed_words(account)?;
        tracing::warn!(
            target: TARGET,
            chain = chain.as_str(),
            "account seed exported"
        );
        Ok(seed)
    }

    pub async fn export_account_view_key(
        &self,
        chain: ChainId,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let session = self.require_session().await?;
        session.verify_password(password).await?;
        let key = session.entry(chain).account_view_key(session.account_key(chain)?)?;
        tracing::warn!(target: TARGET, chain = chain.as_str(), "account view key exported");
        Ok(key)
    }

    /// With the recipient's address, it proves what `txid` paid them.
    pub async fn export_tx_key(
        &self,
        txid: &TxId,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let session = self.require_session().await?;
        let adapter = self.adapter(txid.chain())?;
        session.verify_password(password).await?;
        let key = adapter.tx_key(txid).ok_or_else(|| {
            CoreError::invalid_input(
                "Jelly has no key for this payment. Another wallet sent it, or a version of Jelly \
                 that did not keep keys.",
            )
        })?;
        tracing::warn!(target: TARGET, chain = txid.chain().as_str(), "transaction key exported");
        Ok(key)
    }

    pub async fn export_private_key(
        &self,
        address_id: i64,
        password: SecretText,
    ) -> Result<Zeroizing<String>, CoreError> {
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        // Another wallet hashes a view key from a subaddress's spend key and opens an empty
        // account. `export_account_seed` covers every subaddress.
        if matches!(row.source, KeySource::Subaddress { .. }) {
            return Err(CoreError::Unsupported("a subaddress has no key that restores it"));
        }
        session.verify_password(password).await?;
        let key = session
            .derive(move |session| {
                let material = derive::resolve_key(session, &row)?;
                Ok::<_, CoreError>(session.entry(row.chain).export_key(&material)?)
            })
            .await?;
        tracing::warn!(target: TARGET, address_id, "private key exported");
        Ok(key)
    }

    /// Writes the open wallet's contacts and address labels as a new JSON file in `directory`, and
    /// returns its path.
    pub async fn save_contacts_file(&self, directory: PathBuf) -> Result<PathBuf, CoreError> {
        let contacts = self.list_contacts().await?.into_iter().map(|contact| ExportedContact {
            chain: contact.chain,
            address: contact.address,
            reference: contact.reference,
            name: contact.name,
            note: contact.note,
        });
        let labels = self.list_addresses(None).await?.into_iter().filter_map(|row| {
            row.label.map(|label| ExportedLabel { chain: row.chain, address: row.address, label })
        });
        let exported = ExportedContacts { contacts: contacts.collect(), labels: labels.collect() };
        let json = serde_json::to_vec_pretty(&exported)
            .map_err(|error| CoreError::internal("the contact export", error))?;
        blocking(move || {
            write_new(&directory, "jelly-contacts", "json", &json)
                .map_err(|error| CoreError::storage("the contact export", error))
        })
        .await
    }

    /// Logged and not reported, since the secret is shown either way.
    async fn note_backup(&self) {
        if let Err(error) = self.finish_backup().await {
            tracing::warn!(target: TARGET, %error, "could not store that the wallet is backed up");
        }
    }

    /// The vault checks the password itself, so a caller can't skip it.
    async fn reauthed_export(
        &self,
        password: SecretText,
        kind: BlobKind,
    ) -> Result<SecretBlob, CoreError> {
        let session = self.require_session().await?;
        let password = VaultPassword::new(password);
        session.vault_reauth(move |vault| vault.export(&password, kind)).await
    }
}

pub(crate) fn write_new(
    directory: &Path,
    stem: &str,
    extension: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    for number in 1..=u16::MAX {
        let name = match number {
            1 => format!("{stem}.{extension}"),
            _ => format!("{stem}-{number}.{extension}"),
        };
        let path = directory.join(name);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        file.write_all(bytes).and_then(|()| file.sync_all()).inspect_err(|_| {
            let _ = fs::remove_file(&path);
        })?;
        return Ok(path);
    }
    Err(ErrorKind::AlreadyExists.into())
}
