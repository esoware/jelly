use jelly_core::{ChainId, CoreError, KeySource};
use jelly_mnemonic::Mnemonic;
use jelly_vault::{BlobKind, SecretBlob, VaultPassword};
use secrecy::SecretString;
use zeroize::Zeroizing;

use crate::error::blocking;
use crate::{WalletEngine, derive, seed};

const TARGET: &str = "jelly::engine::export";

impl WalletEngine {
    pub async fn export_seed_phrase(
        &self,
        password: SecretString,
    ) -> Result<Zeroizing<String>, CoreError> {
        let entropy = self.reauthed_export(password, BlobKind::SeedEntropy).await?;
        let phrase = blocking(move || {
            entropy.with_bytes(Mnemonic::from_entropy).map(|mnemonic| mnemonic.phrase())
        })
        .await?;
        tracing::warn!(target: TARGET, "seed phrase exported");
        Ok(phrase)
    }

    pub async fn export_seed_passphrase(
        &self,
        password: SecretString,
    ) -> Result<Zeroizing<String>, CoreError> {
        let blob = self.reauthed_export(password, BlobKind::SeedPassphrase).await?;
        let passphrase = blob.with_bytes(seed::passphrase_text)?;
        tracing::warn!(target: TARGET, "seed passphrase exported");
        Ok(passphrase)
    }

    pub async fn export_seed_entropy_hex(
        &self,
        password: SecretString,
    ) -> Result<Zeroizing<String>, CoreError> {
        let entropy = self.reauthed_export(password, BlobKind::SeedEntropy).await?;
        tracing::warn!(target: TARGET, "seed entropy exported");
        Ok(entropy.with_bytes(|bytes| Zeroizing::new(hex::encode(bytes))))
    }

    pub async fn export_account_seed(
        &self,
        chain: ChainId,
        password: SecretString,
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
        password: SecretString,
    ) -> Result<Zeroizing<String>, CoreError> {
        let session = self.require_session().await?;
        session.verify_password(password).await?;
        let key = session.entry(chain).account_view_key(session.account_key(chain)?)?;
        tracing::warn!(target: TARGET, chain = chain.as_str(), "account view key exported");
        Ok(key)
    }

    pub async fn export_private_key(
        &self,
        address_id: i64,
        password: SecretString,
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

    /// The vault checks the password itself, so a caller can't skip it.
    async fn reauthed_export(
        &self,
        password: SecretString,
        kind: BlobKind,
    ) -> Result<SecretBlob, CoreError> {
        let session = self.require_session().await?;
        let password = VaultPassword::new(password);
        session.vault_reauth(move |vault| vault.export(&password, kind)).await
    }
}
