use std::fs;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, CoreError, DerivationPath, KeySource, ScriptKind,
    SecretText, WalletColor, WalletEvent, test_util::TxRequestBuilder,
};
use jelly_engine::{AddressRecord, PassphraseInput, test_util};
use jelly_keypair::test_util::TEST_PHRASE;
use tokio::time::{sleep, timeout};

use crate::common::{
    Harness, OTHER_PASSWORD, PASSWORD, add_synced_address, harness, prompt, run_pass, secret,
    stored,
};

fn path_of(record: &AddressRecord) -> String {
    let KeySource::Derived { ref path } = record.source else {
        panic!("the address is not a derived one");
    };
    path.as_str().to_owned()
}

async fn import(harness: &Harness, phrase: &str, passphrase: PassphraseInput) {
    let (password, phrase) = (secret(PASSWORD), secret(phrase));
    harness
        .engine
        .import_seed_wallet("imported", WalletColor::default(), password, phrase, passphrase, None)
        .await
        .expect("the wallet imports");
}

#[tokio::test]
async fn addresses_take_the_next_index_and_keep_their_script() {
    let harness = harness().await;
    harness.seed_wallet("indexed").await;

    let first = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let second = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    assert_ne!(first.address, second.address);
    assert_eq!(first.derivation_index, Some(0));
    assert_eq!(second.derivation_index, Some(1));
    assert_eq!(first.script_kind, Some(ScriptKind::P2wpkh));
    assert!(first.address.starts_with("bc1q"), "{}", first.address);
    assert_eq!(path_of(&first), "m/84'/0'/0'/0/0");

    let litecoin = harness.engine.add_address(ChainId::Litecoin, None, None).await.unwrap();
    assert_eq!(litecoin.script_kind, Some(ScriptKind::P2wpkh));
    assert!(litecoin.address.starts_with("ltc1"), "{}", litecoin.address);
    assert_eq!(path_of(&litecoin), "m/84'/2'/0'/0/0");
}

#[tokio::test]
async fn the_chains_without_segwit_derive_bip44_pay_to_public_key_hash() {
    let harness = harness().await;
    harness.seed_wallet("legacy").await;

    for (chain, path, leading) in [
        (ChainId::BitcoinCash, "m/44'/145'/0'/0/0", "bitcoincash:q"),
        (ChainId::Dogecoin, "m/44'/3'/0'/0/0", "D"),
    ] {
        let added = harness.engine.add_address(chain, None, None).await.unwrap();
        assert_eq!(added.script_kind, Some(ScriptKind::P2pkh), "{chain:?}");
        assert_eq!(path_of(&added), path, "{chain:?}");
        assert!(added.address.starts_with(leading), "{}", added.address);

        let refused = harness.engine.add_address(chain, Some(ScriptKind::P2wpkh), None).await;
        let wanted = format!("{} does not support this address type.", chain.display_name());
        assert!(
            matches!(refused, Err(CoreError::InvalidInput { ref detail }) if *detail == wanted),
            "{chain:?} has no segwit family: {refused:?}"
        );
    }
}

#[tokio::test]
async fn a_script_flavor_allocates_from_its_own_family() {
    let harness = harness().await;
    harness.seed_wallet("flavored").await;
    harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();

    let wanted = [
        (ScriptKind::P2pkh, "m/44'/0'/0'/0/0", "1"),
        (ScriptKind::P2shP2wpkh, "m/49'/0'/0'/0/0", "3"),
        (ScriptKind::P2tr, "m/86'/0'/0'/0/0", "bc1p"),
    ];
    for (script, path, leading) in wanted {
        let added = harness.engine.add_address(ChainId::Bitcoin, Some(script), None).await.unwrap();
        assert_eq!(added.script_kind, Some(script));
        assert_eq!(path_of(&added), path, "{script:?}");
        assert!(added.address.starts_with(leading), "{}", added.address);
        assert_eq!(added.derivation_index, Some(0), "{script:?} starts its own count");
    }

    let native =
        harness.engine.add_address(ChainId::Bitcoin, Some(ScriptKind::P2wpkh), None).await.unwrap();
    assert_eq!(path_of(&native), "m/84'/0'/0'/0/1");
}

#[tokio::test]
async fn a_flavor_the_chain_does_not_have_is_refused() {
    let harness = harness().await;
    harness.seed_wallet("flavored").await;

    let refused =
        harness.engine.add_address(ChainId::Dogecoin, Some(ScriptKind::P2wpkh), None).await;
    assert!(
        matches!(refused, Err(CoreError::InvalidInput { ref detail })
            if detail == "Dogecoin does not support this address type."),
        "dogecoin has no segwit family: {refused:?}"
    );
    let refused =
        harness.engine.add_address(ChainId::Ethereum, Some(ScriptKind::P2wpkh), None).await;
    assert!(
        matches!(refused, Err(CoreError::InvalidInput { ref detail })
            if detail == "Ethereum addresses do not have a script type."),
        "an account chain has no script flavors: {refused:?}"
    );
    let refused = harness.engine.add_address(ChainId::Monero, Some(ScriptKind::P2tr), None).await;
    assert!(
        matches!(refused, Err(CoreError::InvalidInput { ref detail })
            if detail == "Monero addresses do not have a script type."),
        "neither does monero: {refused:?}"
    );

    harness.engine.add_address(ChainId::Litecoin, None, None).await.unwrap();
    harness.engine.add_address(ChainId::Ethereum, None, None).await.unwrap();
    harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
}

/// Solana's family is `m/44'/501'/i'/0'`, so the last component never changes.
#[tokio::test]
async fn each_solana_address_reports_the_index_its_family_varies() {
    let harness = harness().await;
    harness.seed_wallet("solana").await;
    let first = harness.engine.add_address(ChainId::Solana, None, None).await.unwrap();
    let second = harness.engine.add_address(ChainId::Solana, None, None).await.unwrap();
    assert_eq!(path_of(&second), "m/44'/501'/1'/0'");
    assert_eq!((first.derivation_index, second.derivation_index), (Some(0), Some(1)));
}

#[tokio::test]
async fn a_named_path_is_derived_as_asked() {
    let harness = harness().await;
    harness.seed_wallet("named").await;
    let path = DerivationPath::new("m/84'/0'/0'/0/7");
    let added = harness.engine.add_address_at(ChainId::Bitcoin, &path, None, None).await.unwrap();
    assert_eq!(added.source, KeySource::Derived { path });
    assert_eq!(added.script_kind, Some(ScriptKind::P2wpkh));
    assert_eq!(added.derivation_index, Some(7));
}

#[tokio::test]
async fn a_removed_address_is_the_next_one_handed_out_again() {
    let harness = harness().await;
    harness.seed_wallet("removed").await;
    let mut added = Vec::new();
    for _ in 0..3 {
        added.push(harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap());
    }
    let removed = added[1].clone();
    harness.engine.delete_address(removed.id).await.unwrap();
    assert_eq!(harness.engine.list_addresses(Some(ChainId::Bitcoin)).await.unwrap().len(), 2);

    let again = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    assert_eq!(again.address, removed.address);
    assert_eq!(again.derivation_index, Some(1));
    assert_ne!(again.id, removed.id, "a re-derived address is a new row");

    harness.engine.delete_address(again.id).await.unwrap();
    let path = DerivationPath::new(path_of(&removed));
    let at_path = harness.engine.add_address_at(ChainId::Bitcoin, &path, None, None).await.unwrap();
    assert_eq!(at_path.address, removed.address);
}

#[tokio::test]
async fn adding_an_address_twice_is_a_conflict() {
    let harness = harness().await;
    harness.seed_wallet("dupes").await;
    let path = DerivationPath::new("m/86'/0'/0'/0/3");
    harness.engine.add_address_at(ChainId::Bitcoin, &path, None, None).await.unwrap();
    let again = harness.engine.add_address_at(ChainId::Bitcoin, &path, None, None).await;
    assert!(matches!(again, Err(CoreError::AlreadyExists { .. })), "{again:?}");
}

#[tokio::test]
async fn monero_hands_out_the_account_address_then_subaddresses() {
    let harness = harness().await;
    harness.seed_wallet("monero").await;

    let primary = harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    assert_eq!(primary.source, KeySource::Subaddress { major: 0, minor: 0 });
    assert!(primary.address.starts_with('4'), "{}", primary.address);

    let second = harness
        .engine
        .add_address(ChainId::Monero, None, Some(String::from("tips")))
        .await
        .unwrap();
    assert_eq!(second.source, KeySource::Subaddress { major: 0, minor: 1 });
    assert!(second.address.starts_with('8'), "{}", second.address);
    assert_eq!(second.label.as_deref(), Some("tips"));

    let third = harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    assert_eq!(third.source, KeySource::Subaddress { major: 0, minor: 2 });

    let refused = harness
        .engine
        .add_address_at(ChainId::Monero, &DerivationPath::new("m/44'/128'/0'"), None, None)
        .await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
}

/// trezor-firmware's `tests/device_tests/monero/test_getaddress.py`. Trezor is the one other
/// wallet that opens the same Monero account from the same words.
#[tokio::test]
async fn a_seed_phrase_opens_the_monero_account_a_trezor_opens() {
    const PHRASE: &str =
        "alcohol woman abuse must during monitor noble actual mixed trade anger aisle";
    let harness = harness().await;
    harness
        .engine
        .import_seed_wallet(
            "trezor",
            WalletColor::default(),
            secret(PASSWORD),
            SecretText::new(PHRASE.to_owned()),
            PassphraseInput::None,
            None,
        )
        .await
        .unwrap();
    let primary = harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    assert_eq!(
        primary.address,
        "4Ahp23WfMrMFK3wYL2hLWQFGt87ZTeRkufS6JoQZu6MEFDokAQeGWmu9MA3GFq1yVLSJQbKJqVAn9F9DLYGpRzRAEXqAXKM"
    );
}

#[tokio::test]
async fn bug_a_restored_wallet_lists_every_subaddress_it_was_paid_on() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    harness.seed_wallet("restored").await;
    let state = harness.builder.state(ChainId::Monero);
    *state.unlisted.lock() = vec![(0, 1..=3), (2, 0..=1)];
    harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    harness.engine.sync_now(Some(ChainId::Monero)).await.unwrap();

    let expected = [(0, 0), (0, 1), (0, 2), (0, 3), (2, 0), (2, 1)];
    let listed = async || {
        let rows = harness.engine.list_addresses(Some(ChainId::Monero)).await.unwrap();
        let mut sources: Vec<(u32, u32)> = rows
            .into_iter()
            .map(|row| {
                let KeySource::Subaddress { major, minor } = row.source else {
                    panic!("{:?} is no subaddress", row.source);
                };
                (major, minor)
            })
            .collect();
        sources.sort_unstable();
        sources
    };
    // The rows a pass adds are in the watch set of the next one.
    let watches_them_all = async {
        while state.last_watch_set.lock().len() < expected.len() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    let is_watched = timeout(Duration::from_secs(10), watches_them_all).await.is_ok();
    assert_eq!(
        listed().await,
        expected,
        "expected rows for the subaddresses the scan found coins on, and for those below them"
    );
    assert!(is_watched, "the next pass starts at once, so their balances show");
}

#[tokio::test]
async fn a_new_subaddress_widens_the_scanner_window() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    harness.seed_wallet("scanning").await;

    harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    let state = harness.builder.state(ChainId::Monero);
    assert_eq!(*state.windows.lock(), [(0, 0), (0, 1)]);
}

#[tokio::test]
async fn bug_the_address_that_gets_all_change_stays_while_the_account_is_in_use() {
    let harness = harness().await;
    harness.seed_wallet("monero").await;
    let engine = &harness.engine;
    let primary = engine.add_address(ChainId::Monero, None, None).await.unwrap();
    let other = engine.add_address(ChainId::Monero, None, None).await.unwrap();
    let is_refused = async || match engine.delete_address(primary.id).await {
        Err(CoreError::InvalidInput { detail }) => detail.contains("change of every payment"),
        outcome => panic!("{outcome:?}"),
    };
    assert!(is_refused().await, "the account has another address");
    engine.delete_address(other.id).await.unwrap();

    let asset = AssetId::Native(ChainId::Monero);
    for units in [5, 0] {
        let update = BalanceUpdate::new(primary.id, asset, Amount::from_base_units(units));
        let events = test_util::event_sink(engine);
        events.emit(WalletEvent::BalanceChanged(update)).await;
        test_util::settled(engine).await;
        if units > 0 {
            assert!(is_refused().await, "it has a balance");
        }
    }
    engine.delete_address(primary.id).await.unwrap();
}

#[tokio::test]
async fn a_removed_subaddress_is_the_next_one_handed_out_again() {
    let harness = harness().await;
    harness.seed_wallet("monero").await;
    let mut added = Vec::new();
    for _ in 0..3 {
        added.push(harness.engine.add_address(ChainId::Monero, None, None).await.unwrap());
    }
    let removed = added[1].clone();
    harness.engine.delete_address(removed.id).await.unwrap();

    let again = harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    assert_eq!(again.source, KeySource::Subaddress { major: 0, minor: 1 });
    assert_eq!(again.address, removed.address);
    let next = harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
    assert_eq!(next.source, KeySource::Subaddress { major: 0, minor: 3 });
}

#[tokio::test]
async fn a_standalone_key_round_trips_and_can_be_deleted() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;

    let added = harness
        .engine
        .create_imported_address(ChainId::Bitcoin, Some(ScriptKind::P2wpkh), None)
        .await
        .unwrap();
    let id = added.id;
    assert!(matches!(added.source, KeySource::Imported { .. }));
    assert!(added.address.starts_with("bc1q"), "{}", added.address);

    let exported = harness.engine.export_private_key(id, secret(PASSWORD)).await.unwrap();

    for wrong in ["delete", "DELETE ", ""] {
        let refused = harness.engine.delete_key(id, secret(PASSWORD), wrong).await;
        assert!(matches!(refused, Err(CoreError::ConfirmationRequired { .. })), "{refused:?}");
    }
    let refused = harness.engine.delete_key(id, secret(OTHER_PASSWORD), "DELETE").await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");

    harness.engine.delete_key(id, secret(PASSWORD), "DELETE").await.unwrap();
    assert!(harness.engine.list_addresses(None).await.unwrap().is_empty());

    let key = SecretText::new(exported.as_str().to_owned());
    let script = Some(ScriptKind::P2wpkh);
    let restored =
        harness.engine.import_private_key(ChainId::Bitcoin, key, None, script, None).await.unwrap();
    assert_eq!(restored.address, added.address);
}

#[tokio::test]
async fn a_failed_address_delete_preserves_the_standalone_key() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    let added =
        harness.engine.create_imported_address(ChainId::Ethereum, None, None).await.unwrap();
    harness.clock.set_broken(true);
    let refused = harness.engine.delete_key(added.id, secret(PASSWORD), "DELETE").await;
    assert!(refused.is_err(), "the database could not read the clock for the delete");
    let addresses = harness.engine.list_addresses(None).await.unwrap();
    assert_eq!(addresses, vec![added.clone()]);
    harness.engine.export_private_key(added.id, secret(PASSWORD)).await.unwrap();

    harness.clock.set_broken(false);
    harness.engine.delete_key(added.id, secret(PASSWORD), "DELETE").await.unwrap();
    assert!(harness.engine.list_addresses(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_vault_write_still_removes_the_standalone_address() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("keys").await.wallet;
    let added =
        harness.engine.create_imported_address(ChainId::Ethereum, None, None).await.unwrap();
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    let backup = path.with_extension("backup");
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();

    let refused = harness.engine.delete_key(added.id, secret(PASSWORD), "DELETE").await;
    assert!(refused.is_err(), "the vault could not be rewritten");
    assert!(harness.engine.list_addresses(None).await.unwrap().is_empty());

    fs::remove_dir(&path).unwrap();
    fs::rename(&backup, &path).unwrap();
    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
    assert!(harness.engine.list_addresses(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_re_import_is_refused_without_touching_the_vault() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("keys").await.wallet;
    let added = harness.engine.create_imported_address(ChainId::Bitcoin, None, None).await.unwrap();
    let exported = harness.engine.export_private_key(added.id, secret(PASSWORD)).await.unwrap();
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    let before = fs::read(&path).unwrap();

    let refused = harness
        .engine
        .import_private_key(
            ChainId::Bitcoin,
            SecretText::new(exported.as_str().to_owned()),
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(refused, Err(CoreError::AlreadyExists { .. })), "{refused:?}");
    assert_eq!(fs::read(&path).unwrap(), before, "a refused import rewrote the vault");
}

#[tokio::test]
async fn a_standalone_key_is_only_removed_with_its_key() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    let added =
        harness.engine.create_imported_address(ChainId::Litecoin, None, None).await.unwrap();

    let refused = harness.engine.delete_address(added.id).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
    assert_eq!(harness.engine.list_addresses(None).await.unwrap(), vec![added]);
}

#[tokio::test]
async fn only_a_standalone_key_can_be_deleted() {
    let harness = harness().await;
    harness.seed_wallet("derived").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let refused = harness.engine.delete_key(added.id, secret(PASSWORD), "DELETE").await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
}

#[tokio::test]
async fn bug_a_row_whose_address_is_not_its_key_hides_no_other_address() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Bitcoin]);
    let created = harness.seed_wallet("tampered").await;
    test_util::wait_for_pass(&harness.engine, ChainId::Bitcoin, 0).await;
    let honest = add_synced_address(&harness, ChainId::Bitcoin).await;
    let id = test_util::insert_underived_address(
        &harness.engine,
        created.wallet.id,
        ChainId::Bitcoin,
        "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
        DerivationPath::new("m/86'/0'/0'/0/0"),
        ScriptKind::P2tr,
    )
    .await;

    let engine = &harness.engine;
    assert_eq!(engine.list_addresses(None).await.unwrap(), vec![honest.clone()]);
    let mismatched = engine.list_mismatched_addresses().await.unwrap();
    assert_eq!(mismatched.iter().map(|row| row.id).collect::<Vec<_>>(), [id]);
    run_pass(&harness, ChainId::Bitcoin).await;
    let watched = harness.builder.state(ChainId::Bitcoin).last_watch_set.lock().clone();
    assert_eq!(watched.iter().map(|row| row.id).collect::<Vec<_>>(), [honest.id]);
    let send = TxRequestBuilder::new(
        id,
        "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
        AssetId::Native(ChainId::Bitcoin),
        Amount::from_base_units(1),
    )
    .build();
    let refused = engine.prepare_tx(send).await;
    assert!(
        matches!(refused, Err(CoreError::AddressMismatch { address_id }) if address_id == id),
        "{refused:?}"
    );

    engine.lock_wallet().await;
    engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    engine.delete_address(id).await.unwrap();
    assert!(engine.list_mismatched_addresses().await.unwrap().is_empty());
    assert_eq!(engine.list_addresses(None).await.unwrap(), [honest]);
}

#[tokio::test]
async fn bug_the_last_balance_of_an_address_without_a_key_is_not_counted() {
    const ASSET: AssetId = AssetId::Native(ChainId::Bitcoin);
    let harness = harness().await;
    let wallet_id = harness.seed_wallet("tampered").await.wallet.id;
    let engine = &harness.engine;
    let honest = engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    assert!(engine.list_balances().await.unwrap().is_empty());
    let KeySource::Derived { path } = honest.source.clone() else { panic!("{honest:?}") };
    let keyless_id = test_util::insert_underived_address(
        engine,
        wallet_id,
        ChainId::Bitcoin,
        "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
        path,
        honest.script_kind.unwrap(),
    )
    .await;
    let sink = test_util::event_sink(engine);
    for (address_id, units) in [(honest.id, 5), (keyless_id, 7)] {
        let balance = Amount::from_base_units(units);
        let update = BalanceUpdate::new(address_id, ASSET, balance);
        sink.emit(WalletEvent::BalanceChanged(update)).await;
    }
    test_util::settled(engine).await;

    let balances = engine.list_balances().await.unwrap();
    assert_eq!(balances.iter().map(|row| row.address_id).collect::<Vec<_>>(), [honest.id]);
    let totals = engine.list_balance_totals().await.unwrap();
    let totals: Vec<_> = totals.iter().map(|total| (total.asset, total.amount)).collect();
    assert_eq!(totals, [(ASSET, Amount::from_base_units(5))]);
}

/// The first derived row used to be what told a wrong passphrase.
#[tokio::test]
async fn bug_a_damaged_row_never_reads_as_a_wrong_passphrase() {
    for (policy, passphrase) in [
        ("none", PassphraseInput::None),
        ("stored", stored("eleven marmots")),
        ("prompt", prompt("eleven marmots")),
    ] {
        let harness = harness().await;
        let created = harness.seed_wallet_with("damaged", passphrase).await;
        test_util::insert_underived_address(
            &harness.engine,
            created.wallet.id,
            ChainId::Bitcoin,
            "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
            DerivationPath::new("m/86'/0'/0'/0/0"),
            ScriptKind::P2tr,
        )
        .await;
        harness.engine.lock_wallet().await;
        let supplied = SecretText::new("eleven marmots".to_owned());
        let opened =
            harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), Some(supplied)).await;
        assert!(opened.is_ok(), "{policy}: {opened:?}");
    }
}

#[tokio::test]
async fn bug_a_row_whose_key_is_lost_can_be_deleted_and_hides_no_other_address() {
    let harness = harness().await;
    let wallet = harness.seed_wallet("keys").await.wallet;
    let (engine, id) = (&harness.engine, wallet.id);
    let path = test_util::vault_path(harness.scratch.path(), id);
    let kept = engine.create_imported_address(ChainId::Solana, None, None).await.unwrap();
    let before = fs::read(&path).unwrap();
    let lost = engine.create_imported_address(ChainId::Solana, None, None).await.unwrap();
    engine.lock_wallet().await;
    // A power cut can take back the vault's last write and leave the row that followed it.
    fs::write(&path, before).unwrap();

    engine.unlock_wallet(id, secret(PASSWORD), None).await.unwrap();
    assert_eq!(engine.list_addresses(Some(ChainId::Solana)).await.unwrap(), vec![kept.clone()]);
    assert_eq!(engine.list_mismatched_addresses().await.unwrap(), vec![lost.clone()]);
    engine.delete_key(lost.id, secret(PASSWORD), "DELETE").await.expect_err("there is no key");
    engine.delete_address(lost.id).await.unwrap();
    assert!(engine.list_mismatched_addresses().await.unwrap().is_empty());
    let refused = engine.delete_address(kept.id).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
}

#[tokio::test]
async fn an_address_of_another_wallet_is_not_found() {
    let harness = harness().await;
    harness.seed_wallet("first").await;
    let theirs = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    harness.engine.lock_wallet().await;
    harness.seed_wallet("second").await;

    let refused = harness.engine.get_xpub_for_address(theirs.id).await;
    assert!(matches!(refused, Err(CoreError::NotFound { .. })), "{refused:?}");
}

/// BIP-84's account, wallet-core's `HDWallet.ExtendedKeys` for BIP-44 and BIP-49, and BIP-86's
/// account in a descriptor, all of the all-abandon phrase.
#[tokio::test]
async fn bug_an_account_key_says_which_addresses_other_wallets_should_watch() {
    let harness = harness().await;
    import(&harness, TEST_PHRASE, PassphraseInput::None).await;
    let engine = &harness.engine;
    for (script, account_key) in [
        (
            ScriptKind::P2wpkh,
            "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs",
        ),
        (
            ScriptKind::P2shP2wpkh,
            "ypub6Ww3ibxVfGzLrAH1PNcjyAWenMTbbAosGNB6VvmSEgytSER9azLDWCxoJwW7Ke7icmizBMXrzBx9979FfaHxHcrArf3zbeJJJUZPf663zsP",
        ),
        (
            ScriptKind::P2pkh,
            "xpub6BosfCnifzxcFwrSzQiqu2DBVTshkCXacvNsWGYJVVhhawA7d4R5WSWGFNbi8Aw6ZRc1brxMyWMzG3DSSSSoekkudhUd9yLb6qx39T9nMdj",
        ),
        (
            ScriptKind::P2tr,
            "tr([73c5da0a/86'/0'/0']xpub6BgBgsespWvERF3LHQu6CnqdvfEvtMcQjYrcRzx53QJjSxarj2afYWcLteoGVky7D3UKDP9QyrLprQ3VCECoY49yfdDEHGCtMMj92pReUsQ/<0;1>/*)#kjk9q86c",
        ),
    ] {
        let added = engine.add_address(ChainId::Bitcoin, Some(script), None).await.unwrap();
        let shown = engine.get_xpub_for_address(added.id).await.unwrap();
        assert_eq!(shown.as_deref(), Some(account_key), "{script:?}");
    }

    let at_path = engine.get_xpub(&DerivationPath::new("m/84'/0'/0'")).await.unwrap();
    assert!(at_path.starts_with("xpub"), "a path names no address type: {at_path}");
}

/// wallet-core's Litecoin, Bitcoin Cash, Zcash, and Bitcoin `DeriveAddress` tests.
#[tokio::test]
async fn a_fifteen_word_phrase_gives_the_published_addresses_of_four_chains() {
    const PHRASE: &str = "ripple scissors kick mammal hire column oak again sun offer wealth \
                          tomorrow wagon turn fatal";
    for (passphrase, published) in [
        (
            PassphraseInput::Stored { value: SecretText::new("TREZOR".to_owned()) },
            &[
                (
                    ChainId::Litecoin,
                    "m/84'/2'/0'/0/4",
                    "ltc1qcgnevr9rp7aazy62m4gen0tfzlssa52axwytt6",
                ),
                (
                    ChainId::Litecoin,
                    "m/84'/2'/0'/0/11",
                    "ltc1qy072y8968nzp6mz3j292h8lp72d678fcmms6vl",
                ),
                (
                    ChainId::BitcoinCash,
                    "m/44'/145'/0'/0/2",
                    "bitcoincash:qq4cm0hcc4trsj98v425f4ackdq7h92rsy6zzstrgy",
                ),
                (ChainId::Zcash, "m/44'/133'/0'/0/5", "t1TWk2mmvESDnE4dmCfT7MQ97ij6ZqLpNVU"),
            ][..],
        ),
        (
            PassphraseInput::None,
            &[
                (ChainId::Bitcoin, "m/84'/0'/0'/0/0", "bc1qpsp72plnsqe6e2dvtsetxtww2cz36ztmfxghpd"),
                (ChainId::Bitcoin, "m/44'/0'/0'/0/0", "1GVb4mfQrvymPLz7zeZ3LnQ8sFv3NedZXe"),
            ],
        ),
    ] {
        let harness = harness().await;
        import(&harness, PHRASE, passphrase).await;
        for &(chain, path, address) in published {
            let path = DerivationPath::new(path);
            let added = harness.engine.add_address_at(chain, &path, None, None).await.unwrap();
            assert_eq!(added.address, address, "{chain:?} at {path:?}");
        }
    }
}

#[tokio::test]
async fn a_standalone_address_has_no_xpub() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    let added = harness.engine.create_imported_address(ChainId::Bitcoin, None, None).await.unwrap();
    assert_eq!(harness.engine.get_xpub_for_address(added.id).await.unwrap(), None);
}

#[tokio::test]
async fn labels_are_set_and_cleared() {
    let harness = harness().await;
    harness.seed_wallet("labeled").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let id = added.id;

    let labeled =
        harness.engine.set_address_label(id, Some(String::from("savings"))).await.unwrap();
    assert_eq!(labeled.label.as_deref(), Some("savings"));
    let cleared = harness.engine.set_address_label(id, None).await.unwrap();
    assert_eq!(cleared.label, None);
}

#[tokio::test]
async fn bug_an_index_whose_address_is_already_imported_is_stepped_over() {
    const CHAIN: ChainId = ChainId::Ethereum;
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let second = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let exported = harness.engine.export_private_key(second.id, secret(PASSWORD)).await.unwrap();
    harness.engine.delete_address(second.id).await.unwrap();
    let key = SecretText::new(exported.as_str().to_owned());
    let imported = harness.engine.import_private_key(CHAIN, key, None, None, None).await.unwrap();
    assert_eq!(imported.address, second.address);

    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    assert_eq!(added.derivation_index, Some(2));
}
