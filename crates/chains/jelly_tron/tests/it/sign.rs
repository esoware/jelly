use std::time::Duration;

use jelly_core::ChainAdapter as _;
use jelly_tron::{
    Route, TronConfig,
    test_util::{OWNER_KEY, RECIPIENT},
};
use serde_json::Value;

use crate::common::{
    Answer, FakeNode, Harness, TRX, account, base, detail, fixture, funded, key_material, number,
    raw_data_hex, ready, request, text, watched,
};

#[tokio::test]
async fn a_transfer_signs_to_its_pinned_bytes_end_to_end() {
    let vectors: Value =
        serde_json::from_str(include_str!("../vectors/signing.json")).expect("the signing vectors");
    let case = vectors.get("tronTransfer").expect("the tron case");
    let from = text(case, "from").unwrap();
    let to = text(case, "to").unwrap();
    let amount = u128::try_from(number(case, "amountSun").unwrap()).unwrap();
    let window_millis =
        number(case, "expirationMs").unwrap() - number(case, "timestampMs").unwrap();
    let stamped = Duration::from_millis(u64::try_from(window_millis).unwrap());

    let fake = FakeNode::new();
    let fake = base(&fake)
        .always(Route::NowBlock, Answer::body(fixture!("now_block_trx")))
        .on_matching(Route::Account, &from, account(&from, 100_000_000))
        .on_matching(Route::Account, &to, account(&to, 1));
    let harness = Harness::with(&fake, TronConfig { expiration: stamped, ..TronConfig::default() });
    harness.adapter.set_watch_set(&[watched(1, &from)]).await.unwrap();

    let unsigned = harness.adapter.build_tx(&request(TRX, &to, amount)).await.unwrap();
    assert_eq!(raw_data_hex(&unsigned), text(case, "rawData").unwrap());
    assert_eq!(
        detail(&unsigned.preview.details, "Transaction id").unwrap(),
        text(case, "txid").unwrap()
    );

    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    assert_eq!(signed.txid.value(), text(case, "txid").unwrap());
    assert_eq!(hex::encode(signed.raw.as_bytes()), text(case, "signed").unwrap());
}

#[tokio::test]
async fn signing_the_same_build_twice_is_one_transaction() {
    let harness = ready(&funded(100_000_000)).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let first = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    let second = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    assert_eq!(first.txid, second.txid);
    assert_eq!(first.raw.as_bytes(), second.raw.as_bytes());
    assert_eq!(harness.adapter.in_flight(), 1, "one transaction, one entry");
}
