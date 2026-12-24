use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use jelly_core::KeyMaterial;
use parking_lot::Mutex;
use secrecy::{ExposeSecret as _, SecretBox};

use crate::disk;
use crate::entry::{BlobKind, EntryId, SecretBlob};
use crate::error::VaultError;
use crate::kdf::{Argon2Params, VaultPassword};
use crate::keychain::{MasterKey, MasterKeyStore};
use crate::keys::{KEY_LEN, SessionKeys, header_mac_key};
use crate::payload;
use crate::vault_file::VaultFile;

const TARGET: &str = "jelly::vault";

/// Methods that touch the file block. Async callers run them in `spawn_blocking`.
#[derive(Debug, Clone)]
pub struct Vault {
    path: PathBuf,
    wallet_id: String,
    store: Arc<dyn MasterKeyStore>,
    kdf_params: Argon2Params,
}

impl Vault {
    /// `kdf_params` are what this handle writes and upgrades to, never below
    /// [`Argon2Params::MINIMUM`].
    pub fn new(
        path: impl Into<PathBuf>,
        wallet_id: impl Into<String>,
        store: Arc<dyn MasterKeyStore>,
        kdf_params: Argon2Params,
    ) -> Self {
        Self { path: path.into(), wallet_id: wallet_id.into(), store, kdf_params }
    }

    fn has_file(&self) -> bool {
        self.path.is_file() || self.staged_path().is_file()
    }

    /// Whether [`Vault::create`] would refuse.
    pub fn is_claimed(&self) -> Result<bool, VaultError> {
        Ok(self.has_file() || self.store.get(&self.wallet_id)?.is_some())
    }

    /// Refuses an existing master key even with no file here, since it may be the only key
    /// for a moved or backed-up copy.
    ///
    /// The platform keychain has no create-if-absent, so provisioning is serialized in this
    /// process and the app runs as a single instance.
    pub fn create(&self, password: &VaultPassword) -> Result<UnlockedVault, VaultError> {
        static PROVISIONING: Mutex<()> = Mutex::new(());
        let _provisioning = PROVISIONING.lock();
        if self.has_file() {
            return Err(VaultError::AlreadyExists(self.path.clone()));
        }
        if self.store.get(&self.wallet_id)?.is_some() {
            return Err(VaultError::KeychainOccupied);
        }

        let master = MasterKey::generate()?;
        self.store.put(&self.wallet_id, &master)?;
        let unlocked = self.provision(&master, password).inspect_err(|_| {
            // No file was sealed under this key, so nothing needs it.
            if let Err(cleanup_error) = self.store.delete(&self.wallet_id) {
                tracing::warn!(
                    target: TARGET,
                    error = %cleanup_error,
                    "couldn't remove the orphaned master key"
                );
            }
        })?;
        tracing::info!(target: TARGET, "vault created");
        Ok(unlocked)
    }

    /// A header MAC failure means corruption, a commitment mismatch means a wrong password,
    /// and an AEAD failure after that means corruption.
    ///
    /// Raises weaker KDF parameters to the handle's. A failed upgrade doesn't fail the unlock.
    pub fn unlock(&self, password: &VaultPassword) -> Result<UnlockedVault, VaultError> {
        let (file, master, mac_key) = self.read_authentic()?;
        let derivation = file.derivation();
        let password_keys =
            derivation.proven_keys(&master, password, &self.wallet_id, &file.commitment)?;
        drop(master);

        let keys = SessionKeys::new(&password_keys, mac_key, derivation);
        let plaintext = file.open(&keys.cipher)?;
        let entries = payload::decode(&plaintext)?;
        drop(plaintext);

        let mut session = UnlockedVault { handle: self.clone(), keys, entries };
        let raised = derivation.kdf_params.at_least(self.kdf_params);
        if raised != derivation.kdf_params {
            match session.rekey(password, raised) {
                Ok(()) => tracing::info!(target: TARGET, "vault kdf parameters upgraded"),
                Err(error) => tracing::warn!(
                    target: TARGET,
                    %error,
                    "couldn't upgrade the vault kdf parameters"
                ),
            }
        }
        Ok(session)
    }

    fn read_authentic(
        &self,
    ) -> Result<(VaultFile, MasterKey, SecretBox<[u8; KEY_LEN]>), VaultError> {
        let bytes = fs::read(&self.path).map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                VaultError::FileNotFound(self.path.clone())
            } else {
                VaultError::io(&self.path, error)
            }
        })?;
        let file = VaultFile::parse(&bytes)?;
        if file.wallet_id != self.wallet_id {
            return Err(VaultError::corrupt("the file belongs to a different wallet"));
        }

        let master = self.master()?;
        let mac_key = header_mac_key(&master, &file.derivation().hkdf_salt, &self.wallet_id);
        file.verify_integrity(mac_key.expose_secret())?;
        Ok((file, master, mac_key))
    }

    /// Falls back to the staged copy after an interrupted destroy. A missing or foreign file
    /// never authorizes deleting a key that could belong to a moved vault. With the key gone
    /// there is none to protect, and the file can never open again.
    pub fn authorize_destruction(&self) -> Result<(), VaultError> {
        let refusal = match self.read_authentic() {
            Ok(_) | Err(VaultError::KeychainMissing) => return Ok(()),
            Err(error @ VaultError::FileNotFound(_)) => error,
            Err(error) => return Err(error),
        };
        let staged = Self { path: self.staged_path(), ..self.clone() };
        match staged.read_authentic() {
            Ok(_) | Err(VaultError::KeychainMissing) => Ok(()),
            Err(VaultError::FileNotFound(_)) => {
                if self.is_claimed()? {
                    Err(refusal)
                } else {
                    Ok(())
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Call [`Vault::authorize_destruction`] first, unless rolling back an unfinished creation.
    /// The staged copy outlives both removals, so a failure partway leaves something to
    /// authorize the retry.
    pub fn destroy(&self) -> Result<(), VaultError> {
        let staged = self.staged_path();
        match fs::read(&self.path) {
            Ok(bytes) => disk::write(&staged, &bytes)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(VaultError::io(&self.path, error)),
        }
        disk::remove_if_present(&self.path)?;
        self.store.delete(&self.wallet_id)?;
        disk::remove_if_present(&staged)?;
        tracing::warn!(target: TARGET, "vault destroyed");
        Ok(())
    }

    fn staged_path(&self) -> PathBuf {
        self.path.with_added_extension("deleting")
    }

    fn provision(
        &self,
        master: &MasterKey,
        password: &VaultPassword,
    ) -> Result<UnlockedVault, VaultError> {
        let keys = SessionKeys::derive(master, password, &self.wallet_id, self.kdf_params)?;
        let session = UnlockedVault { handle: self.clone(), keys, entries: BTreeMap::new() };
        disk::create(&self.path, &session.seal()?)?;
        Ok(session)
    }

    fn master(&self) -> Result<MasterKey, VaultError> {
        self.store.get(&self.wallet_id)?.ok_or(VaultError::KeychainMissing)
    }
}

/// Every change rewrites the file before it returns and rolls memory back if the write
/// fails.
pub struct UnlockedVault {
    handle: Vault,
    keys: SessionKeys,
    entries: BTreeMap<EntryId, SecretBlob>,
}

impl fmt::Debug for UnlockedVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnlockedVault")
            .field("wallet_id", &self.handle.wallet_id)
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl UnlockedVault {
    #[cfg(feature = "test-util")]
    pub const fn kdf_params(&self) -> Argon2Params {
        self.keys.derivation.kdf_params
    }

    #[cfg(feature = "test-util")]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    #[cfg(feature = "test-util")]
    pub fn read(&self, id: EntryId) -> Result<SecretBlob, VaultError> {
        self.entries.get(&id).map(SecretBlob::duplicate).ok_or(VaultError::EntryNotFound(id))
    }

    pub fn entries_of_kind(&self, kind: BlobKind) -> impl Iterator<Item = (EntryId, &SecretBlob)> {
        self.entries
            .iter()
            .filter(move |(_, blob)| blob.kind() == kind)
            .map(|(id, blob)| (*id, blob))
    }

    /// A wallet holds at most one seed, stored passphrase, and verifier.
    fn find(&self, kind: BlobKind) -> Option<(EntryId, &SecretBlob)> {
        self.entries_of_kind(kind).next()
    }

    pub fn read_first(&self, kind: BlobKind) -> Option<SecretBlob> {
        self.find(kind).map(|(_, blob)| blob.duplicate())
    }

    /// For a secret that leaves the application. Checks the password here, so no caller can
    /// skip re-authentication.
    pub fn export(
        &self,
        password: &VaultPassword,
        kind: BlobKind,
    ) -> Result<SecretBlob, VaultError> {
        self.verify_password(password)?;
        let (id, blob) = self.find(kind).ok_or(VaultError::NoEntryOfKind(kind))?;
        tracing::warn!(target: TARGET, entry = %id, ?kind, "vault secret exported");
        Ok(blob.duplicate())
    }

    /// No password check. A caller that hands a secret out re-authenticates first through
    /// [`UnlockedVault::verify_password`].
    pub fn key_material(&self, id: EntryId) -> Result<KeyMaterial, VaultError> {
        let blob = self.entries.get(&id).ok_or(VaultError::EntryNotFound(id))?;
        blob.key_material().ok_or(VaultError::NotKeyMaterial(id))
    }

    /// Costs a full KDF pass on purpose.
    pub fn verify_password(&self, password: &VaultPassword) -> Result<(), VaultError> {
        let master = self.handle.master()?;
        let SessionKeys { derivation, commitment, .. } = &self.keys;
        derivation.proven_keys(&master, password, &self.handle.wallet_id, commitment)?;
        Ok(())
    }

    pub fn insert(&mut self, blob: SecretBlob) -> Result<EntryId, VaultError> {
        let id = EntryId::generate()?;
        self.entries.insert(id, blob);
        self.persist().inspect_err(|_| {
            self.entries.remove(&id);
        })?;
        Ok(id)
    }

    /// Leaves the file alone when the entry already holds `blob`, as it does after most Monero
    /// passes.
    pub fn replace(&mut self, id: EntryId, blob: SecretBlob) -> Result<(), VaultError> {
        let slot = self.entries.get_mut(&id).ok_or(VaultError::EntryNotFound(id))?;
        if *slot == blob {
            return Ok(());
        }
        let previous = mem::replace(slot, blob);
        self.persist().inspect_err(|_| {
            self.entries.insert(id, previous);
        })
    }

    /// Earlier copies of the file still hold the entry.
    pub fn remove(&mut self, id: EntryId) -> Result<(), VaultError> {
        let removed = self.entries.remove(&id).ok_or(VaultError::EntryNotFound(id))?;
        self.persist().inspect_err(|_| {
            self.entries.insert(id, removed);
        })?;
        tracing::warn!(target: TARGET, entry = %id, "vault entry destroyed");
        Ok(())
    }

    /// Keeps the keychain master key. Raises KDF parameters as [`Vault::unlock`] does.
    pub fn change_password(
        &mut self,
        current: &VaultPassword,
        new: &VaultPassword,
    ) -> Result<(), VaultError> {
        self.verify_password(current)?;
        self.rekey(new, self.keys.derivation.kdf_params.at_least(self.handle.kdf_params))?;
        tracing::info!(target: TARGET, "vault password changed");
        Ok(())
    }

    fn rekey(
        &mut self,
        password: &VaultPassword,
        kdf_params: Argon2Params,
    ) -> Result<(), VaultError> {
        let master = self.handle.master()?;
        let keys = SessionKeys::derive(&master, password, &self.handle.wallet_id, kdf_params)?;
        drop(master);
        let previous = mem::replace(&mut self.keys, keys);
        self.persist().inspect_err(|_| self.keys = previous)
    }

    fn persist(&self) -> Result<(), VaultError> {
        disk::write(&self.handle.path, &self.seal()?)
    }

    fn seal(&self) -> Result<Vec<u8>, VaultError> {
        let plaintext = payload::encode(&self.entries)?;
        Ok(VaultFile::seal(&self.handle.wallet_id, &self.keys, plaintext)?.to_bytes())
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize as _;
    use serde_json::Value;
    use tempfile::TempDir;
    use zeroize::Zeroizing;

    use super::*;
    use crate::entry::BlobContent;
    use crate::test_util::{MemoryKeyStore, password};

    const WALLET_ID: &str = "jelly-test-wallet";
    const PASSWORD: &str = "correct horse battery staple";

    fn sealed(wallet_id: &str, password_text: &str, byte: u8) -> (TempDir, Vault) {
        let directory = tempfile::tempdir().unwrap();
        let handle = Vault::new(
            directory.path().join("wallet.vault"),
            wallet_id,
            Arc::new(MemoryKeyStore::new()),
            Argon2Params::MINIMUM,
        );
        let mut vault = handle.create(&password(password_text)).unwrap();
        vault
            .insert(SecretBlob::new(BlobContent::SeedEntropy, Zeroizing::new(vec![byte; 32])))
            .unwrap();
        (directory, handle)
    }

    fn header(handle: &Vault) -> Value {
        serde_json::from_slice(&fs::read(&handle.path).unwrap()).unwrap()
    }

    fn restamp(handle: &Vault, header: &Value) {
        let mut file = VaultFile::deserialize(header).unwrap();
        let master = handle.master().unwrap();
        let mac_key = header_mac_key(&master, &file.derivation().hkdf_salt, &file.wallet_id);
        file.stamp(mac_key.expose_secret());
        fs::write(&handle.path, file.to_bytes()).unwrap();
    }

    fn transplant(handle: &Vault, donor: &Vault, pointers: &[&str]) {
        let donated = header(donor);
        let mut forged = header(handle);
        for &pointer in pointers {
            *forged.pointer_mut(pointer).unwrap() = donated.pointer(pointer).unwrap().clone();
        }
        restamp(handle, &forged);
    }

    #[test]
    fn an_attacker_holding_the_master_key_still_needs_the_password() {
        let (_directory, handle) = sealed(WALLET_ID, PASSWORD, 0x11);
        let (_donor_directory, donor) = sealed("other-wallet", "a different password", 0x99);
        transplant(
            &handle,
            &donor,
            &["/aead/nonce", "/ciphertext", "/kdf/salt", "/hkdf/salt", "/commitment"],
        );

        // The header verifies, so the refusal comes from the donor's commitment, derived under
        // another master key and wallet id.
        assert!(matches!(handle.unlock(&password(PASSWORD)), Err(VaultError::WrongPassword)));
        assert!(matches!(
            handle.unlock(&password("a different password")),
            Err(VaultError::WrongPassword)
        ));
    }

    #[test]
    fn a_transplanted_ciphertext_is_corruption_and_not_a_wrong_password() {
        let (_directory, handle) = sealed(WALLET_ID, PASSWORD, 0x11);
        let (_donor_directory, donor) = sealed("donor-wallet", PASSWORD, 0x99);
        transplant(&handle, &donor, &["/aead/nonce", "/ciphertext"]);

        match handle.unlock(&password(PASSWORD)) {
            Err(VaultError::Corrupt { .. }) => {}
            other => panic!("expected corruption, got {other:?}"),
        }
    }

    #[test]
    fn a_downgraded_kdf_is_refused_before_the_kdf_runs() {
        let (_directory, handle) = sealed(WALLET_ID, PASSWORD, 0x11);
        let mut forged = header(&handle);
        forged["kdf"]["m_cost_kib"] = Value::from(8u32);
        forged["kdf"]["t_cost"] = Value::from(1u32);
        forged["kdf"]["p_cost"] = Value::from(1u32);
        restamp(&handle, &forged);

        assert!(matches!(
            handle.unlock(&password(PASSWORD)),
            Err(VaultError::WeakKdfParams { field: "m_cost_kib" })
        ));
    }
}
