use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use jelly_core::KeyKind;
use jelly_vault::{
    Argon2Params, BlobContent, BlobKind, EntryId, MasterKey, MasterKeyStore, Vault, VaultError,
    remove_leftovers,
    test_util::{FailingKeyStore, MemoryKeyStore, password},
};

use crate::common::{
    TEST_PASSWORD, TempVault, WALLET_ID, blob, filled, ids_of_kind, key, missing_entry_id, seed,
};

#[test]
fn the_full_entry_lifecycle_survives_a_lock_and_unlock() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    assert_eq!(vault.entry_count(), 0);
    assert_eq!(vault.kdf_params(), Argon2Params::MINIMUM);

    let seed_id = vault.insert(seed()).expect("insert seed");
    let key_id = vault.insert(key()).expect("insert key");
    let scan_id =
        vault.insert(blob(BlobContent::MoneroScanState, 0x33, 8)).expect("insert scan state");
    assert_eq!(vault.entry_count(), 3);
    assert_eq!(ids_of_kind(&vault, BlobKind::SeedEntropy), vec![seed_id]);
    assert!(ids_of_kind(&vault, BlobKind::SeedPassphrase).is_empty());

    vault
        .replace(scan_id, blob(BlobContent::MoneroScanState, 0x44, 9))
        .expect("replace scan state");
    vault.remove(key_id).expect("remove key");
    assert!(matches!(vault.read(key_id), Err(VaultError::EntryNotFound(_))));
    drop(vault);

    let reopened = fixture.unlock().expect("unlock");
    assert_eq!(reopened.entry_count(), 2);
    assert_eq!(ids_of_kind(&reopened, BlobKind::SeedEntropy), vec![seed_id]);
    assert_eq!(ids_of_kind(&reopened, BlobKind::MoneroScanState), vec![scan_id]);
    assert!(ids_of_kind(&reopened, BlobKind::PrivateKey).is_empty());
    reopened.read(seed_id).expect("read seed").with_bytes(|bytes| assert_eq!(bytes, &[0x11; 32]));
    reopened.read(scan_id).expect("read scan").with_bytes(|bytes| assert_eq!(bytes, &[0x44; 9]));
    assert!(matches!(reopened.read(key_id), Err(VaultError::EntryNotFound(_))));
}

#[test]
fn an_entry_replaced_with_what_it_holds_leaves_the_file_alone() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    let scan = || blob(BlobContent::MoneroScanState, 0x33, 8);
    let id = vault.insert(scan()).expect("insert scan state");
    // Each write seals under a new nonce, so even the same entries would change the file.
    let path = fixture.path().with_added_extension("state");
    let written = fs::read(&path).expect("read the scan state");
    vault.replace(id, scan()).expect("replace with the same");
    assert_eq!(fs::read(&path).expect("read the scan state"), written);
    vault.replace(id, blob(BlobContent::MoneroScanState, 0x34, 8)).expect("replace");
    assert_ne!(fs::read(&path).expect("read the scan state"), written);
}

/// Fails every write to the vault while `work` runs, on every platform.
fn without_a_writable_file<T>(fixture: &TempVault, work: impl FnOnce() -> T) -> T {
    let aside = fixture.path().with_extension("aside");
    fs::rename(fixture.path(), &aside).expect("move the vault aside");
    fs::create_dir(fixture.path()).expect("take its place");
    fs::write(fixture.path().join("blocker"), b"").expect("fill the directory");
    let outcome = work();
    fs::remove_dir_all(fixture.path()).expect("free its place");
    fs::rename(&aside, fixture.path()).expect("move the vault back");
    outcome
}

#[test]
fn a_failed_write_leaves_the_open_vault_and_its_password_as_they_were() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    let seed_id = vault.insert(seed()).expect("insert seed");
    let key_id = vault.insert(key()).expect("insert key");
    let new_password = password("a new one");

    without_a_writable_file(&fixture, || {
        assert!(matches!(vault.insert(key()), Err(VaultError::Io { .. })));
        let other = blob(BlobContent::SeedEntropy, 0x55, 32);
        assert!(matches!(vault.replace(seed_id, other), Err(VaultError::Io { .. })));
        assert!(matches!(vault.remove(key_id), Err(VaultError::Io { .. })));
        assert!(matches!(
            vault.change_password(&password(TEST_PASSWORD), &new_password),
            Err(VaultError::Io { .. })
        ));
    });

    assert_eq!(vault.entry_count(), 2);
    vault.read(seed_id).expect("read seed").with_bytes(|bytes| assert_eq!(bytes, &[0x11; 32]));
    vault.key_material(key_id).expect("the key is still there");
    vault.verify_password(&password(TEST_PASSWORD)).expect("the old password verifies");
    assert!(matches!(vault.verify_password(&new_password), Err(VaultError::WrongPassword)));

    let next_id = vault.insert(blob(BlobContent::SeedPassphrase, 0x33, 8)).expect("insert");
    drop(vault);
    let reopened = fixture.unlock().expect("the next write reopens under the old password");
    assert_eq!(reopened.entry_count(), 3);
    for id in [seed_id, key_id, next_id] {
        reopened.read(id).expect("every entry survives");
    }
}

#[test]
fn a_file_deleted_while_the_vault_is_open_is_written_back_whole() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.vault().create(&password(TEST_PASSWORD), [seed(), key()]).unwrap();
    fs::remove_file(fixture.path()).expect("delete the file");
    vault.insert(blob(BlobContent::SeedPassphrase, 0x33, 8)).expect("insert");
    drop(vault);

    let reopened = fixture.unlock().expect("unlock");
    for kind in [BlobKind::SeedEntropy, BlobKind::PrivateKey, BlobKind::SeedPassphrase] {
        assert_eq!(ids_of_kind(&reopened, kind).len(), 1, "{kind}");
    }
}

#[test]
fn bug_a_scan_never_rewrites_the_seeds_file_and_costs_no_seed_when_it_is_damaged() {
    let fixture = filled();
    let sealed = fixture.read_file();
    let mut vault = fixture.unlock().expect("unlock");
    let id = vault.insert(blob(BlobContent::MoneroScanState, 0x33, 8)).expect("insert");
    assert_eq!(fixture.read_file(), sealed);

    vault.change_password(&password(TEST_PASSWORD), &password("another one")).expect("change");
    let reopened = fixture.vault().unlock(&password("another one")).expect("unlock");
    reopened.read(id).expect("read scan").with_bytes(|bytes| assert_eq!(bytes, &[0x33; 8]));

    let path = fixture.path().with_added_extension("state");
    let whole = fs::read(&path).expect("the scan has a file");
    let elsewhere = filled();
    elsewhere.unlock().unwrap().insert(blob(BlobContent::MoneroScanState, 0x33, 8)).unwrap();
    let foreign = fs::read(elsewhere.path().with_added_extension("state")).unwrap();
    let newer = String::from_utf8(whole.clone()).unwrap();
    let newer = newer.replace("\"format_version\": 3", "\"format_version\": 4");
    assert_ne!(newer.as_bytes(), whole);
    for (case, damaged) in [
        ("no vault file", b"damaged".to_vec()),
        ("cut short", whole[..whole.len() / 2].to_vec()),
        ("another version", newer.into_bytes()),
        ("of another wallet", foreign),
    ] {
        fs::write(&path, damaged).expect("write");
        let reopened = fixture.vault().unlock(&password("another one")).expect(case);
        assert_eq!(reopened.entry_count(), 2, "{case}");
    }
}

#[test]
fn every_blob_content_survives_a_reopen() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    let entries: Vec<(EntryId, BlobContent)> = [
        BlobContent::SeedEntropy,
        BlobContent::SeedPassphrase,
        BlobContent::PassphraseVerifier,
        BlobContent::MoneroScanState,
    ]
    .into_iter()
    .chain(KeyKind::ALL.map(BlobContent::PrivateKey))
    .map(|content| (vault.insert(blob(content, 0x77, 32)).expect("insert"), content))
    .collect();
    drop(vault);

    let reopened = fixture.unlock().expect("unlock");
    for (id, content) in entries {
        assert_eq!(reopened.read(id).expect("read").content(), content);
    }
}

#[test]
fn only_a_private_key_entry_yields_key_material() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    let seed_id = vault.insert(seed()).expect("insert seed");
    let key_id = vault.insert(key()).expect("insert key");

    let material = vault.key_material(key_id).expect("key material");
    assert_eq!(material.kind(), KeyKind::Secp256k1);
    material.with_bytes(|bytes| assert_eq!(bytes, &[0x22; 32]));
    assert!(matches!(vault.key_material(seed_id), Err(VaultError::NotKeyMaterial(_))));
}

#[test]
fn an_id_the_vault_never_issued_is_not_found() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    vault.insert(seed()).expect("insert seed");
    vault.insert(key()).expect("insert key");

    assert!(matches!(vault.key_material(missing_entry_id()), Err(VaultError::EntryNotFound(_))));
    assert!(matches!(vault.replace(missing_entry_id(), seed()), Err(VaultError::EntryNotFound(_))));
    assert!(matches!(vault.remove(missing_entry_id()), Err(VaultError::EntryNotFound(_))));
}

#[test]
fn creating_over_an_existing_vault_is_refused() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.create().expect("create");
    assert!(matches!(fixture.create(), Err(VaultError::AlreadyExists(_))));
}

#[test]
fn concurrent_creations_preserve_the_winning_vault_and_master_key() {
    for is_same_path in [true, false] {
        let fixture = TempVault::new(WALLET_ID);
        let second_path = if is_same_path {
            fixture.path().to_path_buf()
        } else {
            fixture.path().with_file_name("second.vault")
        };
        let second = Vault::new(
            &second_path,
            WALLET_ID,
            Arc::<MemoryKeyStore>::clone(fixture.store()),
            Argon2Params::MINIMUM,
        );
        let ready = Barrier::new(3);
        let outcomes = thread::scope(|scope| {
            let first_creation = scope.spawn(|| {
                ready.wait();
                fixture.vault().create(&password("first password"), [])
            });
            let second_creation = scope.spawn(|| {
                ready.wait();
                second.create(&password("second password"), [])
            });
            ready.wait();
            (first_creation.join().unwrap(), second_creation.join().unwrap())
        });
        match outcomes {
            (Ok(winner), Err(VaultError::AlreadyExists(_) | VaultError::KeychainOccupied)) => {
                drop(winner);
                fixture.vault().unlock(&password("first password")).unwrap();
                if !is_same_path {
                    assert!(!second_path.exists());
                }
            }
            (Err(VaultError::AlreadyExists(_) | VaultError::KeychainOccupied), Ok(winner)) => {
                drop(winner);
                second.unlock(&password("second password")).unwrap();
                if !is_same_path {
                    assert!(!fixture.path().exists());
                }
            }
            outcomes => panic!("exactly one creation must win: {outcomes:?}"),
        }
    }
}

#[derive(Debug)]
struct AppearingFileStore {
    store: MemoryKeyStore,
    path: PathBuf,
}

impl MasterKeyStore for AppearingFileStore {
    fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        fs::write(&self.path, b"an independently appearing file")
            .map_err(|source| VaultError::Io { path: self.path.clone(), source })?;
        self.store.get(wallet_id)
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        self.store.put(wallet_id, key)
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        self.store.delete(wallet_id)
    }
}

#[test]
fn a_file_that_appears_mid_create_is_kept_and_no_master_key_stored() {
    let fixture = TempVault::new(WALLET_ID);
    let store = Arc::new(AppearingFileStore {
        store: MemoryKeyStore::new(),
        path: fixture.path().to_path_buf(),
    });
    let vault = Vault::new(
        fixture.path(),
        WALLET_ID,
        Arc::<AppearingFileStore>::clone(&store),
        Argon2Params::MINIMUM,
    );
    assert!(matches!(
        vault.create(&password(TEST_PASSWORD), []),
        Err(VaultError::AlreadyExists(_))
    ));
    assert_eq!(fs::read(fixture.path()).unwrap(), b"an independently appearing file");
    assert!(!store.store.contains(WALLET_ID));
}

#[derive(Debug)]
struct RefusingKeyStore {
    store: MemoryKeyStore,
    should_store_anyway: bool,
}

impl MasterKeyStore for RefusingKeyStore {
    fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        self.store.get(wallet_id)
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        if self.should_store_anyway {
            self.store.put(wallet_id, key)?;
        }
        Err(VaultError::KeychainUnavailable)
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        self.store.delete(wallet_id)
    }
}

#[test]
fn a_create_whose_master_key_was_not_stored_leaves_nothing_behind() {
    for should_store_anyway in [false, true] {
        let fixture = TempVault::new(WALLET_ID);
        let store =
            Arc::new(RefusingKeyStore { store: MemoryKeyStore::new(), should_store_anyway });
        let vault = Vault::new(
            fixture.path(),
            WALLET_ID,
            Arc::<RefusingKeyStore>::clone(&store),
            Argon2Params::MINIMUM,
        );
        let refused = vault.create(&password(TEST_PASSWORD), [seed()]);
        assert!(matches!(refused, Err(VaultError::KeychainUnavailable)), "{refused:?}");
        assert!(!fixture.path().exists());
        assert!(store.store.is_empty());
    }
}

#[test]
fn unlock_tells_a_missing_file_from_a_missing_master_key() {
    let fixture = TempVault::new(WALLET_ID);
    assert!(matches!(fixture.unlock(), Err(VaultError::FileNotFound(_))));

    fixture.create().expect("create");
    assert!(fixture.path().exists());
    fixture.unlock().expect("both factors are present");

    fixture.store().delete(WALLET_ID).expect("delete the master key");
    assert!(matches!(fixture.unlock(), Err(VaultError::KeychainMissing)));
}

#[test]
fn a_wrong_password_is_reported_as_such_and_costs_nothing_else() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.create().expect("create");
    let before = fixture.read_file();

    for _ in 0..4 {
        assert!(matches!(
            fixture.vault().unlock(&password("something else entirely")),
            Err(VaultError::WrongPassword)
        ));
    }
    assert_eq!(fixture.read_file(), before, "a failed unlock writes nothing");
    fixture.unlock().expect("unlock right away");
}

#[test]
fn a_keychain_failure_is_not_a_missing_master_key() {
    let fixture = TempVault::new(WALLET_ID);
    let vault =
        Vault::new(fixture.path(), WALLET_ID, Arc::new(FailingKeyStore), Argon2Params::MINIMUM);
    assert!(matches!(vault.is_claimed(), Err(VaultError::Keychain(_))));
    assert!(matches!(vault.create(&password(TEST_PASSWORD), []), Err(VaultError::Keychain(_))));
    assert!(!fixture.path().exists(), "a failed create must not leave a file behind");

    fixture.create().expect("create");
    assert!(matches!(vault.unlock(&password(TEST_PASSWORD)), Err(VaultError::Keychain(_))));
}

#[test]
fn creating_a_vault_never_overwrites_an_existing_master_key() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    let seed_id = vault.insert(seed()).expect("insert");
    drop(vault);

    let moved = fixture.path().with_file_name("moved-aside.vault");
    fs::rename(fixture.path(), &moved).expect("move the vault aside");
    let second = fixture.vault().create(&password("a second wallet"), []);
    assert!(matches!(second, Err(VaultError::KeychainOccupied)), "{second:?}");

    let original = Vault::new(
        moved,
        WALLET_ID,
        Arc::<MemoryKeyStore>::clone(fixture.store()),
        Argon2Params::MINIMUM,
    );
    original
        .unlock(&password(TEST_PASSWORD))
        .expect("the moved vault lost its master key to a later create")
        .read(seed_id)
        .expect("read")
        .with_bytes(|bytes| assert_eq!(bytes, &[0x11; 32]));
}

#[derive(Debug)]
struct UnreadableKeyStore(MemoryKeyStore);

impl MasterKeyStore for UnreadableKeyStore {
    fn get(&self, _wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        Err(VaultError::KeychainMalformed)
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        self.0.put(wallet_id, key)
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        self.0.delete(wallet_id)
    }
}

#[test]
fn creating_a_vault_never_overwrites_a_master_key_it_cannot_read() {
    let fixture = TempVault::new(WALLET_ID);
    let store = Arc::new(UnreadableKeyStore(MemoryKeyStore::with_key(WALLET_ID, [0x5a; 32])));
    let vault = Vault::new(
        fixture.path(),
        WALLET_ID,
        Arc::<UnreadableKeyStore>::clone(&store),
        Argon2Params::MINIMUM,
    );

    let created = vault.create(&password(TEST_PASSWORD), []);
    assert!(matches!(created, Err(VaultError::KeychainMalformed)), "{created:?}");
    assert_eq!(store.0.key_bytes(WALLET_ID), Some([0x5a; 32]), "the stored key was replaced");
    assert!(!fixture.path().exists(), "a refused create must not leave a file behind");
}

#[test]
fn changing_the_password_rewrites_every_derived_value() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    let seed_id = vault.insert(seed()).expect("insert");
    let before = fixture.forge();

    let new_password = password("a completely different phrase");
    assert!(matches!(
        vault.change_password(&password("not the current one"), &new_password),
        Err(VaultError::WrongPassword)
    ));
    vault.change_password(&password(TEST_PASSWORD), &new_password).expect("change password");
    drop(vault);

    let after = fixture.forge();
    for field in
        ["/kdf/salt", "/hkdf/salt", "/aead/nonce", "/commitment", "/ciphertext", "/header_tag"]
    {
        assert_ne!(before.string(field), after.string(field), "{field} must be fresh");
    }

    assert!(matches!(fixture.unlock(), Err(VaultError::WrongPassword)));
    let reopened = fixture.vault().unlock(&new_password).expect("unlock under the new password");
    reopened.read(seed_id).expect("read").with_bytes(|bytes| assert_eq!(bytes, &[0x11; 32]));
}

#[test]
fn any_password_creates_and_rotates() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.vault().create(&password("J"), []).expect("create with a 1-char password");
    assert!(fixture.path().exists());

    let mut vault = fixture.vault().unlock(&password("J")).expect("unlock");
    vault.change_password(&password("J"), &password("")).expect("rotate to an empty password");
    drop(vault);
    fixture.vault().unlock(&password("")).expect("unlock under the empty password");
}

/// NIST SP 800-63B-4 section 3.1.1.2 and RFC 8265 section 4.2.2 normalize passwords to NFC.
#[test]
fn bug_a_password_opens_the_vault_in_composed_and_decomposed_form() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.vault().create(&password("caf\u{e9}"), []).expect("create with a composed password");

    let opened = fixture.vault().unlock(&password("cafe\u{301}"));
    assert!(opened.is_ok(), "the same password in decomposed form must open it: {opened:?}");
}

#[test]
fn an_export_checks_the_password_before_it_looks_up_the_entry() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.create().expect("create");
    assert!(matches!(
        vault.export(&password(TEST_PASSWORD), BlobKind::SeedEntropy),
        Err(VaultError::NoEntryOfKind(BlobKind::SeedEntropy))
    ));
    vault.insert(seed()).expect("insert");

    vault.verify_password(&password(TEST_PASSWORD)).expect("the session password verifies");
    assert!(matches!(
        vault.verify_password(&password("not the password")),
        Err(VaultError::WrongPassword)
    ));
    // The password check precedes the lookup, so a wrong one can't probe what the vault holds.
    assert!(matches!(
        vault.export(&password("not the password"), BlobKind::SeedPassphrase),
        Err(VaultError::WrongPassword)
    ));
    vault
        .export(&password(TEST_PASSWORD), BlobKind::SeedEntropy)
        .expect("export")
        .with_bytes(|bytes| assert_eq!(bytes, &[0x11; 32]));
}

#[test]
fn destroying_the_vault_removes_the_file_and_the_master_key() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.create().expect("create");
    assert!(fixture.store().contains(WALLET_ID));

    fixture.vault().destroy().expect("destroy");
    assert!(!fixture.path().exists());
    assert!(!fixture.store().contains(WALLET_ID));
    fixture.vault().destroy().expect("destroy again");
}

#[test]
fn only_a_file_sealed_under_its_master_key_authorizes_destruction() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.create().expect("create");
    fixture.vault().authorize_destruction().expect("the file and its key are enough");

    let master = fixture.store().get(WALLET_ID).expect("the store answers").expect("a master key");
    fixture.store().put(WALLET_ID, &MasterKey::from_bytes([0xab; 32])).expect("swap the key");
    assert!(matches!(fixture.vault().authorize_destruction(), Err(VaultError::Corrupt { .. })));
    fixture.store().put(WALLET_ID, &master).expect("restore the key");

    let moved = fixture.path().with_extension("moved");
    fs::rename(fixture.path(), &moved).expect("move the file aside");
    assert!(matches!(fixture.vault().authorize_destruction(), Err(VaultError::FileNotFound(_))));
    assert!(fixture.store().contains(WALLET_ID));
}

#[test]
fn bug_a_vault_whose_master_key_is_gone_can_still_be_deleted() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.create().expect("create");
    fixture.store().delete(WALLET_ID).expect("lose the master key");

    let authorized = fixture.vault().authorize_destruction();
    assert!(authorized.is_ok(), "a lost master key must not block deletion: {authorized:?}");
}

#[test]
fn changing_the_password_never_weakens_the_file() {
    let strong = Argon2Params::new(Argon2Params::MINIMUM.m_cost_kib() * 2, 3, 1);
    let fixture = TempVault::new(WALLET_ID);
    fixture.handle(WALLET_ID, strong).create(&password(TEST_PASSWORD), []).expect("create");

    // The fixture's own handle asks for the weaker floor.
    let mut vault = fixture.unlock().expect("unlock");
    assert_eq!(vault.kdf_params(), strong);
    vault.change_password(&password(TEST_PASSWORD), &password("a new one")).expect("rotate");
    assert_eq!(vault.kdf_params(), strong);
    drop(vault);

    let reopened = fixture.vault().unlock(&password("a new one")).expect("reopen");
    assert_eq!(reopened.kdf_params(), strong);
}

#[test]
fn a_destroyed_vault_leaves_no_state_behind_and_a_new_one_takes_none_over() {
    let fixture = filled();
    fixture.unlock().expect("unlock").insert(blob(BlobContent::MoneroScanState, 1, 8)).unwrap();
    let path = fixture.path().with_added_extension("state");
    let state = fs::read(&path).expect("the scan state has a file");
    fixture.vault().destroy().expect("destroy");
    assert!(!path.exists());

    fs::write(&path, state).expect("write");
    fixture.vault().create(&password(TEST_PASSWORD), [seed()]).expect("create");
    assert_eq!(fixture.unlock().expect("unlock").entry_count(), 1);
}

/// A power cut takes back the rename after a new key, so only the staged file holds it.
#[test]
fn bug_a_leftover_goes_only_once_the_vault_holds_every_key_in_it() {
    let fixture = filled();
    let before = fixture.read_file();
    let other = blob(BlobContent::PrivateKey(KeyKind::Secp256k1), 0x44, 32);
    let id = fixture.unlock().unwrap().insert(other).unwrap();
    let whole = fixture.read_file();
    fixture.install(&before);
    let directory = fixture.path().parent().unwrap();
    let [leftover, cut] = ["whole", "cut"].map(|name| directory.join(format!(".jelly-{name}.tmp")));
    fs::write(&leftover, &whole).unwrap();
    fs::write(&cut, &whole[..whole.len() / 2]).unwrap();
    let start = || {
        remove_leftovers(directory);
        fixture.unlock().unwrap()
    };

    let mut vault = start();
    assert!(!cut.exists(), "half a file holds no key");
    vault.insert(key()).unwrap();
    assert!(vault.read(id).is_err(), "the vault lacks it");
    drop(vault);
    drop(start());
    assert!(leftover.exists(), "the only copy of a key was deleted");

    fixture.install(&whole);
    drop(start());
    assert!(!leftover.exists(), "the vault has all that it held");
}

#[test]
fn a_destroyed_vault_leaves_only_the_leftovers_of_other_wallets() {
    let fixture = filled();
    let other = TempVault::new("other-wallet");
    other.create().unwrap();
    let directory = fixture.path().parent().unwrap();
    let [own, foreign] =
        ["own", "foreign"].map(|name| directory.join(format!(".jelly-{name}.tmp")));
    fs::write(&own, fixture.read_file()).unwrap();
    fs::write(&foreign, other.read_file()).unwrap();
    fixture.vault().destroy().unwrap();
    assert!(!own.exists(), "it holds the keys of the deleted wallet");
    assert!(foreign.exists());
}
