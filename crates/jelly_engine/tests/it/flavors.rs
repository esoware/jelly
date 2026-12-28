use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    ChainId, CoreError, DerivationPath, KeySource, ScriptKind, SecretText, WalletColor,
};
use jelly_engine::{PassphraseInput, SearchEnding, SearchOutcome, test_util};
use jelly_keypair::test_util::TEST_PHRASE;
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

/// The address `deriveWalletTg` in TON's documentation gives for the test phrase, where its wallet
/// is deployed on mainnet.
const TELEGRAM_WALLET: &str = "UQD4d2pzr-W4jzh1wOd52HrsH7rRagzkSUPC3_jCgMxmKz_L";

async fn ton_wallet(harness: &Harness) {
    ton_wallet_of(harness, TRUST_PHRASE).await;
}

async fn ton_wallet_of(harness: &Harness, phrase: &str) {
    harness.builder.install(&[ChainId::Ton]);
    harness
        .engine
        .import_seed_wallet(
            "ton",
            WalletColor::default(),
            secret(PASSWORD),
            SecretText::new(phrase.to_owned()),
            PassphraseInput::None,
            None,
        )
        .await
        .expect("the wallet imports");
}

#[tokio::test]
async fn a_ton_address_brings_in_the_wallet_versions_its_key_was_used_under() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TRUST_V4R2.to_owned());

    let added = harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    assert_eq!(added.script_kind, Some(ScriptKind::TonV5r1));
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let found = rows.iter().find(|row| row.address == TRUST_V4R2).unwrap();
    assert_eq!(found.script_kind, Some(ScriptKind::TonV4r2));
    assert_eq!(found.source, added.source, "the same key at the same path");
    assert_eq!(found.derivation_index, Some(0));
    {
        let probes = state.probes.lock();
        assert_eq!(probes.len(), 1, "the key is checked once");
        assert_eq!(probes[0].len(), 4, "for the versions the wallet does not hold yet");
        assert_eq!(probes[0][0], TRUST_V4R2, "the likeliest first");
        assert!(probes[0].iter().any(|address| address == TRUST_V4R2));
    }

    let next = harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    assert_eq!(next.derivation_index, Some(1), "each version counts its own indices");
    assert_eq!(state.probes.lock().len(), 2, "the next key is checked once as well");
    assert_eq!(harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap().len(), 3);
}

#[tokio::test]
async fn the_phrase_of_a_telegram_wallet_brings_it_in() {
    let harness = harness().await;
    ton_wallet_of(&harness, TEST_PHRASE).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TELEGRAM_WALLET.to_owned());

    harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    let found = rows.iter().find(|row| row.address == TELEGRAM_WALLET).unwrap();
    assert_eq!(found.script_kind, Some(ScriptKind::TonTelegram));

    harness.engine.delete_address(found.id).await.unwrap();
    let searched = harness.engine.find_used_addresses(ChainId::Ton, |_| {}).await.unwrap();
    assert_eq!(searched, SearchOutcome { added: 1, ending: SearchEnding::Finished });
    let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
    assert!(rows.iter().any(|row| row.address == TELEGRAM_WALLET), "{rows:?}");
}

#[tokio::test]
async fn a_version_added_by_hand_takes_its_own_first_index_and_a_present_one_is_not_asked_about() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    let by_hand =
        harness.engine.add_address(ChainId::Ton, Some(ScriptKind::TonV4r2), None).await.unwrap();
    assert_eq!((by_hand.address.as_str(), by_hand.derivation_index), (TRUST_V4R2, Some(0)));
    let probes = state.probes.lock();
    assert_eq!(probes.len(), 2);
    assert_eq!(probes[1].len(), 3, "the Telegram and V3 wallets are still missing");
}

#[tokio::test]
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

#[tokio::test]
async fn a_failed_probe_still_adds_the_address() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TRUST_V4R2.to_owned());
    state.should_fail_probe.store(true, Ordering::SeqCst);
    let added = harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
    assert_eq!(harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap(), vec![added]);
}

#[tokio::test]
async fn an_imported_ton_seed_brings_in_its_used_versions_and_its_key_goes_with_all_of_them() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    harness.builder.install(&[ChainId::Ton]);
    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TON_SEED_V4R2.to_owned());

    let import = async || {
        harness
            .engine
            .import_private_key(
                ChainId::Ton,
                SecretText::new(TON_SEED.to_owned()),
                None,
                None,
                None,
            )
            .await
            .unwrap()
    };
    let imported = import().await;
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

#[tokio::test]
async fn a_bare_key_brings_in_its_used_legacy_address() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Bitcoin]);
    harness.seed_wallet("keys").await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.should_probe_imports_only.store(true, Ordering::SeqCst);
    state.used_addresses.lock().push(BARE_WIF_P2PKH.to_owned());

    let key = SecretText::new(BARE_WIF.to_owned());
    let imported =
        harness.engine.import_private_key(ChainId::Bitcoin, key, None, None, None).await.unwrap();
    assert_eq!(imported.script_kind, Some(ScriptKind::P2wpkh));
    let rows = harness.engine.list_addresses(Some(ChainId::Bitcoin)).await.unwrap();
    let legacy = rows.iter().find(|row| row.address == BARE_WIF_P2PKH).unwrap();
    assert_eq!(legacy.script_kind, Some(ScriptKind::P2pkh));
    assert_eq!(legacy.source, imported.source, "both addresses hold the one standalone key");
    assert_eq!(rows.len(), 2, "{rows:?}");
}

#[tokio::test]
async fn bug_a_new_address_of_a_chain_that_checks_only_imports_asks_no_server() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Bitcoin]);
    harness.seed_wallet("keys").await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.should_probe_imports_only.store(true, Ordering::SeqCst);

    harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let path = DerivationPath::new("m/84'/0'/0'/0/7");
    harness.engine.add_address_at(ChainId::Bitcoin, &path, None, None).await.unwrap();
    assert!(state.probes.lock().is_empty(), "it would show which addresses belong together");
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
        let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
        assert!(rows.iter().any(|row| row.address == TRUST_V4R2), "{ending:?}: {rows:?}");
    }
}

#[tokio::test]
async fn bug_a_version_is_added_as_it_is_found_and_not_once_the_check_ends() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let state = harness.builder.state(ChainId::Ton);
    state.used_addresses.lock().push(TRUST_V4R2.to_owned());
    *state.probe_ending.lock() = ProbeEnding::Hung;

    let adding = {
        let engine = harness.engine.clone();
        tokio::spawn(async move { engine.add_address(ChainId::Ton, None, None).await })
    };
    let is_listed = async || {
        let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
        rows.iter().any(|row| row.address == TRUST_V4R2)
    };
    timeout(Duration::from_secs(5), async {
        while !is_listed().await {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the check goes on for 30 seconds");
    adding.abort();
}

#[tokio::test(start_paused = true)]
async fn bug_a_check_that_failed_or_hung_runs_again_at_the_next_unlock() {
    for ending in [ProbeEnding::Failed, ProbeEnding::Hung] {
        let harness = harness().await;
        ton_wallet(&harness).await;
        let state = harness.builder.state(ChainId::Ton);
        *state.probe_ending.lock() = ending;
        harness.engine.add_address(ChainId::Ton, None, None).await.unwrap();
        let wallet_id = harness.engine.list_wallets().await.unwrap()[0].id;
        let reopen = async || {
            harness.engine.lock_wallet().await;
            harness.engine.unlock_wallet(wallet_id, secret(PASSWORD), None).await.unwrap();
        };

        state.used_addresses.lock().push(TRUST_V4R2.to_owned());
        *state.probe_ending.lock() = ProbeEnding::Finished;
        reopen().await;
        let is_listed = async || {
            let rows = harness.engine.list_addresses(Some(ChainId::Ton)).await.unwrap();
            rows.iter().any(|row| row.address == TRUST_V4R2)
        };
        timeout(Duration::from_secs(5), async {
            while !is_listed().await {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{ending:?}: the version was never looked for again"));

        sleep(Duration::from_secs(1)).await;
        let checks = state.probes.lock().len();
        reopen().await;
        sleep(Duration::from_secs(1)).await;
        assert_eq!(state.probes.lock().len(), checks, "{ending:?}: a finished check asks no more");
    }
}

#[tokio::test]
async fn a_wallet_says_how_many_keys_its_phrase_does_not_restore() {
    let harness = harness().await;
    ton_wallet(&harness).await;
    let engine = &harness.engine;
    let count = async || engine.list_wallets().await.unwrap()[0].standalone_key_count;
    engine.add_address(ChainId::Ton, None, None).await.unwrap();
    assert_eq!(count().await, 0);

    harness.builder.state(ChainId::Ton).used_addresses.lock().push(TON_SEED_V4R2.to_owned());
    let seed = SecretText::new(TON_SEED.to_owned());
    let added = engine.import_private_key(ChainId::Ton, seed, None, None, None).await.unwrap();
    assert_eq!(engine.list_addresses(None).await.unwrap().len(), 3);
    assert_eq!(count().await, 1, "two addresses of one key");
    engine.lock_wallet().await;
    assert_eq!(count().await, 1);

    let wallet_id = engine.list_wallets().await.unwrap()[0].id;
    engine.unlock_wallet(wallet_id, secret(PASSWORD), None).await.unwrap();
    engine.delete_key(added.id, secret(PASSWORD), "DELETE").await.unwrap();
    assert_eq!(count().await, 0);
}
