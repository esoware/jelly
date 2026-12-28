use std::slice::from_ref;

use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, KeyKind, TxPayload, UnsignedTx,
    test_util::{key_material, key_material_of},
};
use solana_signer::Signer as _;

use crate::common::{
    Harness, MAX_TRANSACTION_BYTES, OWNER_SEED, PEER, detail, native, other_key, owner_key,
    request, stock_usdc, usdc, wire,
};

#[tokio::test]
async fn a_signature_matches_the_reference_signer_over_the_message_it_covers() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    let transaction = wire(&signed);

    let reference = solana_keypair::Keypair::new_from_array([OWNER_SEED; 32]);
    let expected = reference.sign_message(&transaction.message.serialize());
    assert_eq!(transaction.signatures, vec![expected]);
    assert_eq!(signed.txid.value(), expected.to_string());
    assert_eq!(signed.chain(), ChainId::Solana);
    assert!(signed.raw.as_bytes().len() <= MAX_TRANSACTION_BYTES);
}

/// Solana plans to remove v0, whose message starts with 0x80, in SIMD-0741.
#[tokio::test]
async fn bug_a_send_is_a_legacy_transaction_whose_instructions_the_review_lists() {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 50_000_000, true);
    for (asset, instructions) in [(native(), 3), (usdc(), 4)] {
        let unsigned = harness.adapter.build_tx(&request(PEER, asset, 1_000)).await.unwrap();
        let details = &unsigned.preview.details;
        assert_eq!(detail(details, "Message version").as_deref(), Some("legacy"));
        let listed = details.iter().filter(|row| row.label.starts_with("Instruction ")).count();
        assert_eq!(listed, instructions, "{asset:?}");

        let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
        let bytes = signed.raw.as_bytes();
        assert_eq!((bytes[0], bytes[65]), (1, 1), "one signature, then a header that asks for one");
    }
}

#[tokio::test]
async fn signing_the_same_payload_twice_is_the_same_transaction() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let first = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    let second = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    assert_eq!(first.txid, second.txid);
    assert_eq!(first.raw.as_bytes(), second.raw.as_bytes());
    assert_eq!(harness.adapter.in_flight(), 1, "one transaction, one entry");
}

#[tokio::test]
async fn a_key_that_does_not_own_the_fee_payer_is_refused() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let error = harness.adapter.sign_tx(&unsigned, &[other_key()]).expect_err("the wrong key");
    assert!(matches!(error, ChainError::Signing(_)), "{error}");
    assert_eq!(harness.adapter.in_flight(), 0, "nothing is followed up");
}

#[tokio::test]
async fn a_key_on_the_wrong_curve_is_refused() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let secp = key_material(KeyKind::Secp256k1, OWNER_SEED);
    let error = harness.adapter.sign_tx(&unsigned, from_ref(&secp)).expect_err("the wrong curve");
    assert!(matches!(error, ChainError::Signing(_)), "{error}");
}

#[tokio::test]
async fn a_seed_of_the_wrong_length_is_refused() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let short = key_material_of(KeyKind::Ed25519Seed, vec![OWNER_SEED; 16]);
    let error = harness.adapter.sign_tx(&unsigned, from_ref(&short)).expect_err("a short seed");
    assert!(matches!(error, ChainError::Signing(_)), "{error}");
}

mod payloads {
    use super::*;

    fn tampered(unsigned: &UnsignedTx, edit: impl FnOnce(&mut Vec<u8>)) -> UnsignedTx {
        let mut bytes = unsigned.payload.as_bytes().to_vec();
        edit(&mut bytes);
        UnsignedTx { preview: unsigned.preview.clone(), payload: TxPayload::from_bytes(bytes) }
    }

    #[tokio::test]
    async fn a_payload_this_build_did_not_write_is_refused() {
        let harness = Harness::priced().await;
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();

        let wrong_magic = tampered(&unsigned, |bytes| bytes[0] = b'X');
        let error =
            harness.adapter.sign_tx(&wrong_magic, &[owner_key()]).expect_err("another magic");
        assert!(matches!(error, ChainError::Signing(_)), "{error}");
    }

    #[tokio::test]
    async fn a_message_wanting_more_than_one_signature_is_refused() {
        let harness = Harness::priced().await;
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
        // The message follows the 20-byte fixed header and the two length-prefixed
        // texts. The number of required signatures is the first byte of a legacy message.
        let required_signatures = 20 + 1 + "native:solana".len() + 1 + PEER.len();
        assert_eq!(unsigned.payload.as_bytes()[required_signatures], 1);
        let forged = tampered(&unsigned, |bytes| bytes[required_signatures] = 2);
        let error = harness.adapter.sign_tx(&forged, &[owner_key()]).expect_err("two signers");
        assert!(matches!(error, ChainError::Signing(_)), "{error}");
    }
}
