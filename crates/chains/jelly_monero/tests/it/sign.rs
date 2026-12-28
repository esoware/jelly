use std::slice::from_ref;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, ErrorCode, KeyKind, SendAmount, TxPayload, UnsignedTx,
    test_util::{key_material, key_material_of},
};
use jelly_monero::{MoneroConfig, MoneroKeys, MoneroNode as _, test_util::key_images};
use monero_address::{MoneroAddress, Network, SubaddressIndex};
use monero_wallet::ed25519::{Commitment, CompressedPoint, Point, Scalar};
use monero_wallet::extra::PaymentId;
use monero_wallet::ringct::RctPrunable;
use monero_wallet::transaction::{Input, Transaction};
use rand_core_06::OsRng;

use crate::common::{
    ChainBuilder, ENDPOINT, Harness, PRIMARY_ID, bytes32, config, owned_in, paid_to_stranger,
    payment, rings_in, stranger, watched,
};

#[tokio::test]
async fn a_signed_transaction_is_the_transaction_that_was_previewed() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();

    let mut bytes = signed.raw.as_bytes();
    let parsed = Transaction::read(&mut bytes).unwrap();
    assert!(bytes.is_empty(), "nothing follows the transaction");
    assert_eq!(parsed.serialize(), signed.raw.as_bytes(), "the round trip is byte for byte");
    assert_eq!(hex::encode(parsed.hash()), signed.txid.value());

    let prefix = parsed.prefix();
    assert_eq!(prefix.inputs.len(), 1, "one input covers this amount");
    assert_eq!(prefix.outputs.len(), 2, "one payment and one change");
    let Input::ToKey { key_offsets, .. } = &prefix.inputs[0] else {
        panic!("the input spends a ring");
    };
    assert_eq!(key_offsets.len(), 16, "a full ring at hardfork 16");

    let Transaction::V2 { proofs: Some(proofs), .. } = &parsed else {
        panic!("a signed transaction carries RingCT proofs");
    };
    assert_eq!(
        Amount::from(proofs.base.fee),
        unsigned.preview.fee,
        "the committed fee is the previewed fee"
    );
}

#[tokio::test]
async fn this_builds_key_image_derivation_agrees_with_upstreams_signing_path() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(None)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();

    let mut from_transaction = key_images(&signed);
    from_transaction.sort_unstable();
    assert_eq!(from_transaction.len(), 2, "a sweep spends every unlocked output");

    let mut derived = harness.own_key_images();
    derived.sort_unstable();
    assert_eq!(
        from_transaction, derived,
        "upstream's signing path and this crate's derivation must agree"
    );
}

fn assert_refused_for(error: &ChainError, reason: &str) {
    assert_eq!(error.code(), ErrorCode::Signing, "{error}");
    assert!(error.to_string().contains(reason), "expected {reason:?} in {error}");
}

#[tokio::test]
async fn a_key_from_another_wallet_or_of_another_kind_cannot_sign() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();

    let mut other = bytes32(&harness.recorded.spend_key);
    other[0] ^= 1;
    let wrong_wallet = key_material_of(KeyKind::MoneroSpend, other.to_vec());
    assert_refused_for(
        &harness.adapter.sign_tx(&unsigned, from_ref(&wrong_wallet)).expect_err("wrong wallet"),
        "does not belong",
    );

    let wrong_kind = key_material(KeyKind::Ed25519Seed, 7);
    assert_refused_for(
        &harness.adapter.sign_tx(&unsigned, from_ref(&wrong_kind)).expect_err("wrong kind"),
        "a monero spend key was expected, not a",
    );

    let wrong_length = key_material_of(KeyKind::MoneroSpend, vec![7u8; 31]);
    assert_refused_for(
        &harness.adapter.sign_tx(&unsigned, from_ref(&wrong_length)).expect_err("wrong length"),
        "32 bytes, not 31",
    );
}

#[tokio::test]
async fn a_payload_from_elsewhere_is_refused() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();

    let foreign = UnsignedTx {
        preview: unsigned.preview.clone(),
        payload: TxPayload::from_bytes(b"not ours at all".to_vec()),
    };
    assert_refused_for(
        &harness.adapter.sign_tx(&foreign, &[harness.spend_key()]).expect_err("foreign"),
        "lacks this build's header",
    );

    let mut truncated = unsigned.payload.as_bytes().to_vec();
    truncated.truncate(20);
    let short =
        UnsignedTx { preview: unsigned.preview.clone(), payload: TxPayload::from_bytes(truncated) };
    assert_refused_for(
        &harness.adapter.sign_tx(&short, &[harness.spend_key()]).expect_err("truncated"),
        "truncated",
    );

    let mut trailing = unsigned.payload.as_bytes().to_vec();
    trailing.push(0);
    let extra = UnsignedTx { preview: unsigned.preview, payload: TxPayload::from_bytes(trailing) };
    assert_refused_for(
        &harness.adapter.sign_tx(&extra, &[harness.spend_key()]).expect_err("trailing"),
        "trailing bytes",
    );
}

#[tokio::test]
async fn a_ring_chosen_too_long_ago_is_refused_rather_than_signed() {
    let harness = Harness::with(MoneroConfig { max_payload_age_blocks: 2, ..config() }).await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    harness.node.set_tip(harness.tip + 50);
    harness.sync().await;

    let error = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect_err("stale");
    assert_eq!(error.code(), ErrorCode::Signing, "{error}");
    assert!(error.to_string().contains("past the limit of 2"), "{error}");
}

#[tokio::test]
async fn a_send_from_a_subaddress_is_signed_with_the_key_the_wallet_holds_for_it() {
    const SUBADDRESS_ID: i64 = 8;
    let harness = Harness::new().await;
    let subaddress = harness.account.address(0, 1);
    harness
        .adapter
        .set_watch_set(&[
            watched(PRIMARY_ID, 0, 0, &harness.primary),
            watched(SUBADDRESS_ID, 0, 1, &subaddress),
        ])
        .await
        .unwrap();
    let mut request = harness.request(Some(1_000));
    request.from_address_ids = vec![SUBADDRESS_ID];
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();

    let keys = MoneroKeys::from_spend_bytes(&bytes32(&harness.recorded.spend_key));
    let row_key = keys.key_material_at(0, 1);
    let signed = harness.adapter.sign_tx(&unsigned, from_ref(&row_key));
    assert!(
        signed.is_ok(),
        "expected the key behind subaddress (0, 1) to sign a send from (0, 1), got {:?}",
        signed.err()
    );
}

#[tokio::test]
async fn bug_a_ring_from_a_node_hours_behind_is_refused_before_the_payment_is_approved() {
    let harness = Harness::new().await;
    harness.node.set_tip(harness.tip - 100);
    let built = harness.adapter.build_tx(&harness.request(Some(1_000))).await;
    let signed = built.map(|unsigned| harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]));
    assert!(
        !matches!(signed, Ok(Err(_))),
        "expected a ring already too old to sign to fail the build, but the user is shown a \
         payment that can only fail after the password: {signed:?}"
    );
}

#[tokio::test]
async fn the_signed_bytes_pay_the_recipient_what_the_preview_shows() {
    const PAYMENT_ID: [u8; 8] = [0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22];
    let harness = Harness::new().await;
    let coin = harness.recorded.output_amount;
    let (primary, subaddress) = (stranger().address(0, 0), stranger().address(0, 1));
    let integrated = MoneroAddress::from_str(Network::Mainnet, &primary)
        .unwrap()
        .with_payment_id(PAYMENT_ID)
        .unwrap()
        .to_string();
    let subaddress_index = SubaddressIndex::new(0, 1).unwrap();
    for (to, is_sweep, payment_id, paid_at) in [
        (&primary, false, [0; 8], None),
        (&subaddress, false, [0; 8], Some(subaddress_index)),
        (&integrated, false, PAYMENT_ID, None),
        (&primary, true, [0; 8], None),
    ] {
        let mut request = payment(to, 1_000);
        if is_sweep {
            request.amount = SendAmount::Max;
        }
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
        let mined = ChainBuilder::default().landed(harness.tip + 1, 1, &signed).finish();

        let received = paid_to_stranger(mined[0].clone(), &[subaddress_index]);
        assert_eq!(received.len(), 1, "one payment to {to}");
        assert_eq!(Amount::from(received[0].commitment().amount), unsigned.preview.amount);
        assert_eq!(received[0].payment_id(), Some(PaymentId::Encrypted(payment_id)), "{to}");
        assert_eq!(received[0].subaddress(), paid_at, "{to}");

        let change = owned_in(&harness.recorded, mined[0].clone(), &[]);
        assert_eq!(change.len(), 1, "one change output beside the payment to {to}");
        assert_eq!(change[0].subaddress(), None, "change goes to the primary address");
        let held = Amount::from(if is_sweep { coin * 2 } else { coin });
        let left = held
            .checked_sub(unsigned.preview.amount)
            .and_then(|left| left.checked_sub(unsigned.preview.fee));
        assert_eq!(Some(Amount::from(change[0].commitment().amount)), left, "{to}");
    }
}

fn sum(points: impl IntoIterator<Item = CompressedPoint>) -> CompressedPoint {
    let total = points
        .into_iter()
        .map(|point| point.decompress().expect("a curve point").into())
        .reduce(|total, point| total + point)
        .expect("at least one point");
    Point::from(total).compress()
}

#[tokio::test]
async fn a_signed_sweep_verifies_with_new_rings_and_with_stored_ones() {
    let harness = Harness::new().await;
    let mut offered = Vec::new();
    for _ in 0..2 {
        let unsigned = harness.adapter.build_tx(&harness.request(None)).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
        let rings = rings_in(&signed);
        let transaction = Transaction::read(&mut signed.raw.as_bytes()).unwrap();
        let message = transaction.signature_hash().expect("a RingCT transaction");
        let Transaction::V2 { proofs: Some(ref proofs), .. } = transaction else {
            panic!("a signed transaction carries RingCT proofs");
        };
        let RctPrunable::Clsag { ref clsags, ref pseudo_outs, ref bulletproof } = proofs.prunable
        else {
            panic!("the inputs are signed with CLSAG");
        };

        let images = key_images(&signed);
        assert_eq!(clsags.len(), 2);
        for (index, clsag) in clsags.iter().enumerate() {
            let members = harness.node.ring_members(ENDPOINT, &rings[index]).await.unwrap();
            let mut ring: Vec<[CompressedPoint; 2]> = members
                .into_iter()
                .map(|member| member.expect("an unlocked member").map(Point::compress))
                .collect();
            let image = CompressedPoint::from(images[index]);
            clsag.verify(ring.clone(), &image, &pseudo_outs[index], &message).unwrap();
            ring.swap(0, 1);
            clsag.verify(ring, &image, &pseudo_outs[index], &message).unwrap_err();
        }

        assert!(bulletproof.verify(&mut OsRng, &proofs.base.commitments));
        let fee = Commitment::new(Scalar::ZERO, proofs.base.fee).commit().compress();
        assert_eq!(
            sum(pseudo_outs.iter().copied()),
            sum(proofs.base.commitments.iter().copied().chain([fee])),
            "what goes in comes out"
        );
        offered.push(rings);
    }
    assert_eq!(offered[0], offered[1], "the second sweep reuses both rings");
}
