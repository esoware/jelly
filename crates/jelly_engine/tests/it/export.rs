use jelly_core::{ChainId, CoreError, ScriptKind, TxId};
use jelly_engine::PassphraseInput;

use crate::common::{OTHER_PASSWORD, PASSWORD, harness, prompt, secret, stored};

#[tokio::test]
async fn every_secret_export_re_authenticates() {
    let harness = harness().await;
    let created = harness.seed_wallet("exports").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let id = added.id;

    let refused = harness.engine.export_seed_phrase(secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let refused = harness.engine.export_seed_passphrase(secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let refused = harness.engine.export_seed_entropy_hex(secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let refused = harness.engine.export_account_seed(ChainId::Monero, secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let refused =
        harness.engine.export_account_view_key(ChainId::Monero, secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let refused = harness.engine.export_private_key(id, secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");

    let phrase = harness.engine.export_seed_phrase(secret(PASSWORD)).await.unwrap();
    assert_eq!(phrase.as_str(), created.phrase.as_str());

    let entropy = harness.engine.export_seed_entropy_hex(secret(PASSWORD)).await.unwrap();
    assert_eq!(entropy.len(), 32);
    assert!(is_hex(&entropy));

    let monero =
        harness.engine.export_account_seed(ChainId::Monero, secret(PASSWORD)).await.unwrap();
    assert_eq!(monero.split_whitespace().count(), 25);

    let key = harness.engine.export_private_key(id, secret(PASSWORD)).await.unwrap();
    assert!(key.starts_with('K') || key.starts_with('L'), "{}", key.as_str());
}

#[tokio::test]
async fn an_export_needs_an_open_wallet() {
    let harness = harness().await;
    harness.seed_wallet("locked").await;
    harness.engine.lock_wallet().await;

    let refused = harness.engine.export_seed_phrase(secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
    let refused = harness.engine.export_seed_passphrase(secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
}

#[tokio::test]
async fn a_stored_passphrase_exports_unchanged_after_reopening_and_password_rotation() {
    const PASSPHRASE: &str = "  eleven\t marmots\n\u{e9}\u{301}  ";

    let harness = harness().await;
    let created = harness.seed_wallet_with("stored", stored(PASSPHRASE)).await;
    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();

    let passphrase = harness.engine.export_seed_passphrase(secret(PASSWORD)).await.unwrap();
    assert_eq!(passphrase.as_str(), PASSPHRASE);

    harness.engine.change_password(secret(PASSWORD), secret(OTHER_PASSWORD)).await.unwrap();
    let refused = harness.engine.export_seed_passphrase(secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let passphrase = harness.engine.export_seed_passphrase(secret(OTHER_PASSWORD)).await.unwrap();
    assert_eq!(passphrase.as_str(), PASSPHRASE);
}

#[tokio::test]
async fn a_passphrase_that_is_not_stored_cannot_be_exported() {
    let harness = harness().await;
    for (name, passphrase) in
        [("no passphrase", PassphraseInput::None), ("prompted", prompt("eleven marmots"))]
    {
        harness.seed_wallet_with(name, passphrase).await;

        let refused = harness.engine.export_seed_passphrase(secret(PASSWORD)).await;
        assert!(matches!(refused, Err(CoreError::NotFound { .. })), "{refused:?}");
        harness.engine.lock_wallet().await;
    }
}

#[tokio::test]
async fn an_imported_key_exports_in_the_chain_encoding() {
    let harness = harness().await;
    harness.seed_wallet("keys").await;
    let evm = harness.engine.create_imported_address(ChainId::Ethereum, None, None).await.unwrap();
    let solana = harness.engine.create_imported_address(ChainId::Solana, None, None).await.unwrap();
    let litecoin = harness
        .engine
        .create_imported_address(ChainId::Litecoin, Some(ScriptKind::P2wpkh), None)
        .await
        .unwrap();

    let evm_key = harness.engine.export_private_key(evm.id, secret(PASSWORD)).await.unwrap();
    assert_eq!(evm_key.len(), 64);
    assert!(is_hex(&evm_key));

    let solana_key = harness.engine.export_private_key(solana.id, secret(PASSWORD)).await.unwrap();
    assert!(solana_key.len() > 64, "{}", solana_key.as_str());

    let litecoin_key =
        harness.engine.export_private_key(litecoin.id, secret(PASSWORD)).await.unwrap();
    assert!(litecoin_key.starts_with('T'), "{}", litecoin_key.as_str());
}

#[tokio::test]
async fn bug_a_monero_address_exports_no_key_because_none_opens_it_elsewhere() {
    let harness = harness().await;
    harness.seed_wallet("monero").await;
    for name in ["the primary address", "a subaddress"] {
        let added = harness.engine.add_address(ChainId::Monero, None, None).await.unwrap();
        let exported = harness.engine.export_private_key(added.id, secret(PASSWORD)).await;
        assert!(
            matches!(exported, Err(CoreError::Unsupported(_))),
            "expected no key for {name}, since only the account's 25 words restore it"
        );
    }
    let words =
        harness.engine.export_account_seed(ChainId::Monero, secret(PASSWORD)).await.unwrap();
    assert_eq!(words.split(' ').count(), 25);
}

#[tokio::test]
async fn only_monero_has_a_view_key_to_export() {
    let harness = harness().await;
    harness.seed_wallet("monero").await;
    let engine = &harness.engine;
    let key = engine.export_account_view_key(ChainId::Monero, secret(PASSWORD)).await.unwrap();
    assert!(key.len() == 64 && is_hex(&key), "32 bytes in hex");
    let refused = engine.export_account_view_key(ChainId::Bitcoin, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
}

fn is_hex(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_of_a_payment_is_exported_only_with_the_password() {
    const KEY: &str = "5e5e5e";
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    harness.seed_wallet("payments").await;
    let sent = TxId::new(ChainId::Monero, "ab".repeat(32));
    *harness.builder.state(ChainId::Monero).tx_key.lock() = Some((sent.clone(), KEY));

    let refused = harness.engine.export_tx_key(&sent, secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let key = harness.engine.export_tx_key(&sent, secret(PASSWORD)).await.unwrap();
    assert_eq!(key.as_str(), KEY);

    let other = TxId::new(ChainId::Monero, "cd".repeat(32));
    let refused = harness.engine.export_tx_key(&other, secret(PASSWORD)).await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail })
            if detail == "Jelly has no key for this payment. Another wallet sent it, or a version \
                          of Jelly that did not keep keys."),
        "{refused:?}"
    );

    harness.engine.lock_wallet().await;
    let refused = harness.engine.export_tx_key(&sent, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
}
