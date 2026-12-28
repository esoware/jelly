use std::fs;
use std::slice::from_ref;

use alloy::consensus::SignableTransaction as _;
use alloy::consensus::TxEip1559;
use alloy::hex;
use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, KeyKind, TokenId, TxPayload, UnsignedTx,
    test_util::{key_material as fill_key, key_material_of},
};
use jelly_evm::Method;
use serde_json::Value;

use crate::common::{
    Answer, ETH, GWEI, Harness, OTHER_KEY, PEER, Setup, TEST_KEY, key_material, payment, pinned,
    usdt, watched, word,
};

fn vectors() -> Value {
    let path = format!("{}/tests/vectors/signing.json", env!("CARGO_MANIFEST_DIR"));
    let text = fs::read_to_string(&path).expect("the signing vectors read");
    serde_json::from_str(&text).expect("the signing vectors are json")
}

async fn signer_wallet(token_units: Option<u128>) -> Harness {
    let harness = Harness::signer(Setup::default(), 0).await;
    if let Some(units) = token_units {
        harness.node.always(Method::Call, Answer::ok(&word(units)));
    }
    harness
}

/// The native transfer `signing.json` pins.
async fn native_build(harness: &Harness) -> UnsignedTx {
    harness.adapter.build_tx(&payment(PEER, 7)).await.expect("the payment builds")
}

/// The USDT transfer `signing.json` pins.
async fn usdt_build(harness: &Harness) -> UnsignedTx {
    let mut request = pinned(PEER, usdt(), 2_500_000, 40 * GWEI, 2 * GWEI, 65_000);
    request.nonce = Some(12);
    harness.adapter.build_tx(&request).await.expect("the token transfer builds")
}

/// The DAI transfer `signing.json` pins.
async fn dai_build(harness: &Harness) -> UnsignedTx {
    let payee = "0x5322b34c88ed0691971bf52a7047448f0f4efc84";
    let dai = AssetId::Token(TokenId::DaiErc20.into());
    let mut request = pinned(payee, dai, 2 * ETH, 3 * GWEI, 2 * GWEI, 78_009);
    request.nonce = Some(0);
    harness.adapter.build_tx(&request).await.expect("the token transfer builds")
}

/// The call `signing.json` pins, which carries coin.
async fn deposit_build(harness: &Harness) -> UnsignedTx {
    let pool = "0x2cac916b2a963bf162f076c0a8a4a8200bcfbfb4";
    let native = AssetId::Native(ChainId::Ethereum);
    let mut request = pinned(pool, native, ETH / 100, 27_900_000_000, GWEI, 205_000);
    request.nonce = Some(1);
    request.data = Some(String::from("0xd0e30db0"));
    harness.adapter.build_tx(&request).await.expect("the call builds")
}

fn consensus(unsigned: &UnsignedTx) -> TxEip1559 {
    #[derive(serde::Deserialize)]
    struct Wire {
        tx: TxEip1559,
    }
    let wire: Wire =
        serde_json::from_slice(unsigned.payload.as_bytes()).expect("the payload is json");
    wire.tx
}

#[tokio::test]
async fn the_pinned_vectors_reproduce_byte_for_byte() {
    let file = vectors();
    let cases = file.get("cases").and_then(Value::as_array).expect("a case table");
    assert_eq!(cases.len(), 4);

    for case in cases {
        let field = |key: &str| case.get(key).and_then(Value::as_str).expect(key);
        let name = field("name");
        let harness = signer_wallet(Some(2 * ETH)).await;
        let sender = watched(7, ChainId::Ethereum, field("address"));
        harness.watch(&[sender]).await.expect("the sender is watched");
        let unsigned = match field("kind") {
            "native" => native_build(&harness).await,
            "usdt" => usdt_build(&harness).await,
            "dai" => dai_build(&harness).await,
            "deposit" => deposit_build(&harness).await,
            other => panic!("{name}: no vector kind {other}"),
        };
        assert_eq!(unsigned.preview.from, [field("address")], "{name}: the sender the key derives");

        let tx = consensus(&unsigned);
        assert_eq!(
            format!("0x{}", hex::encode(tx.signature_hash())),
            field("signatureHash"),
            "{name}: the digest the signer signs"
        );

        let key = key_material(field("secretKey"));
        let signed = harness.adapter.sign_tx(&unsigned, from_ref(&key)).unwrap();
        assert_eq!(
            format!("0x{}", hex::encode(signed.raw.as_bytes())),
            field("rawTx"),
            "{name}: the eip-2718 wire encoding"
        );
        assert_eq!(
            signed.txid.value(),
            field("txid"),
            "{name}: keccak256 over exactly those bytes"
        );
        assert_eq!(signed.chain(), ChainId::Ethereum);
        assert_eq!(signed.raw.as_bytes()[0], 0x02, "a typed transaction");
    }
}

#[tokio::test]
async fn signing_refuses_a_key_that_does_not_own_the_sender() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;
    let error =
        harness.adapter.sign_tx(&unsigned, &[key_material(OTHER_KEY)]).expect_err("another key");
    assert!(
        matches!(error, ChainError::Signing(ref text) if text.to_string().contains("does not own"))
    );
}

#[tokio::test]
async fn signing_refuses_the_wrong_key_shape() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;

    let ed = fill_key(KeyKind::Ed25519Seed, 1);
    assert!(matches!(
        harness.adapter.sign_tx(&unsigned, from_ref(&ed)),
        Err(ChainError::Signing(_))
    ));

    let short = key_material_of(KeyKind::Secp256k1, vec![1u8; 31]);
    let error = harness.adapter.sign_tx(&unsigned, from_ref(&short)).expect_err("thirty-one bytes");
    assert!(matches!(
        error,
        ChainError::Signing(ref text) if text.to_string().contains("could not be produced")
    ));
}

#[tokio::test]
async fn signing_refuses_a_payload_for_a_chain_id_this_build_does_not_serve() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;

    let mut document: Value = serde_json::from_slice(unsigned.payload.as_bytes()).unwrap();
    document["tx"]["chainId"] = Value::from("0x89");
    let forged = UnsignedTx {
        preview: unsigned.preview,
        payload: TxPayload::from_bytes(serde_json::to_vec(&document).unwrap()),
    };
    let error = harness.adapter.sign_tx(&forged, &[key_material(TEST_KEY)]).expect_err("polygon");
    assert!(
        matches!(error, ChainError::Unsupported(ref text) if text.to_string().contains("137")),
        "{error:?}"
    );
}

#[tokio::test]
async fn signing_refuses_a_transaction_built_for_another_chain() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;
    let mut preview = unsigned.preview.clone();
    preview.chain = ChainId::Bsc;
    let foreign = UnsignedTx { preview, payload: unsigned.payload };
    let error =
        harness.adapter.sign_tx(&foreign, &[key_material(TEST_KEY)]).expect_err("the wrong chain");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}

#[tokio::test]
async fn a_payload_that_is_not_this_builds_is_refused_rather_than_guessed_at() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;
    let broken = UnsignedTx {
        preview: unsigned.preview,
        payload: TxPayload::from_bytes(b"not json".to_vec()),
    };
    let error = harness.adapter.sign_tx(&broken, &[key_material(TEST_KEY)]).expect_err("not json");
    assert!(matches!(error, ChainError::Internal { .. }), "{error:?}");
}

#[tokio::test]
async fn signing_fills_in_the_slot_the_build_took_rather_than_adding_one() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;
    assert_eq!(harness.adapter.in_flight(), 1, "the build holds one slot");
    harness.adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "signing fills the slot in, it does not add one");
}

#[tokio::test]
async fn no_signing_failure_carries_the_secret_it_was_handed() {
    let harness = signer_wallet(None).await;
    let unsigned = native_build(&harness).await;
    let error = harness
        .adapter
        .sign_tx(&unsigned, &[key_material(OTHER_KEY)])
        .expect_err("the wrong owner");
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.to_ascii_lowercase().contains("4646"), "{rendered}");
}
