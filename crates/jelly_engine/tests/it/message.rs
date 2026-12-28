use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{ChainId, CoreError, ScriptKind, SecretText, WalletColor};
use jelly_engine::PassphraseInput;

use crate::common::{Harness, OTHER_PASSWORD, PASSWORD, harness, secret};

const TEXT: &str = "This is an example of a signed message.";

/// The phrase of Trezor's device tests.
async fn trezor() -> Harness {
    let harness = harness().await;
    let phrase = SecretText::new("all ".repeat(12).trim_end().to_owned());
    harness
        .engine
        .import_seed_wallet(
            "trezor",
            WalletColor::default(),
            secret(PASSWORD),
            phrase,
            PassphraseInput::None,
            None,
        )
        .await
        .expect("the wallet imports");
    harness
}

fn sign<'a>(
    harness: &'a Harness,
    address_id: i64,
    text: &str,
    password: &str,
) -> impl Future<Output = Result<String, CoreError>> + 'a {
    harness.engine.sign_message(address_id, text.to_owned(), secret(password))
}

/// Electrum's `test_bitcoin.py` has the two signatures from Trezor's tests.
#[tokio::test]
async fn a_stored_address_signs_as_a_trezor_does() {
    let harness = trezor().await;
    for (script, address, signature) in [
        (
            ScriptKind::P2shP2wpkh,
            "3L6TyTisPBmrDAj6RoKmDzNnj4eQi54gD2",
            "23744de4516fac5c140808015664516a32fead94de89775cec7e24dbc24fe133075ac09301c4cc8e197bea4b6481661d5b8e9bf19d8b7b8a382ecdb53c2ee0750d",
        ),
        (
            ScriptKind::P2wpkh,
            "bc1qannfxke2tfd4l7vhepehpvt05y83v3qsf6nfkk",
            "28b55d7600d9e9a7e2a49155ddf3cfdb8e796c207faab833010fa41fb7828889bc47cf62348a7aaa0923c0832a589fab541e8f12eb54fb711c90e2307f0f66b194",
        ),
    ] {
        let added = harness.engine.add_address(ChainId::Bitcoin, Some(script), None).await.unwrap();
        assert_eq!(added.address, address);
        let signed = sign(&harness, added.id, TEXT, PASSWORD).await.unwrap();
        assert_eq!(signed, BASE64.encode(hex::decode(signature).unwrap()));
    }
}

#[tokio::test]
async fn a_message_needs_the_password_a_text_and_an_address_that_can_sign() {
    let harness = trezor().await;
    let engine = &harness.engine;
    let native = engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let refused = sign(&harness, native.id, TEXT, OTHER_PASSWORD).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    let refused = sign(&harness, native.id, "", PASSWORD).await;
    assert!(matches!(refused, Err(CoreError::InvalidInput { .. })), "{refused:?}");

    let taproot = Some(ScriptKind::P2tr);
    let taproot = engine.add_address(ChainId::Bitcoin, taproot, None).await.unwrap();
    let solana = engine.add_address(ChainId::Solana, None, None).await.unwrap();
    let ton = engine.add_address(ChainId::Ton, None, None).await.unwrap();
    for (address_id, message) in [
        (
            taproot.id,
            "Jelly cannot sign messages with taproot addresses. Use an address of another type.",
        ),
        (solana.id, "Jelly cannot sign messages with Solana addresses."),
        (ton.id, "Jelly cannot sign messages with TON addresses."),
    ] {
        let refused = sign(&harness, address_id, TEXT, PASSWORD).await.unwrap_err();
        assert_eq!(refused.to_string(), message);
    }

    engine.lock_wallet().await;
    let refused = sign(&harness, native.id, TEXT, PASSWORD).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
}
