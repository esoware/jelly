use jelly_core::{
    Amount, RawTx, SignedTx, TxOutcome,
    test_util::{detected, record_stored, records, stored_cases},
};
use jelly_monero::test_util::{account_balance, coins_in_use, in_flight};

use crate::common::{Harness, base_chain, config, reopen};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");

async fn sent(amount: Option<u64>) -> Harness {
    let harness = Harness::new().await;
    harness.send(amount).await;
    harness
}

/// One of the sweep's coins went into another transaction.
async fn displaced() -> Harness {
    let harness = sent(None).await;
    let spent = harness.own_key_images()[0];
    let height = harness.tip + 1;
    let chain = base_chain(harness.height).spending(height, 1, [0xee; 32], &[spent], 900);
    harness.node.serve(chain.finish());
    harness.node.set_tip(height);
    harness.sync().await;
    harness
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let payment = sent(Some(1_000)).await;
    let sweep = sent(None).await;
    let displaced = displaced().await;
    let cases = [
        ("payment", &*payment.cursors),
        ("sweep", &sweep.cursors),
        ("displaced", &displaced.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let mut harness = Harness::unsynced(config()).await;
        case.restore(&*harness.cursors).await;
        harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config()).await;
        let held = || {
            let spendable = account_balance(&harness.adapter, 0).spendable();
            (spendable, coins_in_use(&harness.adapter))
        };
        let coin = Amount::from(harness.recorded.output_amount);
        if case.name == "displaced" {
            assert_eq!(in_flight(&harness.adapter), 0, "{case:?}");
            assert_eq!(held(), (coin, Amount::ZERO), "{case:?}");
            continue;
        }
        assert_eq!(in_flight(&harness.adapter), 1, "{case:?}");
        let both = coin.checked_add(coin).unwrap();
        let expected = if case.name == "sweep" { (Amount::ZERO, both) } else { (coin, coin) };
        assert_eq!(held(), expected, "{case:?}");
        let (progress, events) = harness.sync().await;
        assert!(progress.is_history_complete, "{case:?}");
        assert_eq!(harness.node.blocks_served(), 0, "the chain is read: {case:?}");
        let detected = detected(&events);
        let sent = detected.iter().find(|record| record.outcome == TxOutcome::Unknown);
        let txid = sent.expect("the payment").txid.clone();

        let [raw] = harness.node.published().try_into().expect("it goes out again");
        let signed = SignedTx { raw: RawTx::from_bytes(raw), txid };
        let landed = harness.tip + 1;
        harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
        harness.node.set_tip(landed);
        let (_, events) = harness.sync().await;
        let records = records(&events);
        let ended = records.iter().find(|record| record.txid == signed.txid).expect("its end");
        assert_eq!(ended.outcome, TxOutcome::Success, "{case:?}");
        assert_eq!(coins_in_use(&harness.adapter), Amount::ZERO, "{case:?}");
    }
}
