use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    ChainId, CoreError, DerivationPath, KeySource, ScriptKind, SecretText, WalletColor,
};
use jelly_engine::{PassphraseInput, test_util};
use tokio::time::{sleep, timeout};

use crate::common::{Harness, PASSWORD, ProbeEnding, harness, secret};

/// wallet-core's TWTheOpenNetwork.Address phrase, and the V4R2 wallet Trust Wallet shows
/// for it at TON's default path.
const TRUST_PHRASE: &str =
    "stuff diamond cycle federal scan spread pigeon people engage teach snack grain";
const TRUST_V4R2: &str = "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx";

/// tonlib-core's `test_ton_wallet_create` mnemonic and its V4R2 wallet, written
/// non-bounceable as Jelly writes a wallet's own address.
const TON_SEED: &str = "fancy carpet hello mandate penalty trial consider property top vicious exit rebuild tragic profit urban major total month holiday sudden rib gather media vicious";
const TON_SEED_V4R2: &str = "UQCDM_QGggZ3qMa_f3lRPk4_qLDnLTqdi6OkMAV2NB9r5Wxy";

async fn ton_wallet(harness: &Harness) {
    harness.builder.install(&[ChainId::Ton]);
    harness
        .engine
        .import_seed_wallet(
            "ton",
            WalletColor::default(),
            secret(PASSWORD),
            SecretText::new(TRUST_PHRASE.to_owned()),
            PassphraseInput::None,
        )
        .await
        .expect("the wallet imports");
}

/// Paused, the clock moves on only once nothing else is left to run, a check in the background
/// included.
async fn settle() {
    sleep(Duration::from_secs(1)).await;
}

fn other_versions() -> usize {
    jelly_chains::chains().spec(ChainId::Ton).script_kinds.len() - 1
}

#[tokio::test(start_paused = true)]
async fn a_ton_address_brings_in_the_wallet_versions_its_key_was_used_under() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TRUST_V4R2.to_owned());

    let added = harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    assert_eq!(added.script_kind, Some(ScriptKind::TonV5r1));
    settle().await;
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let found = rows.iter().find(|row| row.address == TRUST_V4R2).unwrap();
    assert_eq!(found.script_kind, Some(ScriptKind::TonV4r2));
    assert_eq!(found.source, added.source, "the same key at the same path");
    assert_eq!(found.derivation_index, Some(0));
    {
        let probes = state.probes.lock();
        assert_eq!(probes.len(), other_versions(), "one for each the wallet does not hold yet");
        assert!(probes.iter().flatten().any(|address| address == TRUST_V4R2));
    }

    let next = harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    assert_eq!(next.derivation_index, Some(1), "each version counts its own indices");
    settle().await;
    assert_eq!(state.probes.lock().len(), 2 * other_versions(), "the next key is checked as well");
    assert_eq!(harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_version_added_by_hand_takes_its_own_first_index_and_a_present_one_is_not_asked_about() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    settle().await;
    let by_hand =
        harness.engine.add_address(ChainId::Ton, Some(ScriptKind::TonV4r2), None).await.unwrap();
    assert_eq!((by_hand.address.as_str(), by_hand.derivation_index), (TRUST_V4R2, Some(0)));
    settle().await;
    let asked = state.probes.lock().len();
    assert_eq!(asked, 2 * other_versions() - 1, "the wallet holds V5R1 already");
}

#[tokio::test(start_paused = true)]
async fn a_ledger_path_holds_a_v4r2_wallet_added_by_hand() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let path = DerivationPath::new("m/44'/607'/0'/0'/0'/0'");
    let added = harness
        .engine
        .add_address_at(ChainId::Ton, &path, Some(ScriptKind::TonV4r2), None)
        .await
        .unwrap();
    assert_eq!(added.script_kind, Some(ScriptKind::TonV4r2));
    assert_eq!(added.source, KeySource::Derived { path });
    let path = DerivationPath::new("m/44'/607'/0'/0'/1'/0'");
    let default = harness.engine.add_address_at(ChainId::Ton, &path, None, None).await.unwrap();
    assert_eq!(default.script_kind, Some(ScriptKind::TonV5r1), "no path names a version");
}

#[tokio::test(start_paused = true)]
async fn bug_a_check_that_fails_is_repeated_until_it_is_answered() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TRUST_V4R2.to_owned());
    state.should_fail_probe.store(true, Ordering::SeqCst);
    let added = harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    settle().await;
    assert_eq!(harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap(), vec![added]);

    state.should_fail_probe.store(false, Ordering::SeqCst);
    sleep(Duration::from_secs(60)).await;
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    assert!(rows.iter().any(|row| row.address == TRUST_V4R2), "{rows:?}");
    let asked = state.probes.lock().len();
    sleep(Duration::from_secs(600)).await;
    assert_eq!(state.probes.lock().len(), asked, "every version was answered");
}

#[tokio::test(start_paused = true)]
async fn a_failed_probe_keeps_the_address_and_the_other_versions_that_were_used() {
    let other = harness().await;
    ton_wallet(&other).await;
    let v3r2 = other.engine.add_address(ChainId::Ton, Some(ScriptKind::TonV3r2), None).await;
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(v3r2.unwrap().address);
    *state.probe_ending.lock() = ProbeEnding::Failed;
    harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    settle().await;
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    assert_eq!(rows.len(), 2, "V5R1 and V3R2, although V4R2 could not be checked: {rows:?}");
}

#[tokio::test(start_paused = true)]
async fn bug_a_new_address_of_a_chain_that_checks_only_imports_asks_no_server() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Bitcoin]);
    harness.seed_wallet("private").await;
    harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let path = DerivationPath::new("m/84'/0'/0'/0/7");
    harness.engine.add_address_at(ChainId::Bitcoin, &path, None, None).await.unwrap();
    settle().await;
    let state = harness.builder.state(ChainId::Bitcoin);
    assert!(state.probes.lock().is_empty(), "it would show which addresses belong together");
}

#[tokio::test(start_paused = true)]
async fn an_imported_ton_seed_brings_in_its_used_versions_and_its_key_goes_with_all_of_them() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    harness.builder.install(&[ChainId::Ton]);
    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TON_SEED_V4R2.to_owned());

    let import = async || {
        let key = SecretText::new(TON_SEED.to_owned());
        let imported = harness.engine.import_private_key(ChainId::Ton, key, None, None, None).await;
        settle().await;
        imported.unwrap()
    };
    let key_count = async || harness.engine.list_wallets().await.unwrap()[0].standalone_key_count;
    assert_eq!(key_count().await, 0);
    let imported = import().await;
    assert_eq!(key_count().await, 1, "one key, although it has two addresses");
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    let [first, second] = rows.as_slice() else {
        panic!("expected the seed's two used versions, got {rows:?}");
    };
    assert_eq!(first, &imported);
    assert_eq!(
        (second.address.as_str(), second.script_kind),
        (TON_SEED_V4R2, Some(ScriptKind::TonV4r2))
    );
    assert_eq!(second.source, imported.source, "both addresses hold the one standalone key");

    harness.engine.delete_key(imported.id, secret(PASSWORD), "DELETE").await.unwrap();
    assert!(harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap().is_empty());

    let imported = import().await;
    let sibling = harness
        .engine
        .list_addresses(Some(ChainId::Ton))
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.id != imported.id)
        .unwrap();
    harness.engine.delete_address(sibling.id).await.unwrap();
    let refused = harness.engine.delete_address(imported.id).await;
    assert!(
        matches!(refused, Err(CoreError::Unsupported(_))),
        "the key's last address goes only with the key: {refused:?}"
    );
}

/// Electrum's `test_public_key_from_private_key`, a compressed key without a script prefix.
const BARE_WIF: &str = "KzMFjMC2MPadjvX5Cd7b8AKKjjpBSoRKUTpoAtN6B3J9ezWYyXS6";
const BARE_WIF_P2PKH: &str = "17azqT8T16coRmWKYFj3UjzJuxiYrYFRBR";

#[tokio::test(start_paused = true)]
async fn a_bare_key_brings_in_its_used_legacy_address() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Bitcoin]);
    harness.seed_wallet("keys").await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.used_addresses.lock().push(BARE_WIF_P2PKH.to_owned());

    let key = SecretText::new(BARE_WIF.to_owned());
    let imported =
        harness.engine.import_private_key(ChainId::Bitcoin, key, None, None, None).await.unwrap();
    assert_eq!(imported.script_kind, Some(ScriptKind::P2wpkh));
    settle().await;
    let rows = harness.engine.list_addresses(Some(ChainId::Bitcoin)).await.unwrap();
    let legacy = rows.iter().find(|row| row.address == BARE_WIF_P2PKH).unwrap();
    assert_eq!(legacy.script_kind, Some(ScriptKind::P2pkh));
    assert_eq!(legacy.source, imported.source, "both addresses hold the one standalone key");
    assert_eq!(rows.len(), 2, "{rows:?}");
}

#[tokio::test(start_paused = true)]
async fn bug_a_version_found_before_the_check_fails_or_hangs_is_still_added() {
    for ending in [ProbeEnding::Failed, ProbeEnding::Hung] {
        let harness = harness().await;
        ton_wallet(&harness).await;
        let state = harness.builder.state(ChainId::Ton);
        state.used_addresses.lock().push(TRUST_V4R2.to_owned());
        *state.probe_ending.lock() = ending;

        harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
        settle().await;
        let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
        assert!(rows.iter().any(|row| row.address == TRUST_V4R2), "{ending:?}: {rows:?}");

        let locking = timeout(Duration::from_secs(1), harness.engine.lock_wallet()).await;
        locking.unwrap_or_else(|_| panic!("{ending:?}: the check held up the lock"));
        let asked = state.probes.lock().len();
        sleep(Duration::from_secs(600)).await;
        assert_eq!(state.probes.lock().len(), asked, "{ending:?}");
    }
}

/// The whole list fails on a row whose key is gone.
#[tokio::test(start_paused = true)]
async fn a_key_deleted_during_its_check_leaves_no_address() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TON_SEED_V4R2.to_owned());
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let key = SecretText::new(TON_SEED.to_owned());
    let imported = harness.engine.import_private_key(ChainId::Ton, key, None, None, None).await;
    state.read_started.notified().await;
    harness.engine.delete_key(imported.unwrap().id, secret(PASSWORD), "DELETE").await.unwrap();
    sleep(Duration::from_hours(4)).await;
    assert!(harness.engine.list_addresses(None).await.unwrap().is_empty());
}
