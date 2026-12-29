//! Every other test writes and reads with the same code, so only this fixture catches format
//! drift. Rerun `regenerate_golden` only after a deliberate format change, never to make
//! drift go away.
//!
//! Written at [`Argon2Params::MINIMUM`] for speed. `src/kdf.rs` pins the shipped baseline.

use std::fs;
use std::path::PathBuf;

use jelly_core::KeyKind;
use jelly_vault::{Argon2Params, BlobContent, BlobKind, UnlockedVault, test_util::password};

use crate::common::{TempVault, blob};

/// Test material that protects nothing.
const WALLET_ID: &str = "jelly-golden-wallet";
const PASSWORD: &str = "correct horse battery staple";

/// Sealed `v3-decomposed.vault` before passwords were normalized, so it can't be recorded again.
const DECOMPOSED_PASSWORD: &str = "cafe\u{301}";

/// Ids are random at write time, so entries are looked up by kind.
const CONTENTS: [(BlobKind, BlobContent, u8, usize); 5] = [
    (BlobKind::SeedEntropy, BlobContent::SeedEntropy, 0x11, 32),
    (BlobKind::PrivateKey, BlobContent::PrivateKey(KeyKind::Secp256k1), 0x22, 32),
    (BlobKind::MoneroScanState, BlobContent::MoneroScanState, 0x33, 8),
    (BlobKind::SeedPassphrase, BlobContent::SeedPassphrase, 0x44, 7),
    (BlobKind::PassphraseVerifier, BlobContent::PassphraseVerifier, 0x55, 32),
];

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)
}

fn read_golden(name: &str) -> Vec<u8> {
    let path = golden(name);
    fs::read(&path).unwrap_or_else(|error| {
        panic!("read {}: {error}; record one with regenerate_golden", path.display())
    })
}

fn master_key(name: &str) -> [u8; 32] {
    let text = String::from_utf8(read_golden(name)).expect("the key file is text");
    let bytes = hex::decode(text.trim()).expect("the key file is hex");
    <[u8; 32]>::try_from(bytes.as_slice()).expect("the key file holds 32 bytes")
}

fn staged() -> TempVault {
    let fixture = TempVault::with_master_key(WALLET_ID, master_key("v3.master-key"));
    fixture.install(&read_golden("v3.vault"));
    fixture
}

#[test]
#[ignore = "records a new fixture; run with --ignored after a deliberate format change"]
fn regenerate_golden() {
    let fixture = TempVault::new(WALLET_ID);
    let mut vault = fixture.vault().create(&password(PASSWORD), []).expect("create");
    for (_, content, byte, length) in CONTENTS {
        vault.insert(blob(content, byte, length)).expect("insert");
    }
    drop(vault);

    let key = fixture.store().key_bytes(WALLET_ID).expect("the store holds the master key");
    fs::write(golden("v3.vault"), fixture.read_file()).expect("write the fixture");
    fs::write(golden("v3.master-key"), hex::encode(key)).expect("write the master key");
}

fn assert_holds_contents(unlocked: &UnlockedVault) {
    assert_eq!(unlocked.entry_count(), CONTENTS.len(), "every entry and no other");
    for (kind, content, byte, length) in CONTENTS {
        let blob = unlocked.read_first(kind).unwrap_or_else(|| panic!("no {kind} entry"));
        assert_eq!(blob.content(), content, "{kind}");
        blob.with_bytes(|bytes| assert_eq!(bytes, vec![byte; length], "{kind}"));
    }
}

#[test]
fn the_committed_vault_still_opens_and_holds_what_it_held() {
    let fixture = staged();
    let unlocked =
        fixture.vault().unlock(&password(PASSWORD)).expect("the golden vault still opens");

    assert_eq!(unlocked.kdf_params(), Argon2Params::MINIMUM);
    assert_holds_contents(&unlocked);
}

/// What release 0.5.0 wrote, once a later one has written both files again.
#[test]
fn the_committed_vault_gives_up_its_state_and_nothing_else() {
    let fixture = staged();
    let mut unlocked = fixture.vault().unlock(&password(PASSWORD)).expect("unlock");
    let (id, _) = unlocked.entries_of_kind(BlobKind::MoneroScanState).next().expect("the state");
    unlocked.replace(id, blob(BlobContent::MoneroScanState, 0x34, 8)).expect("replace");
    unlocked.replace(id, blob(BlobContent::MoneroScanState, 0x33, 8)).expect("and back");
    let added = unlocked.insert(blob(BlobContent::SeedPassphrase, 0x44, 8)).expect("insert");
    unlocked.remove(added).expect("and back");
    drop(unlocked);
    assert_holds_contents(&fixture.vault().unlock(&password(PASSWORD)).expect("reopen"));

    fs::remove_file(fixture.path().with_added_extension("state")).expect("the state has a file");
    let alone = fixture.vault().unlock(&password(PASSWORD)).expect("the vault opens alone");
    assert_eq!(alone.entry_count(), CONTENTS.len() - 1);
}

#[test]
fn the_committed_vault_can_be_rewritten_and_reopened() {
    let fixture = staged();
    let before = fixture.read_file();

    let mut unlocked = fixture.vault().unlock(&password(PASSWORD)).expect("unlock");
    let added = unlocked
        .insert(blob(BlobContent::PrivateKey(KeyKind::MoneroSpend), 0x66, 32))
        .expect("insert");
    drop(unlocked);
    assert_ne!(fixture.read_file(), before);

    let reopened = fixture.vault().unlock(&password(PASSWORD)).expect("reopen");
    assert_eq!(reopened.entry_count(), CONTENTS.len() + 1);
    reopened.read(added).expect("read").with_bytes(|bytes| assert_eq!(bytes, vec![0x66; 32]));
}

/// 0.5.0 kept the scan in the vault file.
#[test]
fn bug_a_removed_scan_does_not_come_back_from_the_vault_file() {
    let fixture = staged();
    let mut unlocked = fixture.vault().unlock(&password(PASSWORD)).expect("unlock");
    let (scan, _) = unlocked.entries_of_kind(BlobKind::MoneroScanState).next().expect("a scan");
    unlocked.remove(scan).expect("remove");
    let reopened = fixture.vault().unlock(&password(PASSWORD)).expect("reopen");
    assert!(reopened.read_first(BlobKind::MoneroScanState).is_none());
}

#[test]
fn a_vault_sealed_under_a_decomposed_password_opens_with_the_bytes_that_sealed_it() {
    let fixture = TempVault::with_master_key(WALLET_ID, master_key("v3-decomposed.master-key"));
    fixture.install(&read_golden("v3-decomposed.vault"));

    let unlocked = fixture
        .vault()
        .unlock(&password(DECOMPOSED_PASSWORD))
        .expect("the password that sealed the vault still opens it, byte for byte");
    let blob = unlocked.read_first(BlobKind::SeedEntropy).expect("the seed entropy entry");
    blob.with_bytes(|bytes| assert_eq!(bytes, vec![0x11; 32]));
}

#[test]
fn a_vault_sealed_under_a_decomposed_password_opens_in_composed_form_too() {
    let fixture = TempVault::with_master_key(WALLET_ID, master_key("v3-decomposed.master-key"));
    fixture.install(&read_golden("v3-decomposed.vault"));

    let mut unlocked = fixture.vault().unlock(&password("caf\u{e9}")).expect("unlock");
    unlocked.change_password(&password("caf\u{e9}"), &password("next")).expect("rotate");
}
