use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jelly_core::KeyKind;
use jelly_vault::{
    Argon2Params, BlobContent, BlobKind, EntryId, MasterKey, MasterKeyStore as _, SecretBlob,
    UnlockedVault, Vault, VaultError,
    test_util::{MemoryKeyStore, password},
};
use serde_json::Value;
use tempfile::TempDir;
use zeroize::Zeroizing;

pub(crate) const WALLET_ID: &str = "jelly-test-wallet";
pub(crate) const TEST_PASSWORD: &str = "correct horse battery staple";

pub(crate) fn blob(content: BlobContent, byte: u8, length: usize) -> SecretBlob {
    SecretBlob::new(content, Zeroizing::new(vec![byte; length]))
}

pub(crate) fn seed() -> SecretBlob {
    blob(BlobContent::SeedEntropy, 0x11, 32)
}

pub(crate) fn key() -> SecretBlob {
    blob(BlobContent::PrivateKey(KeyKind::Secp256k1), 0x22, 32)
}

pub(crate) fn filled() -> TempVault {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    vault.insert(seed()).expect("insert the seed");
    vault.insert(key()).expect("insert the key");
    fixture
}

pub(crate) fn ids_of_kind(vault: &UnlockedVault, kind: BlobKind) -> Vec<EntryId> {
    vault.entries_of_kind(kind).map(|(id, _)| id).collect()
}

pub(crate) fn missing_entry_id() -> EntryId {
    EntryId::parse(&"ee".repeat(16)).expect("32 hex characters are an entry id")
}

/// Writes at [`Argon2Params::MINIMUM`], the real floor, so every fixture opens in a shipping
/// build.
#[derive(Debug)]
pub(crate) struct TempVault {
    _directory: TempDir,
    path: PathBuf,
    wallet_id: String,
    store: Arc<MemoryKeyStore>,
    vault: Vault,
}

impl TempVault {
    pub(crate) fn new(wallet_id: &str) -> Self {
        Self::build(wallet_id, Arc::new(MemoryKeyStore::new()))
    }

    pub(crate) fn with_master_key(wallet_id: &str, key: [u8; 32]) -> Self {
        Self::build(wallet_id, Arc::new(MemoryKeyStore::with_key(wallet_id, key)))
    }

    fn build(wallet_id: &str, store: Arc<MemoryKeyStore>) -> Self {
        let directory = tempfile::tempdir().expect("a temp dir");
        let path = directory.path().join("wallet.vault");
        let vault = Vault::new(
            path.clone(),
            wallet_id,
            Arc::<MemoryKeyStore>::clone(&store),
            Argon2Params::MINIMUM,
        );
        Self { _directory: directory, path, wallet_id: wallet_id.to_owned(), store, vault }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) const fn store(&self) -> &Arc<MemoryKeyStore> {
        &self.store
    }

    pub(crate) const fn vault(&self) -> &Vault {
        &self.vault
    }

    pub(crate) fn handle(&self, wallet_id: &str, kdf_params: Argon2Params) -> Vault {
        Vault::new(
            self.path.clone(),
            wallet_id,
            Arc::<MemoryKeyStore>::clone(&self.store),
            kdf_params,
        )
    }

    pub(crate) fn create(&self) -> Result<UnlockedVault, VaultError> {
        self.vault.create(&password(TEST_PASSWORD))
    }

    pub(crate) fn unlock(&self) -> Result<UnlockedVault, VaultError> {
        self.vault.unlock(&password(TEST_PASSWORD))
    }

    pub(crate) fn install(&self, bytes: &[u8]) {
        fs::write(&self.path, bytes).expect("the file is written");
    }

    pub(crate) fn read_file(&self) -> Vec<u8> {
        fs::read(&self.path).expect("the vault file exists")
    }

    pub(crate) fn forge(&self) -> Forge {
        let json = serde_json::from_slice(&self.read_file()).expect("the vault file is JSON");
        Forge { path: self.path.clone(), json }
    }

    pub(crate) fn master_key(&self) -> MasterKey {
        let stored = self.store.get(&self.wallet_id).expect("the store answers");
        stored.expect("the store holds the master key")
    }
}

#[derive(Debug)]
pub(crate) struct Forge {
    path: PathBuf,
    json: Value,
}

impl Forge {
    pub(crate) fn get(&self, pointer: &str) -> &Value {
        self.json.pointer(pointer).unwrap_or_else(|| panic!("the file has no {pointer}"))
    }

    pub(crate) fn string(&self, pointer: &str) -> &str {
        self.get(pointer).as_str().unwrap_or_else(|| panic!("{pointer} is not a string"))
    }

    pub(crate) fn set(&mut self, pointer: &str, value: Value) {
        *self.json.pointer_mut(pointer).unwrap_or_else(|| panic!("the file has no {pointer}")) =
            value;
    }

    pub(crate) fn flip_hex_byte(&mut self, pointer: &str, index: usize) {
        let mut bytes = hex::decode(self.string(pointer))
            .unwrap_or_else(|error| panic!("{pointer} is not hex: {error}"));
        bytes[index] ^= 0x01;
        self.set(pointer, Value::String(hex::encode(bytes)));
    }

    pub(crate) fn write(&self) {
        let bytes = serde_json::to_vec_pretty(&self.json).expect("a JSON value always serializes");
        fs::write(&self.path, bytes).expect("the file is written");
    }
}
