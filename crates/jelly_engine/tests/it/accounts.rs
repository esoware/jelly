use std::fs;
use std::sync::Arc;

use jelly_core::{ChainId, CoreError, PhraseLength, WalletColor};
use jelly_engine::{AccountInput, AccountPreview, CreatedWallet, PassphraseInput, test_util};
use jelly_keypair::test_util::TEST_PHRASE;

use crate::common::{Harness, OTHER_PASSWORD, PASSWORD, harness, harness_in, secret, stored};

const CHAIN: ChainId = ChainId::Monero;

/// The seed and its keys are from monero's `tests/functional_tests/wallet.py`.
const SEED: &str = "velvet lymph giddy number token physics poetry unquoted nibs useful sabotage \
                    limits benches lifestyle eden nitrogen anvil fewest avoid batch vials washing \
                    fences goat unquoted";
const ADDRESS: &str = "42ey1afDFnn4886T7196doS9GPMzexD9gXpsZJDwVjeRVdFCSoHnv7KPbBeGpzJBzHRCAs9UxqeoyFQMYbqSWYTfJJQAWDm";
const VIEW_KEY: &str = "49774391fa5e8d249fc2c5b45dadef13534bf2483dede880dac88f061e809100";

/// From the tests of the `polyseed` crate, made in December 2021.
const POLYSEED: &str = "raven tail swear infant grief assist regular lamp duck valid someone \
                        little harsh puppy airport language";
const POLYSEED_BIRTHDAY: i64 = 1_638_397_746;

/// From July 2026, which the test clock hasn't reached.
const LATER_POLYSEED: &str = "pulse tone truth head invite orphan sock wet crumble oven price \
                              corn pilot antenna luxury strategy";

async fn preview(
    harness: &Harness,
    words: &str,
    passphrase: Option<&str>,
) -> Result<AccountPreview, CoreError> {
    harness.engine.preview_account(CHAIN, secret(words), passphrase.map(secret)).await
}

async fn account(harness: &Harness, words: &str, passphrase: Option<&str>) -> AccountInput {
    let address = preview(harness, words, passphrase).await.expect("a seed").address;
    AccountInput { chain: CHAIN, words: secret(words), passphrase: passphrase.map(secret), address }
}

async fn create(
    harness: &Harness,
    passphrase: PassphraseInput,
    account: AccountInput,
) -> Result<CreatedWallet, CoreError> {
    let (color, words) = (WalletColor::default(), PhraseLength::Twelve);
    harness
        .engine
        .create_seed_wallet("savings", color, secret(PASSWORD), words, passphrase, Some(account))
        .await
}

async fn exported_seed(harness: &Harness) -> String {
    let exported = harness.engine.export_account_seed(CHAIN, secret(PASSWORD)).await;
    exported.expect("the account's words").to_string()
}

async fn assert_opens_the_imported_account(harness: &Harness) {
    let engine = &harness.engine;
    let added = engine.add_address(CHAIN, None, None).await.expect("an address");
    assert_eq!(added.address, ADDRESS, "the wallet's own primary address");
    assert_eq!(exported_seed(harness).await, SEED, "its 25 words");
    let view_key = engine.export_account_view_key(CHAIN, secret(PASSWORD)).await;
    assert_eq!(view_key.expect("a view key").as_str(), VIEW_KEY, "its view key");
    let imported = engine.list_imported_accounts().await.expect("an open wallet");
    assert_eq!(imported, [CHAIN], "the phrase doesn't restore it");
    let unlisted = engine.list_unlisted_keys().await.expect("an open wallet");
    assert!(unlisted.is_empty(), "it is no standalone key: {unlisted:?}");
    let request = harness.builder.last_request();
    assert!(request.imported_accounts.contains(&CHAIN), "the adapter learns where it came from");
    let key = request.account_key(CHAIN).expect("the adapter gets the account");
    let address = jelly_chains::chains().entry(CHAIN).address(key, None);
    assert_eq!(address.expect("a reduced key"), ADDRESS, "the adapter scans the same account");
}

#[tokio::test]
async fn a_preview_shows_the_account_and_saves_nothing() {
    let harness = harness().await;
    let shown = preview(&harness, SEED, None).await.unwrap();
    assert_eq!(shown, AccountPreview { address: ADDRESS.to_owned(), birthday_unix_secs: None });
    let offset = preview(&harness, SEED, Some("abc")).await.unwrap();
    assert_ne!(offset.address, ADDRESS, "every passphrase opens an account");
    let dated = preview(&harness, POLYSEED, None).await.unwrap();
    assert_eq!(dated.birthday_unix_secs, Some(POLYSEED_BIRTHDAY));

    let refused = preview(&harness, TEST_PHRASE, None).await;
    assert!(matches!(refused, Err(CoreError::InvalidInput { .. })), "{refused:?}");
    let refused = harness.engine.preview_account(ChainId::Bitcoin, secret(SEED), None).await;
    assert!(matches!(refused, Err(CoreError::InvalidInput { .. })), "{refused:?}");

    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    assert!(!test_util::vault_path(harness.scratch.path(), 1).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_account_replaces_the_derived_one_and_stays() {
    let harness = harness().await;
    let engine = &harness.engine;
    let input = account(&harness, SEED, None).await;
    let created = create(&harness, stored("eleven marmots"), input).await.unwrap();
    assert_opens_the_imported_account(&harness).await;
    assert_eq!(
        engine.export_seed_phrase(secret(PASSWORD)).await.unwrap().as_str(),
        created.phrase.as_str(),
        "the other chains still come from the phrase"
    );

    engine.change_password(secret(PASSWORD), secret(OTHER_PASSWORD)).await.unwrap();
    engine.lock_wallet().await;
    engine.unlock_wallet(created.wallet.id, secret(OTHER_PASSWORD), None).await.unwrap();
    engine.change_password(secret(OTHER_PASSWORD), secret(PASSWORD)).await.unwrap();
    let listed = engine.list_addresses(Some(CHAIN)).await.unwrap();
    assert_eq!(listed.iter().map(|row| row.address.as_str()).collect::<Vec<_>>(), [ADDRESS]);
    engine.delete_address(listed[0].id).await.unwrap();
    assert_opens_the_imported_account(&harness).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restored_wallet_takes_an_account_with_its_offset_passphrase() {
    let harness = harness().await;
    let engine = &harness.engine;
    let input = account(&harness, SEED, Some("abc")).await;
    let address = input.address.clone();
    let color = WalletColor::default();
    engine
        .import_seed_wallet(
            "restored",
            color,
            secret(PASSWORD),
            secret(TEST_PHRASE),
            PassphraseInput::None,
            Some(input),
        )
        .await
        .unwrap();
    assert_eq!(engine.add_address(CHAIN, None, None).await.unwrap().address, address);
    let exported = exported_seed(&harness).await;
    let without_passphrase = preview(&harness, &exported, None).await.unwrap();
    assert_eq!(without_passphrase.address, address, "the exported words need no passphrase");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_account_is_scanned_from_its_own_birthday() {
    let harness = harness().await;
    // 90 days before December 2021.
    for (words, height) in [(POLYSEED, Some(2_439_279)), (SEED, None), (LATER_POLYSEED, None)] {
        let input = account(&harness, words, None).await;
        let created = create(&harness, PassphraseInput::None, input).await.unwrap();
        assert_eq!(created.wallet.restore_heights.get(&CHAIN).copied(), height, "{words}");
        let request = harness.builder.last_request();
        assert_eq!(request.restore_heights.get(&CHAIN).copied(), height, "{words}");
    }
    let shown = preview(&harness, LATER_POLYSEED, None).await.unwrap();
    assert_eq!(shown.birthday_unix_secs, None, "a clock was wrong");
}

#[tokio::test]
async fn an_account_is_refused_unless_its_address_was_seen() {
    let harness = harness().await;
    let input = AccountInput {
        passphrase: Some(secret("abd")),
        ..account(&harness, SEED, Some("abc")).await
    };
    let printed = format!("{input:?}");
    assert!(!printed.contains("velvet") && !printed.contains("abd"), "{printed}");
    let refused = create(&harness, PassphraseInput::None, input).await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail })
            if detail == "The account's words or passphrase have changed. Check its address again."),
        "{refused:?}"
    );
    assert!(harness.engine.list_wallets().await.unwrap().is_empty());
    assert!(!test_util::vault_path(harness.scratch.path(), 1).exists());
}

#[tokio::test]
async fn an_imported_account_opens_again_after_the_database_is_lost() {
    let harness = harness().await;
    let input = account(&harness, SEED, None).await;
    let id = create(&harness, PassphraseInput::None, input).await.unwrap().wallet.id;
    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    fs::remove_file(scratch.path().join("jelly.sqlite")).unwrap();

    let harness = harness_in(test_util::config(), scratch, keystore).await;
    harness.engine.unlock_wallet(id, secret(PASSWORD), None).await.unwrap();
    assert_opens_the_imported_account(&harness).await;
}

#[tokio::test]
async fn a_derived_account_is_not_listed_as_an_imported_one() {
    let harness = harness().await;
    harness.seed_wallet("plain").await;
    assert!(harness.engine.list_imported_accounts().await.unwrap().is_empty());
    assert!(harness.builder.last_request().imported_accounts.is_empty());
}
