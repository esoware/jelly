use jelly_core::{
    ChainAdapter as _, TxOutcome,
    test_util::{FakeEventSink, stored_cases},
};
use jelly_tron::{Route, test_util::OWNER};

use crate::common::{
    Answer, Harness, TOKEN_HISTORY, balances_only, head_after, quiet_history, sender,
    set_clock_after, watched,
};
use crate::pending::PAST_EXPIRY_SECS;

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED) {
        if case.name == "half_read" {
            let fake = quiet_history(&balances_only(TOKEN_HISTORY));
            let harness = Harness::new(&fake);
            case.restore(&*harness.cursors).await;
            harness.adapter.set_watch_set(&[watched(4, TOKEN_HISTORY)]).await.unwrap();
            harness.adapter.sync(harness.deadline(), &FakeEventSink::new()).await.unwrap();
            let calls = fake.calls();
            let is_resumed = calls.iter().any(|call| {
                call.route == Route::TokenHistory && call.query.contains("min_timestamp")
            });
            // Both releases walked down from the newest row, so it is read again from the oldest.
            assert!(!is_resumed, "{case:?}: {calls:?}");
            assert_eq!(fake.count(Route::TokenHistory), 1, "{case:?}: {calls:?}");
            continue;
        }
        let fake = sender()
            .on(Route::TransactionInfoById, Answer::body("{}"))
            .on(Route::TransactionById, Answer::body("{}"));
        let harness = Harness::new(&fake);
        case.restore(&*harness.cursors).await;
        harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "{case:?}");
        let events = FakeEventSink::new();
        harness.adapter.sync(harness.deadline(), &events).await.unwrap();
        let [sent] = events.detected().try_into().expect("the payment");
        assert_eq!(sent.outcome, TxOutcome::Unknown, "{case:?}");
        assert_eq!(fake.count(Route::BroadcastHex), 1, "it goes out again: {case:?}");

        fake.always(Route::NowBlock, head_after(PAST_EXPIRY_SECS));
        set_clock_after(&harness.clock, 2 * PAST_EXPIRY_SECS);
        harness.adapter.sync(harness.deadline(), &events).await.unwrap();
        let [ended] = events.records().try_into().expect("its end");
        assert_eq!((ended.txid, ended.asset, ended.amount), (sent.txid, sent.asset, sent.amount));
        assert_eq!(ended.outcome, TxOutcome::Failed, "{case:?}");
        assert_eq!(harness.adapter.in_flight(), 0, "{case:?}");
    }
}
