use std::collections::BTreeSet;
use std::fs;
use std::mem::take;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use jelly_core::{
    ChainId, CoreError, CursorBytes, CursorScope, KeySource, PassphrasePolicy, PhraseLength,
    ReservationSlot, ScanStream, SecretText, WalletColor, WalletEvent,
};
use jelly_engine::{
    EngineDeps, LockReason, LockState, PassphraseInput, StartupError, WalletEngine, WalletRecord,
    test_util,
};
use jelly_vault::{
    Argon2Params, BlobKind, MasterKey, MasterKeyStore, Vault, VaultError,
    test_util::{MemoryKeyStore, password},
};
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::{
    OTHER_PASSWORD, PASSWORD, harness, harness_in, harness_with_keystore, prompt, record, secret,
    stored,
};

#[tokio::test]
async fn a_new_seed_wallet_opens_and_reopens() {
    let harness = harness().await;
    let created = harness.seed_wallet("first").await;
    assert_eq!(created.phrase.split_whitespace().count(), 12);
    assert_eq!(created.wallet.color, WalletColor::default());
    assert!(harness.engine.lock_state_now().is_unlocked());

    assert_eq!(harness.engine.list_wallets().await.unwrap().len(), 1);

    harness.engine.lock_wallet().await;
    assert_eq!(
        harness.engine.lock_state_now(),
        LockState::Locked { reason: LockReason::Requested }
    );

    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    assert_eq!(
        harness.engine.lock_state_now(),
        LockState::Unlocked { wallet_id: created.wallet.id, wallet_name: "first".to_owned() }
    );
}

#[tokio::test]
async fn a_new_wallet_counts_as_backed_up_once_its_phrase_is_confirmed_or_exported() {
    let harness = harness().await;
    let engine = &harness.engine;
    let is_backed_up = async |wallet_id: i64| {
        let wallets = engine.list_wallets().await.unwrap();
        wallets.iter().find(|wallet| wallet.id == wallet_id).unwrap().is_backed_up
    };
    let confirmed = harness.seed_wallet("confirmed").await.wallet;
    assert!(!confirmed.is_backed_up);
    engine.finish_backup().await.unwrap();
    assert!(is_backed_up(confirmed.id).await);

    let exported = harness.seed_wallet("exported").await;
    engine.export_seed_phrase(secret(OTHER_PASSWORD)).await.unwrap_err();
    engine.export_seed_passphrase(secret(PASSWORD)).await.unwrap_err();
    assert!(!is_backed_up(exported.wallet.id).await);
    engine.export_seed_phrase(secret(PASSWORD)).await.unwrap();
    assert!(is_backed_up(exported.wallet.id).await);

    let hex = harness.seed_wallet("hex").await.wallet;
    engine.export_seed_entropy_hex(secret(PASSWORD)).await.unwrap();
    assert!(is_backed_up(hex.id).await);

    let (name, color) = ("restored", WalletColor::default());
    let phrase = SecretText::new(exported.phrase.to_string());
    let restored = engine.import_seed_wallet(
        name,
        color,
        secret(PASSWORD),
        phrase,
        PassphraseInput::None,
        None,
    );
    assert!(restored.await.unwrap().is_backed_up);
}

#[tokio::test]
async fn bug_a_crash_during_creation_never_leaves_a_seed_without_its_verifier() {
    let harness = harness().await;
    let path = test_util::vault_path(harness.scratch.path(), 1);
    let first_saved = {
        let path = path.clone();
        thread::spawn(move || {
            loop {
                if let Ok(bytes) = fs::read(&path) {
                    return bytes;
                }
                thread::yield_now();
            }
        })
    };
    let created = harness.seed_wallet_with("new", stored("eleven marmots")).await;
    assert_eq!(created.wallet.id, 1);

    fs::write(&path, first_saved.join().unwrap()).unwrap();
    let vault = Vault::new(
        path,
        "1",
        Arc::<MemoryKeyStore>::clone(&harness.keystore),
        Argon2Params::MINIMUM,
    )
    .unlock(&password(PASSWORD))
    .unwrap();
    for kind in [BlobKind::SeedEntropy, BlobKind::SeedPassphrase, BlobKind::PassphraseVerifier] {
        assert!(vault.read_first(kind).is_some(), "the first file on disk holds no {kind}");
    }
}

#[tokio::test]
async fn wallet_colors_survive_every_creation_flow_an_edit_and_restart() {
    let harness = harness().await;
    let seed_color = WalletColor::parse("#a855f7").unwrap();
    let restored_color = WalletColor::parse("#ff0000").unwrap();
    let edited_color = WalletColor::parse("#22c55e").unwrap();
    let seed = harness
        .engine
        .create_seed_wallet(
            "seed",
            seed_color.clone(),
            secret(PASSWORD),
            PhraseLength::Twelve,
            PassphraseInput::None,
            None,
        )
        .await
        .unwrap();
    let restored = harness
        .engine
        .import_seed_wallet(
            "restored",
            restored_color.clone(),
            secret(PASSWORD),
            SecretText::new(seed.phrase.to_string()),
            PassphraseInput::None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(seed.wallet.color, seed_color);
    assert_eq!(restored.color, restored_color);
    harness.engine.update_wallet(restored.id, "edited", edited_color.clone()).await.unwrap();
    let edited = WalletRecord { name: "edited".to_owned(), color: edited_color, ..restored };

    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    let harness = harness_in(test_util::config(), scratch, keystore).await;
    assert_eq!(harness.engine.list_wallets().await.unwrap(), vec![seed.wallet, edited.clone()]);
    harness.engine.unlock_wallet(edited.id, secret(PASSWORD), None).await.unwrap();
}

#[tokio::test]
async fn debug_of_a_created_wallet_leaves_out_its_phrase() {
    let harness = harness().await;
    let created = harness.seed_wallet("printed").await;
    let rendered = format!("{created:?}");
    let words: Vec<&str> = created.phrase.split_whitespace().collect();
    assert!(!rendered.contains(&words.join(" ")), "the seed phrase reached a debug rendering");
}

#[tokio::test]
async fn a_wrong_password_does_not_open_a_wallet() {
    let harness = harness().await;
    let created = harness.seed_wallet("first").await;
    harness.engine.lock_wallet().await;

    let refused =
        harness.engine.unlock_wallet(created.wallet.id, secret(OTHER_PASSWORD), None).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    assert!(!harness.engine.lock_state_now().is_unlocked());
}

#[tokio::test]
async fn a_one_character_password_is_accepted() {
    let harness = harness().await;
    let created = harness
        .engine
        .create_seed_wallet(
            "tiny",
            WalletColor::default(),
            secret("J"),
            PhraseLength::Twelve,
            PassphraseInput::None,
            None,
        )
        .await
        .unwrap();
    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(created.wallet.id, secret("J"), None).await.unwrap();
    assert!(harness.engine.lock_state_now().is_unlocked());
}

#[tokio::test]
async fn an_imported_phrase_reproduces_the_same_wallet() {
    let harness = harness().await;
    let created = harness.seed_wallet("source").await;
    let phrase = created.phrase.to_string();
    let first = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    harness.engine.lock_wallet().await;

    let imported = harness
        .engine
        .import_seed_wallet(
            "copy",
            WalletColor::default(),
            secret(PASSWORD),
            SecretText::new(phrase),
            PassphraseInput::None,
            None,
        )
        .await
        .unwrap();
    let second = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    assert_ne!(imported.id, created.wallet.id);
    assert_eq!(first.address, second.address);
}

#[tokio::test]
async fn editing_the_open_wallet_updates_the_lock_state() {
    let harness = harness().await;
    let created = harness.seed_wallet("before").await;
    harness.engine.update_wallet(created.wallet.id, "after", created.wallet.color).await.unwrap();
    assert_eq!(
        harness.engine.lock_state_now(),
        LockState::Unlocked { wallet_id: created.wallet.id, wallet_name: "after".to_owned() }
    );
}

#[tokio::test]
async fn editing_only_the_color_announces_no_lock_change() {
    let harness = harness().await;
    let created = harness.seed_wallet("open").await;
    let states = harness.engine.lock_state();
    let color = WalletColor::parse("#22c55e").unwrap();
    harness.engine.update_wallet(created.wallet.id, "open", color).await.unwrap();
    assert!(!states.has_changed().unwrap());
}

#[tokio::test]
async fn editing_another_wallet_leaves_the_open_one_alone() {
    let harness = harness().await;
    let other = harness.seed_wallet("other").await;
    harness.engine.lock_wallet().await;
    let open = harness.seed_wallet("open").await;

    harness.engine.update_wallet(other.wallet.id, "renamed", other.wallet.color).await.unwrap();
    assert_eq!(
        harness.engine.lock_state_now(),
        LockState::Unlocked { wallet_id: open.wallet.id, wallet_name: "open".to_owned() }
    );
}

#[tokio::test]
async fn a_wallet_name_is_trimmed_and_never_blank() {
    let harness = harness().await;
    let refused = harness
        .engine
        .create_seed_wallet(
            "  ",
            WalletColor::default(),
            secret(PASSWORD),
            PhraseLength::Twelve,
            PassphraseInput::None,
            None,
        )
        .await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail }) if detail == "Name the wallet."),
        "{refused:?}"
    );

    let created = harness.seed_wallet(" padded ").await;
    assert_eq!(created.wallet.name, "padded");
    let refused =
        harness.engine.update_wallet(created.wallet.id, " ", WalletColor::default()).await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail }) if detail == "Name the wallet."),
        "{refused:?}"
    );
    assert_eq!(harness.engine.list_wallets().await.unwrap(), vec![created.wallet]);
}

#[tokio::test]
async fn white_space_inside_a_wallet_name_is_one_space() {
    let harness = harness().await;
    let created = harness.seed_wallet("cold  storage\u{a0}box").await;
    assert_eq!(created.wallet.name, "cold storage box");

    let id = created.wallet.id;
    harness.engine.update_wallet(id, "a \t b", WalletColor::default()).await.unwrap();
    harness.engine.delete_wallet(id, "a b").await.unwrap();
}

#[tokio::test]
async fn deleting_the_open_wallet_needs_its_name_and_locks_it() {
    let harness = harness().await;
    let created = harness.seed_wallet("doomed").await;
    let id = created.wallet.id;

    let refused = harness.engine.delete_wallet(id, "wrong").await;
    assert!(matches!(refused, Err(CoreError::ConfirmationRequired { .. })), "{refused:?}");
    assert!(harness.engine.lock_state_now().is_unlocked());

    harness.engine.delete_wallet(id, "doomed").await.unwrap();
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    assert!(!harness.engine.lock_state_now().is_unlocked());
    assert!(!test_util::vault_path(harness.scratch.path(), id).exists());
    assert!(!harness.keystore.contains(&id.to_string()));
}

#[tokio::test]
async fn a_closed_wallet_is_deleted_without_touching_the_session() {
    let harness = harness().await;
    let doomed = harness.seed_wallet("doomed").await;
    harness.engine.lock_wallet().await;
    let open = harness.seed_wallet("open").await;

    harness.engine.delete_wallet(doomed.wallet.id, "doomed").await.unwrap();
    assert!(!harness.keystore.contains(&doomed.wallet.id.to_string()));
    assert_eq!(harness.engine.list_wallets().await.unwrap().len(), 1);
    assert_eq!(
        harness.engine.lock_state_now(),
        LockState::Unlocked { wallet_id: open.wallet.id, wallet_name: "open".to_owned() }
    );
}

#[tokio::test]
async fn rotating_the_password_retires_the_old_one() {
    let harness = harness().await;
    let created = harness.seed_wallet("rotating").await;
    harness.engine.change_password(secret(PASSWORD), secret(OTHER_PASSWORD)).await.unwrap();
    harness.engine.lock_wallet().await;

    let refused = harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    harness.engine.unlock_wallet(created.wallet.id, secret(OTHER_PASSWORD), None).await.unwrap();
}

#[tokio::test]
async fn session_operations_refuse_a_locked_engine() {
    let harness = harness().await;
    assert!(matches!(harness.engine.list_addresses(None).await, Err(CoreError::Locked)));
    assert!(matches!(harness.engine.list_enabled_chains().await, Err(CoreError::Locked)));
    assert!(matches!(harness.engine.list_balances().await, Err(CoreError::Locked)));
    assert!(matches!(test_util::list_pending_txs(&harness.engine).await, Err(CoreError::Locked)));
    assert!(matches!(harness.engine.sync_now(None).await, Err(CoreError::Locked)));
    assert!(matches!(harness.engine.touch_session().await, Err(CoreError::Locked)));
}

#[tokio::test]
async fn a_wallet_whose_vault_fails_leaves_nothing_behind() {
    let harness = harness().await;
    // A directory where the vault file belongs is refused as a vault that already exists.
    let vault = test_util::vault_path(harness.scratch.path(), 1);
    fs::create_dir_all(&vault).unwrap();

    let refused = harness
        .engine
        .create_seed_wallet(
            "doomed",
            WalletColor::default(),
            secret(PASSWORD),
            PhraseLength::Twelve,
            PassphraseInput::None,
            None,
        )
        .await;
    assert!(
        matches!(refused, Err(CoreError::AlreadyExists { entity: "vault" })),
        "creating a wallet over a directory must fail: {refused:?}"
    );
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    assert!(!harness.engine.lock_state_now().is_unlocked());
}

#[tokio::test]
async fn a_wallet_id_a_leftover_vault_file_still_holds_is_stepped_over() {
    let harness = harness().await;
    let first = harness.seed_wallet("before").await;
    let orphaned = test_util::vault_path(harness.scratch.path(), first.wallet.id);
    assert!(orphaned.is_file());

    // A rebuilt database leaves exactly this behind, a vault file without its row.
    let scratch = harness.shut_down().await;
    fs::write(scratch.path().join("jelly.sqlite"), b"this is not a database").unwrap();
    let harness = harness_in(test_util::config(), scratch, Arc::new(MemoryKeyStore::new())).await;
    let listed = harness.engine.list_wallets().await.unwrap();
    assert_eq!(listed.iter().map(|wallet| wallet.id).collect::<Vec<_>>(), [first.wallet.id]);
    assert!(orphaned.is_file());

    let created = harness.seed_wallet("after").await;
    assert_ne!(created.wallet.id, first.wallet.id);
    assert!(orphaned.is_file(), "the orphaned vault must not be clobbered");
    assert_eq!(harness.engine.list_wallets().await.unwrap().len(), 2);

    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
}

#[tokio::test]
async fn a_start_that_fails_after_replacing_the_database_still_reports_where_it_went() {
    let scratch = tempfile::tempdir().unwrap();
    fs::write(scratch.path().join("jelly.sqlite"), b"this is not a database").unwrap();
    fs::write(scratch.path().join("settings.json"), b"{ not json").unwrap();
    let deps = EngineDeps {
        data_dir: scratch.path().to_path_buf(),
        clock: Arc::new(test_util::BreakableClock::default()),
        keystore: Arc::new(MemoryKeyStore::new()),
        builder: Arc::new(test_util::NullAdapterBuilder),
        table: jelly_chains::chains(),
    };

    let failure = WalletEngine::start(test_util::config(), deps)
        .await
        .expect_err("the settings file does not parse");
    assert!(matches!(failure.error, StartupError::SettingsInvalid { .. }), "{failure:?}");
    let rebuilt = failure.rebuilt.expect("the failed start reports the database it replaced");
    assert!(
        Path::new(&rebuilt.moved_to).is_file(),
        "the unusable file is where the failure says it went"
    );
}

#[tokio::test]
async fn a_wallet_id_a_leftover_master_key_still_holds_is_stepped_over() {
    let harness = harness().await;
    let first = harness.seed_wallet("before").await;
    let keystore = Arc::clone(&harness.keystore);

    // A rebuilt database after the vault file moved aside leaves only its master key, the
    // only key the moved file opens under.
    let scratch = harness.shut_down().await;
    let moved = scratch.path().join("moved-aside.vault");
    fs::rename(test_util::vault_path(scratch.path(), first.wallet.id), &moved).unwrap();
    fs::write(scratch.path().join("jelly.sqlite"), b"this is not a database").unwrap();
    let harness = harness_in(test_util::config(), scratch, keystore).await;

    let created = harness.seed_wallet("after").await;
    assert_ne!(created.wallet.id, first.wallet.id);

    let original = Vault::new(
        moved,
        first.wallet.id.to_string(),
        Arc::<MemoryKeyStore>::clone(&harness.keystore),
        Argon2Params::MINIMUM,
    );
    original.unlock(&password(PASSWORD)).unwrap();
}

#[tokio::test]
async fn a_wallet_delete_can_finish_after_database_cleanup_failed() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("doomed").await.wallet;
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    harness.clock.set_broken(true);

    let refused = harness.engine.delete_wallet(wallet.id, "doomed").await;
    assert!(refused.is_err(), "the database could not read the clock for the delete");
    assert!(!path.exists());
    assert!(!harness.keystore.contains(&wallet.id.to_string()));
    assert_eq!(harness.engine.list_wallets().await.unwrap(), vec![wallet.clone()]);
    assert!(!harness.engine.lock_state_now().is_unlocked());

    harness.clock.set_broken(false);
    let refused = harness.engine.delete_wallet(wallet.id, "wrong name").await;
    assert!(matches!(refused, Err(CoreError::ConfirmationRequired { .. })), "{refused:?}");
    harness.engine.delete_wallet(wallet.id, "doomed").await.unwrap();
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
}

#[tokio::test]
async fn missing_vault_cleanup_preserves_a_moved_vaults_master_key() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("keep").await.wallet;
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    let backup = path.with_extension("backup");
    fs::rename(&path, &backup).unwrap();
    let moved = Vault::new(
        &backup,
        wallet.id.to_string(),
        Arc::<MemoryKeyStore>::clone(&harness.keystore),
        Argon2Params::MINIMUM,
    );

    let refused = harness.engine.delete_wallet(wallet.id, "keep").await;
    assert!(refused.is_err(), "a missing vault authorizes nothing");
    assert!(harness.keystore.contains(&wallet.id.to_string()));
    assert_eq!(harness.engine.list_wallets().await.unwrap(), vec![wallet.clone()]);
    assert!(harness.engine.lock_state_now().is_unlocked(), "a refused delete leaves it open");
    moved.unlock(&password(PASSWORD)).unwrap();

    fs::rename(backup, path).unwrap();
    harness.engine.delete_wallet(wallet.id, "keep").await.unwrap();
    assert!(!harness.keystore.contains(&wallet.id.to_string()));
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_unreadable_vault_does_not_authorize_cleanup() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("keep").await.wallet;
    harness.engine.lock_wallet().await;
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    let backup = path.with_extension("backup");
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();

    let refused = harness.engine.delete_wallet(wallet.id, "keep").await;
    assert!(refused.is_err(), "a directory is not a vault");
    assert!(harness.keystore.contains(&wallet.id.to_string()));
    assert_eq!(harness.engine.list_wallets().await.unwrap(), vec![wallet.clone()]);

    fs::remove_dir(&path).unwrap();
    fs::write(&path, b"not a vault").unwrap();
    let refused = harness.engine.delete_wallet(wallet.id, "keep").await;
    assert!(refused.is_err(), "a file that does not parse is not a vault");
    assert!(harness.keystore.contains(&wallet.id.to_string()));
    fs::remove_file(&path).unwrap();
    fs::rename(backup, path).unwrap();
    harness.engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
}

#[tokio::test]
async fn new_wallets_and_password_rotations_require_nonempty_passwords() {
    let harness = harness().await;
    for outcome in [
        harness
            .engine
            .create_seed_wallet(
                "empty",
                WalletColor::default(),
                secret(""),
                PhraseLength::Twelve,
                PassphraseInput::None,
                None,
            )
            .await
            .map(|created| created.wallet),
        harness
            .engine
            .import_seed_wallet(
                "empty",
                WalletColor::default(),
                secret(""),
                SecretText::new(String::new()),
                PassphraseInput::None,
                None,
            )
            .await,
    ] {
        assert!(
            matches!(
                &outcome,
                Err(CoreError::InvalidInput { detail }) if detail == "Enter a password."
            ),
            "{outcome:?}"
        );
    }
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    assert!(harness.keystore.is_empty());

    let wallet = harness.seed_wallet("keep").await.wallet;
    let refused = harness.engine.change_password(secret(PASSWORD), secret("")).await;
    assert!(
        matches!(
            &refused,
            Err(CoreError::InvalidInput { detail }) if detail == "Enter a password."
        ),
        "{refused:?}"
    );
    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
}

#[derive(Debug, Default)]
struct FailOnceDeleteKeyStore {
    store: MemoryKeyStore,
    should_fail_delete: AtomicBool,
}

impl MasterKeyStore for FailOnceDeleteKeyStore {
    fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        self.store.get(wallet_id)
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        self.store.put(wallet_id, key)
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        if self.should_fail_delete.swap(false, Ordering::SeqCst) {
            return Err(VaultError::KeychainUnavailable);
        }
        self.store.delete(wallet_id)
    }
}

#[tokio::test]
async fn a_wallet_delete_can_retry_after_a_transient_master_key_deletion_failure() {
    let keystore = Arc::new(FailOnceDeleteKeyStore::default());
    let harness = harness_with_keystore(Arc::clone(&keystore)).await;
    let wallet = harness.seed_wallet("doomed").await.wallet;
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    keystore.should_fail_delete.store(true, Ordering::SeqCst);

    let error = harness.engine.delete_wallet(wallet.id, "doomed").await;
    assert!(matches!(error, Err(CoreError::Keychain { .. })), "{error:?}");
    assert!(keystore.store.contains(&wallet.id.to_string()));
    assert_eq!(harness.engine.list_wallets().await.unwrap(), vec![wallet.clone()]);
    assert!(!harness.engine.lock_state_now().is_unlocked());

    let scratch = harness.shut_down().await;
    let harness = harness_in(test_util::config(), scratch, Arc::clone(&keystore)).await;
    harness
        .engine
        .delete_wallet(wallet.id, "doomed")
        .await
        .expect("retrying an authorized deletion must finish after the keychain recovers");
    assert!(!path.exists());
    assert!(!keystore.store.contains(&wallet.id.to_string()));
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
}

#[tokio::test]
async fn settings_do_not_need_an_open_wallet() {
    let harness = harness().await;
    let settings = harness.engine.app_settings().await;
    harness.engine.set_auto_lock_minutes(settings.auto_lock_minutes + 1).await.unwrap();
    let after = harness.engine.app_settings().await;
    assert_eq!(after.auto_lock_minutes, settings.auto_lock_minutes + 1);
}

#[tokio::test]
async fn the_settings_name_the_wallet_opened_last() {
    let harness = harness().await;
    assert_eq!(harness.engine.app_settings().await.last_wallet_id, None);
    let first = harness.seed_wallet("first").await.wallet.id;
    let second = harness.seed_wallet("second").await.wallet.id;
    assert_eq!(harness.engine.app_settings().await.last_wallet_id, Some(second));

    let refused = harness.engine.unlock_wallet(first, secret("wrong"), None).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    assert_eq!(harness.engine.app_settings().await.last_wallet_id, Some(second));

    harness.engine.unlock_wallet(first, secret(PASSWORD), None).await.unwrap();
    harness.engine.lock_wallet().await;
    assert_eq!(harness.engine.app_settings().await.last_wallet_id, Some(first));
}

#[derive(Debug, Default)]
struct PromptingKeyStore {
    store: MemoryKeyStore,
    asked: Notify,
    answer: Mutex<Option<mpsc::Receiver<()>>>,
}

impl MasterKeyStore for PromptingKeyStore {
    fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        let answer = self.answer.lock().take();
        if let Some(answer) = answer {
            self.asked.notify_one();
            answer.recv().map_err(|_| VaultError::KeychainUnavailable)?;
        }
        self.store.get(wallet_id)
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        self.store.put(wallet_id, key)
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        self.store.delete(wallet_id)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bug_a_key_created_as_the_wallet_locks_is_refused_or_kept() {
    let harness = harness_with_keystore(Arc::<PromptingKeyStore>::default()).await;
    let (engine, keystore) = (&harness.engine, &harness.keystore);
    let wallet = harness.seed_wallet("keys").await.wallet;
    let (sender, receiver) = mpsc::channel();
    *keystore.answer.lock() = Some(receiver);
    let exporting = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.export_seed_phrase(secret(PASSWORD)).await })
    };
    keystore.asked.notified().await;
    let mut creating = Box::pin(engine.create_imported_address(ChainId::Ethereum, None, None));
    timeout(Duration::from_millis(100), &mut creating)
        .await
        .expect_err("the export's password check holds the vault");

    let reopened = Notify::new();
    let reopening = async {
        engine.lock_wallet().await;
        engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
        reopened.notify_one();
    };
    let finishing = async {
        let _ = timeout(Duration::from_secs(2), reopened.notified()).await;
        sender.send(()).unwrap();
        creating.await
    };
    let ((), created) = tokio::join!(reopening, finishing);
    exporting.await.unwrap().unwrap();

    engine.create_imported_address(ChainId::Solana, None, None).await.unwrap();
    if let Ok(created) = created {
        engine.lock_wallet().await;
        engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
        let exported = engine.export_private_key(created.id, secret(PASSWORD)).await;
        assert!(
            exported.is_ok(),
            "the wallet lists {}, so it must still hold its only key: {:?}",
            created.address,
            exported.err()
        );
    }
}

/// Copies the data directory and the keychain as they are while a creation asks for its key and
/// stores it, which is all that is left when the process is killed there.
#[derive(Debug)]
struct SnapshottingKeyStore {
    store: MemoryKeyStore,
    data_dir: PathBuf,
    snapshots: Mutex<Vec<(&'static str, TempDir, Option<MasterKey>)>>,
}

impl SnapshottingKeyStore {
    fn snapshot(&self, step: &'static str, wallet_id: &str) {
        let copy = tempfile::tempdir().expect("the copy is made");
        copy_directory(&self.data_dir, copy.path());
        let key = self.store.get(wallet_id).expect("the copy is made");
        self.snapshots.lock().push((step, copy, key));
    }
}

fn copy_directory(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("the copy is made");
    for entry in fs::read_dir(from).expect("the copy is made") {
        let entry = entry.expect("the copy is made");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("the copy is made").is_dir() {
            copy_directory(&entry.path(), &target);
        } else if entry.file_name() != "jelly.lock" {
            fs::copy(entry.path(), target).expect("the copy is made");
        }
    }
}

impl MasterKeyStore for SnapshottingKeyStore {
    fn get(&self, wallet_id: &str) -> Result<Option<MasterKey>, VaultError> {
        self.snapshot("before the vault file", wallet_id);
        self.store.get(wallet_id)
    }

    fn put(&self, wallet_id: &str, key: &MasterKey) -> Result<(), VaultError> {
        self.snapshot("before the master key", wallet_id);
        self.store.put(wallet_id, key)?;
        self.snapshot("after the master key", wallet_id);
        Ok(())
    }

    fn delete(&self, wallet_id: &str) -> Result<(), VaultError> {
        self.store.delete(wallet_id)
    }
}

#[tokio::test]
async fn bug_a_wallet_whose_creation_was_killed_at_any_step_can_be_deleted() {
    let scratch = tempfile::tempdir().unwrap();
    let keystore = Arc::new(SnapshottingKeyStore {
        store: MemoryKeyStore::new(),
        data_dir: scratch.path().to_path_buf(),
        snapshots: Mutex::default(),
    });
    let harness = harness_in(test_util::config(), scratch, Arc::clone(&keystore)).await;
    let id = harness.seed_wallet("killed").await.wallet.id;

    let mut steps = BTreeSet::new();
    let snapshots = take(&mut *keystore.snapshots.lock());
    for (step, copy, key) in snapshots {
        steps.insert(step);
        let left = Arc::new(MemoryKeyStore::new());
        if let Some(key) = key {
            left.put(&id.to_string(), &key).unwrap();
        }
        let killed = harness_in(test_util::config(), copy, Arc::clone(&left)).await;
        for wallet in killed.engine.list_wallets().await.unwrap() {
            let deleted = killed.engine.delete_wallet(wallet.id, &wallet.name).await;
            assert!(deleted.is_ok(), "killed {step}: {deleted:?}");
        }
        assert!(killed.engine.list_wallets().await.unwrap().is_empty());
        assert!(!test_util::vault_path(killed.scratch.path(), id).exists());
        assert!(left.is_empty(), "killed {step}: a master key was left behind");
    }
    assert_eq!(steps.len(), 3, "{steps:?}");
}

#[tokio::test]
async fn only_a_wallet_whose_vault_is_missing_or_damaged_is_forgotten_and_nothing_is_deleted() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("keep").await.wallet;
    let (engine, id) = (&harness.engine, wallet.id);
    let path = test_util::vault_path(harness.scratch.path(), id);
    let whole = fs::read(&path).unwrap();

    fs::write(&path, b"not a vault").unwrap();
    let refused = engine.forget_wallet(id, "keep").await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "the open wallet: {refused:?}");
    engine.lock_wallet().await;
    let refused = engine.forget_wallet(id, "other").await;
    assert!(matches!(refused, Err(CoreError::ConfirmationRequired { .. })), "{refused:?}");

    fs::write(&path, &whole).unwrap();
    let refused = engine.forget_wallet(id, "keep").await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "a whole vault: {refused:?}");
    let newer = String::from_utf8(whole.clone()).unwrap();
    let newer = newer.replace("\"format_version\": 3", "\"format_version\": 4");
    fs::write(&path, newer).unwrap();
    let refused = engine.forget_wallet(id, "keep").await;
    assert!(matches!(refused, Err(CoreError::VaultTooNew(_))), "a newer one: {refused:?}");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let refused = engine.forget_wallet(id, "keep").await;
    assert!(matches!(refused, Err(CoreError::Storage { .. })), "an I/O error: {refused:?}");
    fs::remove_dir(&path).unwrap();
    assert_eq!(engine.list_wallets().await.unwrap(), [wallet]);

    fs::write(&path, b"not a vault").unwrap();
    engine.forget_wallet(id, "keep").await.unwrap();
    assert!(engine.list_wallets().await.unwrap().is_empty());
    assert_eq!(fs::read(&path).unwrap(), b"not a vault");
    assert!(harness.keystore.contains(&id.to_string()));
}

const PASSPHRASE: &str = "eleven marmots";

/// Overwrites the first page that holds `marker` after the ones that hold the wallets.
fn overwrite_page_with(database: &Path, marker: &[u8]) {
    const PAGE: usize = 4_096;
    let mut bytes = fs::read(database).expect("the database is a file");
    let page = bytes
        .chunks(PAGE)
        .position(|page| page.windows(marker.len()).any(|window| window == marker))
        .expect("a page holds the marker");
    bytes[page * PAGE..][..PAGE].fill(0xAA);
    fs::write(database, bytes).expect("the database is a file");
}

#[tokio::test]
async fn bug_every_wallet_opens_again_after_its_database_is_lost_or_damaged() {
    type Damage = fn(&Path);
    let damages: [(&str, bool, Damage); 3] = [
        ("deleted", false, |database| fs::remove_file(database).unwrap()),
        ("not a database", false, |database| fs::write(database, b"not a database").unwrap()),
        ("one page of txs", true, |database| overwrite_page_with(database, b"marked-txid")),
    ];
    for (damage, has_rows, apply) in damages {
        for policy in PassphrasePolicy::ALL {
            let case = format!("{damage}, {policy}");
            let harness = harness().await;
            let input = match policy {
                PassphrasePolicy::None => PassphraseInput::None,
                PassphrasePolicy::Stored => stored(PASSPHRASE),
                PassphrasePolicy::Prompt => prompt(PASSPHRASE),
            };
            let wallet = harness.seed_wallet_with("savings", input).await.wallet;
            let engine = &harness.engine;
            let derived = engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
            let standalone =
                engine.create_imported_address(ChainId::Ethereum, None, None).await.unwrap();
            let exported =
                engine.export_private_key(standalone.id, secret(PASSWORD)).await.unwrap();
            let sink = test_util::event_sink(engine);
            sink.emit(WalletEvent::TxDetected(record(derived.id, "marked-txid"))).await;
            test_util::settled(engine).await;
            let keystore = Arc::clone(&harness.keystore);
            let scratch = harness.shut_down().await;
            apply(&scratch.path().join("jelly.sqlite"));

            let harness = harness_in(test_util::config(), scratch, keystore).await;
            let engine = &harness.engine;
            let listed = engine.list_wallets().await.unwrap();
            assert_eq!(listed.len(), 1, "{case}");
            assert_eq!(listed[0].id, wallet.id, "{case}");
            let name = if has_rows { "savings" } else { "Recovered wallet 1" };
            assert_eq!(listed[0].name, name, "{case}");

            if policy == PassphrasePolicy::Prompt {
                let missing = engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await;
                assert!(matches!(missing, Err(CoreError::PassphraseRequired)), "{case}");
                let wrong = Some(SecretText::new("twelve marmots".to_owned()));
                let wrong = engine.unlock_wallet(wallet.id, secret(PASSWORD), wrong).await;
                assert!(matches!(wrong, Err(CoreError::WrongPassphrase)), "{case}: {wrong:?}");
            }
            let supplied = (policy == PassphrasePolicy::Prompt)
                .then(|| SecretText::new(PASSPHRASE.to_owned()));
            engine.unlock_wallet(wallet.id, secret(PASSWORD), supplied).await.expect(&case);
            let listed = engine.list_wallets().await.unwrap();
            assert_eq!(listed[0].passphrase_policy, policy, "{case}: the next unlock asks for it");

            let found = if has_rows {
                assert!(engine.list_unlisted_keys().await.unwrap().is_empty(), "{case}");
                let both = engine.list_addresses(None).await.unwrap();
                assert_eq!(both, [derived.clone(), standalone.clone()], "{case}");
                standalone
            } else {
                assert!(engine.list_addresses(None).await.unwrap().is_empty(), "{case}");
                let keys = engine.list_unlisted_keys().await.unwrap();
                let [key] = keys.as_slice() else { panic!("{case}: {keys:?}") };
                assert!(key.chains.contains(&ChainId::Ethereum), "{case}");
                assert!(!key.chains.contains(&ChainId::Solana), "{case}: another kind of key");
                let entry = &key.vault_entry;
                engine.adopt_key(entry, ChainId::Solana, None, None).await.expect_err(&case);
                let found = engine.adopt_key(entry, ChainId::Ethereum, None, None).await.unwrap();
                assert_eq!(found.address, standalone.address, "{case}");
                assert!(engine.list_unlisted_keys().await.unwrap().is_empty(), "{case}");
                let again = engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
                assert_eq!(again.address, derived.address, "{case}: the same seed");
                found
            };
            let key = engine.export_private_key(found.id, secret(PASSWORD)).await.unwrap();
            assert_eq!(*key, *exported, "{case}");
        }
    }
}

#[tokio::test]
async fn a_recovered_wallet_can_be_deleted_without_its_password_or_master_key() {
    for has_master_key in [true, false] {
        let harness = harness().await;
        let id = harness.seed_wallet("doomed").await.wallet.id;
        let keystore = Arc::clone(&harness.keystore);
        let scratch = harness.shut_down().await;
        fs::remove_file(scratch.path().join("jelly.sqlite")).unwrap();
        if !has_master_key {
            keystore.delete(&id.to_string()).unwrap();
        }

        let harness = harness_in(test_util::config(), scratch, keystore).await;
        let engine = &harness.engine;
        let wallet = engine.list_wallets().await.unwrap().remove(0);
        if !has_master_key {
            let refused = engine.unlock_wallet(id, secret(PASSWORD), None).await;
            assert!(matches!(refused, Err(CoreError::MasterKeyMissing(_))), "{refused:?}");
        }
        engine.delete_wallet(id, &wallet.name).await.unwrap();
        assert!(!test_util::vault_path(harness.scratch.path(), id).exists());

        let keystore = Arc::clone(&harness.keystore);
        let scratch = harness.shut_down().await;
        let harness = harness_in(test_util::config(), scratch, keystore).await;
        assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    }
}

/// Settles what is listed after a wallet was forgotten: a damaged file could only be forgotten
/// again, and a whole one that came back is a wallet.
#[tokio::test]
async fn a_forgotten_wallet_comes_back_only_with_a_whole_vault() {
    let harness = harness().await;
    let id = harness.seed_wallet("away").await.wallet.id;
    harness.engine.lock_wallet().await;
    let path = test_util::vault_path(harness.scratch.path(), id);
    let whole = fs::read(&path).unwrap();
    let mut damaged = whole.clone();
    let digit = damaged.iter().rposition(u8::is_ascii_digit).expect("the tag is hex");
    damaged[digit] = if damaged[digit] == b'0' { b'1' } else { b'0' };
    fs::write(&path, &damaged).unwrap();
    harness.engine.forget_wallet(id, "away").await.unwrap();

    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    let harness = harness_in(test_util::config(), scratch, Arc::clone(&keystore)).await;
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    assert_eq!(fs::read(&path).unwrap(), damaged, "the file stays where it is");

    let scratch = harness.shut_down().await;
    fs::write(&path, &whole).unwrap();
    let harness = harness_in(test_util::config(), scratch, keystore).await;
    assert_eq!(harness.engine.list_wallets().await.unwrap().len(), 1);
    harness.engine.unlock_wallet(id, secret(PASSWORD), None).await.unwrap();
}

#[tokio::test]
async fn an_unlisted_key_is_deleted_only_with_the_password_and_the_typed_word() {
    let harness = harness().await;
    let id = harness.seed_wallet("keys").await.wallet.id;
    let added = harness.engine.create_imported_address(ChainId::Solana, None, None).await.unwrap();
    let KeySource::Imported { ref vault_entry } = added.source else {
        panic!("a generated key is in the vault");
    };
    let named = harness.engine.adopt_key(vault_entry, ChainId::Ton, None, None).await;
    assert!(matches!(named, Err(CoreError::AlreadyExists { .. })), "it has an address: {named:?}");
    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    fs::remove_file(scratch.path().join("jelly.sqlite")).unwrap();
    let harness = harness_in(test_util::config(), scratch, keystore).await;
    let engine = &harness.engine;
    engine.unlock_wallet(id, secret(PASSWORD), None).await.unwrap();

    let refused = engine.delete_unlisted_key(vault_entry, secret(PASSWORD), "delete").await;
    assert!(matches!(refused, Err(CoreError::ConfirmationRequired { .. })), "{refused:?}");
    let refused = engine.delete_unlisted_key(vault_entry, secret(OTHER_PASSWORD), "DELETE").await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    assert_eq!(engine.list_unlisted_keys().await.unwrap().len(), 1);
    engine.delete_unlisted_key(vault_entry, secret(PASSWORD), "DELETE").await.unwrap();
    assert!(engine.list_unlisted_keys().await.unwrap().is_empty());
}

/// The keys in the vault open either way, so what doesn't belong to them is named instead.
#[tokio::test]
async fn a_database_beside_another_installs_vault_lists_no_address_as_its_own() {
    let mut installs = Vec::new();
    for _ in 0..2 {
        let harness = harness().await;
        let id = harness.seed_wallet("mine").await.wallet.id;
        let engine = &harness.engine;
        let derived = engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
        let standalone = engine.create_imported_address(ChainId::Ton, None, None).await.unwrap();
        let path = test_util::vault_path(harness.scratch.path(), id);
        let keystore = Arc::clone(&harness.keystore);
        let scratch = harness.shut_down().await;
        let vault = fs::read(&path).unwrap();
        installs.push((scratch, keystore, path, vault, [derived.id, standalone.id]));
    }
    let (_, theirs, _, their_vault, _) = installs.pop().unwrap();
    let (scratch, _, path, _, address_ids) = installs.pop().unwrap();
    fs::write(&path, their_vault).unwrap();

    let harness = harness_in(test_util::config(), scratch, theirs).await;
    let engine = &harness.engine;
    engine.unlock_wallet(1, secret(PASSWORD), None).await.unwrap();
    assert!(engine.list_addresses(None).await.unwrap().is_empty());
    let mismatched = engine.list_mismatched_addresses().await.unwrap();
    assert_eq!(mismatched.iter().map(|row| row.id).collect::<Vec<_>>(), address_ids);
    assert_eq!(engine.list_unlisted_keys().await.unwrap().len(), 1, "their standalone key");
}

#[tokio::test]
async fn a_lost_database_resets_a_scan_in_the_vault_and_keeps_its_sends() {
    let scan = (CursorScope::Wallet, ScanStream::MoneroScan);
    let sends = (CursorScope::Wallet, ReservationSlot::MoneroSends);
    let harness = harness().await;
    let id = harness.seed_wallet("scanned").await.wallet.id;
    let cursors = test_util::cursors(&harness.engine, id);
    cursors.advance(scan.0, scan.1, CursorBytes::copied(b"block 3,000,000")).await.unwrap();
    cursors.reserve(sends.0, sends.1, CursorBytes::copied(b"in flight")).await.unwrap();
    test_util::settled(&harness.engine).await;
    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    fs::remove_file(scratch.path().join("jelly.sqlite")).unwrap();
    let state = test_util::vault_path(scratch.path(), id).with_added_extension("state");
    assert!(state.exists());

    let harness = harness_in(test_util::config(), scratch, keystore).await;
    let listed = harness.engine.list_wallets().await.unwrap();
    assert_eq!(listed.iter().map(|wallet| wallet.id).collect::<Vec<_>>(), [id], "one vault");
    assert!(state.exists(), "it stays with its vault");
    harness.engine.unlock_wallet(id, secret(PASSWORD), None).await.unwrap();
    let cursors = test_util::cursors(&harness.engine, id);
    assert_eq!(cursors.load_scan(scan.0, scan.1).await.unwrap(), None);
    let held = cursors.load_reservation(sends.0, sends.1).await.unwrap().expect("the sends stay");
    assert!(held.with_bytes(|bytes| bytes == b"in flight"));
}

/// The dialog that deletes a wallet warns by these two alone.
#[tokio::test]
async fn bug_a_recovered_wallet_says_what_would_be_lost_with_it() {
    let harness = harness().await;
    harness.seed_wallet("savings").await;
    harness.engine.create_imported_address(ChainId::Ethereum, None, None).await.unwrap();
    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    fs::remove_file(scratch.path().join("jelly.sqlite")).unwrap();

    let harness = harness_in(test_util::config(), scratch, keystore).await;
    let locked = harness.engine.list_wallets().await.unwrap().remove(0);
    assert!(!locked.is_backed_up, "nobody knows whether it is");
    harness.engine.unlock_wallet(locked.id, secret(PASSWORD), None).await.unwrap();
    let open = harness.engine.list_wallets().await.unwrap().remove(0);
    assert_eq!(open.standalone_key_count, 1, "the vault still holds the key");

    let entry = harness.engine.list_unlisted_keys().await.unwrap().remove(0).vault_entry;
    harness.engine.adopt_key(&entry, ChainId::Ethereum, None, None).await.unwrap();
    let listed = harness.engine.list_wallets().await.unwrap().remove(0);
    assert_eq!(listed.standalone_key_count, 1, "a key with an address counts once");
}

#[tokio::test]
async fn bug_only_a_deleted_wallet_takes_the_copy_an_update_left_with_it() {
    let harness = harness().await;
    let directory = harness.scratch.path();
    let copy = directory.join("jelly.v5.sqlite");
    fs::write(&copy, b"what the update copied").unwrap();
    let vault = test_util::vault_path(directory, 1);
    fs::create_dir_all(vault.parent().unwrap()).unwrap();
    fs::write(&vault, b"left by a wallet that was forgotten").unwrap();
    let created = harness.seed_wallet("new").await.wallet;
    assert_eq!(created.id, 2, "the first id is taken");
    assert!(copy.exists(), "nobody deleted a wallet");

    fs::write(test_util::vault_path(directory, created.id), b"damaged").unwrap();
    harness.engine.lock_wallet().await;
    harness.engine.forget_wallet(created.id, "new").await.unwrap();
    assert!(copy.exists(), "what a forgotten wallet left on disk stays");

    let deleted = harness.seed_wallet("deleted").await.wallet;
    harness.engine.delete_wallet(deleted.id, "deleted").await.unwrap();
    assert!(!copy.exists(), "the copy holds the wallet too");
}
