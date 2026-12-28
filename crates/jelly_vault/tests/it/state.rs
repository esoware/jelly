use std::fs;

use jelly_vault::test_util::password;
use jelly_vault::{BlobContent, BlobKind, EntryId, SecretBlob, UnlockedVault, VaultError};

use crate::common::{TEST_PASSWORD, TempVault, WALLET_ID, blob, filled, ids_of_kind, key, seed};

fn scan(byte: u8) -> SecretBlob {
    blob(BlobContent::MoneroScanState, byte, 8)
}

fn assert_holds(vault: &UnlockedVault, id: EntryId, byte: u8) {
    vault.read(id).expect("read").with_bytes(|bytes| assert_eq!(bytes, [byte; 8], "{id}"));
}

#[test]
fn bug_a_change_of_scan_state_leaves_the_seeds_file_alone() {
    let fixture = filled();
    let sealed = fixture.read_file();
    let mut vault = fixture.unlock().expect("unlock");
    let id = vault.insert(scan(1)).expect("insert");
    let other = vault.insert(scan(2)).expect("insert another");
    vault.replace(id, scan(3)).expect("replace");
    vault.remove(other).expect("remove");
    drop(vault);
    assert!(fixture.read_file() == sealed, "the vault was written again");

    let reopened = fixture.unlock().expect("unlock");
    assert_eq!(ids_of_kind(&reopened, BlobKind::MoneroScanState), [id]);
    assert_holds(&reopened, id, 3);
    let state = fixture.read_state();
    assert!(!state.windows(8).any(|window| window == [3; 8]), "in the clear");
}

#[test]
fn the_state_stays_readable_after_a_password_change_and_a_new_key() {
    let fixture = filled();
    let mut vault = fixture.unlock().expect("unlock");
    let id = vault.insert(scan(1)).expect("insert");
    let state = fixture.read_state();
    vault.insert(key()).expect("insert a key");
    vault.change_password(&password(TEST_PASSWORD), &password("another one")).expect("change");
    drop(vault);
    assert!(fixture.read_state() == state, "it isn't sealed by the password");
    let reopened = fixture.vault().unlock(&password("another one")).expect("unlock");
    assert_eq!(reopened.entry_count(), 4);
    assert_holds(&reopened, id, 1);
}

#[test]
fn a_state_file_that_does_not_open_costs_only_the_state() {
    let fixture = filled();
    let mut vault = fixture.unlock().expect("unlock");
    let id = vault.insert(scan(1)).expect("insert");
    drop(vault);
    let good = fixture.read_state();
    let elsewhere = filled();
    elsewhere.unlock().expect("unlock").insert(scan(1)).expect("insert");
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    let mut newer = good.clone();
    newer[8] += 1;
    for (case, bytes) in [
        ("one bit off", flipped),
        ("cut short", good[..20].to_vec()),
        ("another version", newer),
        ("of another wallet", elsewhere.read_state()),
    ] {
        fixture.install_state(&bytes);
        let mut vault = fixture.unlock().expect("the seed is still there");
        assert!(vault.read_first(BlobKind::SeedEntropy).is_some(), "{case}");
        assert!(matches!(vault.check_state(), Err(VaultError::Corrupt { .. })), "{case}");
        assert!(matches!(vault.insert(scan(2)), Err(VaultError::Corrupt { .. })), "{case}");
        vault.insert(key()).expect("the vault itself can be written");
        assert!(fixture.read_state() == bytes, "{case}: it was overwritten");
    }
    fixture.install_state(&good);
    let vault = fixture.unlock().expect("unlock");
    vault.check_state().expect("it opens again");
    assert_holds(&vault, id, 1);
}

#[test]
fn a_destroyed_vault_leaves_no_state_behind_and_a_new_one_takes_none_over() {
    let fixture = filled();
    fixture.unlock().expect("unlock").insert(scan(1)).expect("insert");
    let state = fixture.read_state();
    fixture.vault().destroy().expect("destroy");
    assert!(!fixture.state_path().exists());

    fixture.install_state(&state);
    fixture.vault().create(&password(TEST_PASSWORD), [seed()]).expect("create");
    let vault = fixture.unlock().expect("unlock");
    vault.check_state().expect("nothing is left of the other one");
    assert_eq!(vault.entry_count(), 1);
}

/// Earlier releases kept the state in the vault.
#[test]
fn the_state_moves_out_of_a_vault_that_holds_it() {
    let fixture = TempVault::new(WALLET_ID);
    fixture.vault().create(&password(TEST_PASSWORD), [seed(), scan(1), scan(2)]).expect("create");
    let before = fixture.read_file();
    assert!(!fixture.state_path().exists());

    let mut vault = fixture.unlock().expect("unlock");
    let [id, other] = ids_of_kind(&vault, BlobKind::MoneroScanState)[..] else {
        panic!("two entries went in")
    };
    let kept = vault.read(other).unwrap().with_bytes(|bytes| bytes[0]);
    vault.replace(id, scan(9)).expect("replace");
    drop(vault);
    let after = fixture.read_file();
    assert!(after.len() < before.len(), "the vault holds the seed alone");
    let mut moved = fixture.unlock().expect("unlock");
    assert_holds(&moved, id, 9);
    assert_holds(&moved, other, kept);
    moved.replace(id, scan(10)).expect("replace");
    drop(moved);
    assert!(fixture.read_file() == after, "only the first write moves it");

    // A crash before the vault was written again. The change was never confirmed.
    fixture.install(&before);
    let mut vault = fixture.unlock().expect("unlock");
    assert_eq!(vault.entry_count(), 3);
    assert_ne!(vault.read(id).unwrap().with_bytes(|bytes| bytes[0]), 10);
    vault.replace(id, scan(11)).expect("replace");
    drop(vault);
    assert_holds(&fixture.unlock().expect("unlock"), id, 11);
}

#[test]
fn a_damaged_state_is_set_aside_once_asked_and_never_over_an_earlier_one() {
    let fixture = filled();
    fixture.unlock().expect("unlock").insert(scan(1)).expect("insert");
    let good = fixture.read_state();
    let aside =
        |number: u32| fixture.path().with_file_name(format!("wallet.vault.state.damaged{number}"));
    for number in 1..=2 {
        let damaged = [&good[..20], &[u8::try_from(number).unwrap()]].concat();
        fixture.install_state(&damaged);
        let mut vault = fixture.unlock().expect("unlock");
        vault.set_state_aside().expect("the file is moved");
        vault.check_state().expect("it starts over");
        assert_eq!(fs::read(aside(number)).unwrap(), damaged);
        let id = vault.insert(scan(2)).expect("insert");
        drop(vault);
        assert_holds(&fixture.unlock().expect("unlock"), id, 2);
    }

    let newest = fixture.read_state();
    let mut vault = fixture.unlock().expect("unlock");
    vault.set_state_aside().expect("nothing is wrong with it");
    assert!(fixture.read_state() == newest && !aside(3).exists());

    fixture.install_state(b"damaged");
    let mut vault = fixture.unlock().expect("unlock");
    fixture.install_state(&newest);
    vault.set_state_aside().expect("it opens by now");
    assert_eq!(vault.entries_of_kind(BlobKind::MoneroScanState).count(), 1);
    assert!(fixture.read_state() == newest && !aside(3).exists());

    fixture.vault().destroy().expect("destroy");
    assert!(!aside(1).exists() && !aside(2).exists());
}
