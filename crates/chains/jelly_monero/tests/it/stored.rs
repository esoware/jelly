use jelly_core::{
    Amount, RawTx, SignedTx, TxOutcome,
    test_util::{detected, records, stored_cases},
};
use jelly_monero::test_util::{account_balance, in_flight};

use crate::common::{Harness, base_chain, config, reopen};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    let cases = stored_cases(STORED);
    assert_eq!(cases.len(), 6);
    for case in cases {
        let mut harness = Harness::unsynced(config()).await;
        case.restore(&*harness.cursors).await;
        harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config()).await;
        let held = || {
            let balance = account_balance(&harness.adapter, 0);
            (balance.spendable(), balance.reserved())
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
        assert_eq!(account_balance(&harness.adapter, 0).reserved(), Amount::ZERO, "{case:?}");
    }
}
