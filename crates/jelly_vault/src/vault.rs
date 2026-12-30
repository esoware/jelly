use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::mem;
use std::path::{Path, PathBuf};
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
    /// `kdf_params` are what [`Vault::create`] writes, never below [`Argon2Params::MINIMUM`].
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
    ///
    /// `blobs` are in the first file written, so no crash leaves some of them out.
    pub fn create(
        &self,
        password: &VaultPassword,
        blobs: impl IntoIterator<Item = SecretBlob>,
    ) -> Result<UnlockedVault, VaultError> {
        static PROVISIONING: Mutex<()> = Mutex::new(());
        let _provisioning = PROVISIONING.lock();
        if self.has_file() {
            return Err(VaultError::AlreadyExists(self.path.clone()));
        }
        if self.store.get(&self.wallet_id)?.is_some() {
            return Err(VaultError::KeychainOccupied);
        }

        // The file comes first, since one without its key can be deleted, while a key without its
        // file could belong to a moved vault.
        let master = MasterKey::generate()?;
        let unlocked = self.provision(&master, password, blobs)?;
        self.store.put(&self.wallet_id, &master).inspect_err(|_| drop(self.destroy()))?;
        tracing::info!(target: TARGET, "vault created");
        Ok(unlocked)
    }

    /// A header MAC failure means corruption, a commitment mismatch means a wrong password,
    /// and an AEAD failure after that means corruption.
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

        let mut vault = UnlockedVault { handle: self.clone(), keys, entries };
        if let Err(error) = vault.load_state() {
            tracing::warn!(target: TARGET, %error, "the scan state can't be read, so it starts over");
        }
        vault.remove_covered_leftovers();
        Ok(vault)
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
            Ok(bytes) => disk::replace_file(&staged, &bytes)
                .map_err(|error| VaultError::io(&staged, error))?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(VaultError::io(&self.path, error)),
        }
        disk::remove_if_present(&self.path)?;
        disk::remove_if_present(&self.state_path())?;
        for leftover in disk::leftovers(disk::parent_of(&self.path)) {
            let file = fs::read(&leftover).ok().and_then(|bytes| VaultFile::parse(&bytes).ok());
            if file.is_some_and(|file| file.wallet_id == self.wallet_id) {
                disk::remove_if_present(&leftover)?;
            }
        }
        self.store.delete(&self.wallet_id)?;
        disk::remove_if_present(&staged)?;
        tracing::warn!(target: TARGET, "vault destroyed");
        Ok(())
    }

    fn staged_path(&self) -> PathBuf {
        self.path.with_added_extension("deleting")
    }

    fn state_path(&self) -> PathBuf {
        self.path.with_added_extension("state")
    }

    fn provision(
        &self,
        master: &MasterKey,
        password: &VaultPassword,
        blobs: impl IntoIterator<Item = SecretBlob>,
    ) -> Result<UnlockedVault, VaultError> {
        let keys = SessionKeys::derive(master, password, &self.wallet_id, self.kdf_params)?;
        let entries = blobs
            .into_iter()
            .map(|blob| Ok((EntryId::generate()?, blob)))
            .collect::<Result<_, VaultError>>()?;
        let session = UnlockedVault { handle: self.clone(), keys, entries };
        disk::create(&self.path, &session.seal(false)?)?;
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
        let kind = blob.kind();
        self.entries.insert(id, blob);
        self.persist(kind).inspect_err(|_| {
            self.entries.remove(&id);
        })?;
        Ok(id)
    }

    /// Most Monero passes put back the blob the entry already holds.
    pub fn replace(&mut self, id: EntryId, blob: SecretBlob) -> Result<(), VaultError> {
        let slot = self.entries.get_mut(&id).ok_or(VaultError::EntryNotFound(id))?;
        if *slot == blob {
            return Ok(());
        }
        let previous = mem::replace(slot, blob);
        self.persist(previous.kind()).inspect_err(|_| {
            self.entries.insert(id, previous);
        })
    }

    /// Earlier copies of the file still hold the entry.
    pub fn remove(&mut self, id: EntryId) -> Result<(), VaultError> {
        let removed = self.entries.remove(&id).ok_or(VaultError::EntryNotFound(id))?;
        self.persist(removed.kind()).inspect_err(|_| {
            self.entries.insert(id, removed);
        })?;
        tracing::warn!(target: TARGET, entry = %id, "vault entry destroyed");
        Ok(())
    }

    /// Keeps the keychain master key.
    pub fn change_password(
        &mut self,
        current: &VaultPassword,
        new: &VaultPassword,
    ) -> Result<(), VaultError> {
        self.verify_password(current)?;
        let master = self.handle.master()?;
        let kdf_params = self.keys.derivation.kdf_params;
        let keys = SessionKeys::derive(&master, new, &self.handle.wallet_id, kdf_params)?;
        drop(master);
        let previous = mem::replace(&mut self.keys, keys);
        self.persist(BlobKind::SeedEntropy).inspect_err(|_| self.keys = previous)?;
        if self.find(BlobKind::MoneroScanState).is_some()
            && let Err(error) = self.persist(BlobKind::MoneroScanState)
        {
            tracing::warn!(target: TARGET, %error, "the next pass has to write the scan state again");
        }
        tracing::info!(target: TARGET, "vault password changed");
        Ok(())
    }

    /// Monero's scan changes with every block, so it has a file of its own.
    fn persist(&self, kind: BlobKind) -> Result<(), VaultError> {
        let is_state = kind == BlobKind::MoneroScanState;
        let path = if is_state { self.handle.state_path() } else { self.handle.path.clone() };
        disk::replace_file(&path, &self.seal(is_state)?)
            .map_err(|error| VaultError::io(path, error))
    }

    /// 0.5.0 kept the scan in the vault file, so it moves out before that is written again.
    fn load_state(&mut self) -> Result<(), VaultError> {
        let path = self.handle.state_path();
        if path.exists() {
            let state = self.read_entries(&path)?;
            // The vault file still holds a copy until it is written again.
            self.entries.retain(|_, blob| blob.kind() != BlobKind::MoneroScanState);
            self.entries.extend(state);
        } else if self.find(BlobKind::MoneroScanState).is_some() {
            self.persist(BlobKind::MoneroScanState)?;
        }
        Ok(())
    }

    /// Keeps one sealed under another password, since nothing here can read it.
    fn remove_covered_leftovers(&self) {
        for leftover in disk::leftovers(disk::parent_of(&self.handle.path)) {
            let is_covered = self.read_entries(&leftover).is_ok_and(|entries| {
                entries.iter().all(|(id, blob)| {
                    // An older scan is only read again.
                    blob.kind() == BlobKind::MoneroScanState || self.entries.get(id) == Some(blob)
                })
            });
            if is_covered {
                let _ = fs::remove_file(leftover);
            }
        }
    }

    fn read_entries(&self, path: &Path) -> Result<BTreeMap<EntryId, SecretBlob>, VaultError> {
        let bytes = fs::read(path).map_err(|error| VaultError::io(path, error))?;
        payload::decode(&VaultFile::parse(&bytes)?.open(&self.keys.cipher)?)
    }

    fn seal(&self, is_state: bool) -> Result<Vec<u8>, VaultError> {
        let entries = self
            .entries
            .iter()
            .filter(|(_, blob)| (blob.kind() == BlobKind::MoneroScanState) == is_state)
            .map(|(id, blob)| (*id, blob.duplicate()))
            .collect();
        let plaintext = payload::encode(&entries)?;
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
        let seed = SecretBlob::new(BlobContent::SeedEntropy, Zeroizing::new(vec![byte; 32]));
        handle.create(&password(password_text), [seed]).unwrap();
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
}
