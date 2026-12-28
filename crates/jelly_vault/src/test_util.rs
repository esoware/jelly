use std::collections::HashMap;
use std::fmt;

use jelly_core::SecretText;
use parking_lot::Mutex;

use crate::error::VaultError;
use crate::kdf::VaultPassword;
use crate::keychain::{MASTER_KEY_LEN, MasterKey, MasterKeyStore};

pub fn password(value: &str) -> VaultPassword {
    VaultPassword::new(SecretText::new(value.to_owned()))
}

#[derive(Default)]
pub struct MemoryKeyStore {
    keys: Mutex<HashMap<String, [u8; MASTER_KEY_LEN]>>,
}

impl MemoryKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_key(wallet_id: &str, key: [u8; MASTER_KEY_LEN]) -> Self {
        let store = Self::new();
        store.keys.lock().insert(wallet_id.to_owned(), key);
        store
    }

    pub fn is_empty(&self) -> bool {
        self.keys.lock().is_empty()
    }

    pub fn contains(&self, wallet_id: &str) -> bool {
        self.keys.lock().contains_key(wallet_id)
    }

    pub fn key_bytes(&self, wallet_id: &str) -> Option<[u8; MASTER_KEY_LEN]> {
        self.keys.lock().get(wallet_id).copied()
    }
}

impl fmt::Debug for MemoryKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MemoryKeyStore({} keys, <redacted>)", self.keys.lock().len())
    }
}

impl MasterKeyStore for MemoryKeyStore {
    fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        Ok(self.keys.lock().get(wallet_id).copied().map(MasterKey::from_bytes))
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        self.keys.lock().insert(wallet_id.to_owned(), key.with_bytes(|bytes| *bytes));
        Ok(())
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        self.keys.lock().remove(wallet_id);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FailingKeyStore;

impl FailingKeyStore {
    fn refusal() -> VaultError {
        VaultError::Keychain(keyring::Error::NoStorageAccess("the store is locked".into()))
    }
}

impl MasterKeyStore for FailingKeyStore {
    fn check_available(&self) -> Result<(), VaultError> {
        Err(VaultError::KeychainUnavailable)
    }

    fn get(&self, _wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        Err(Self::refusal())
    }

    fn put(&self, _wallet_id: &str, _key: &MasterKey) -> Result<(), VaultError> {
        Err(Self::refusal())
    }

    fn delete(&self, _wallet_id: &str) -> Result<(), VaultError> {
        Err(Self::refusal())
    }
}
