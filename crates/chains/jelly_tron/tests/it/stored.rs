use jelly_core::{
    ChainAdapter as _, TxOutcome, TxRequest,
    test_util::{FakeEventSink, record_stored, stored_cases},
};
use jelly_tron::{
    Route, TronConfig,
    test_util::{OWNER, OWNER_KEY, RECIPIENT},
};

use crate::common::{
    Answer, Harness, TOKEN_HISTORY, TRX, USDT_ASSET, balances_only, fixture, head_after,
    key_material, quiet_history, ready, request, send_max, sender, set_clock_after, watched,
};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
/// Past the expiration of every build in these tests.
const PAST_EXPIRY_SECS: i64 = 14_193;

async fn sent(request: &TxRequest) -> Harness {
    let harness = ready(&sender()).await;
    harness
        .adapter
        .sync(harness.deadline(), &FakeEventSink::new())
        .await
        .expect("the pass completes");
    let unsigned = harness.adapter.build_tx(request).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).expect("it signs");
    harness.adapter.broadcast(&signed).await.expect("it goes out");
    harness
}

/// After one page of its token transfers.
async fn half_read() -> Harness {
    let fake = balances_only(TOKEN_HISTORY)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, Answer::body(fixture!("token_page1")))
        .on(Route::TokenHistory, Answer::Transport)
        .on(Route::TransactionInfoById, Answer::body(r#"{"id":"aa","blockNumber":85304900}"#));
    let config = TronConfig { forward_pages: 1, backfill_pages: 1, ..TronConfig::default() };
    let harness = Harness::with(&fake, config);
    harness
        .adapter
        .set_watch_set(&[watched(4, TOKEN_HISTORY)])
        .await
        .expect("the address is watched");
    let _ = harness.adapter.sync(harness.deadline(), &FakeEventSink::new()).await;
    harness
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let payment = sent(&request(TRX, RECIPIENT, 1_000_000)).await;
    let max = sent(&send_max(TRX, RECIPIENT)).await;
    let token = sent(&request(USDT_ASSET, RECIPIENT, 1_000_000)).await;
    let half_read = half_read().await;
    let cases = [
        ("payment", &*payment.cursors),
        ("max", &max.cursors),
        ("token", &token.cursors),
        ("half_read", &half_read.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        if case.name == "half_read" {
            let fake = quiet_history(&balances_only(TOKEN_HISTORY));
            let harness = Harness::new(&fake);
            case.restore(&*harness.cursors).await;
            harness.adapter.set_watch_set(&[watched(4, TOKEN_HISTORY)]).await.unwrap();
            harness.adapter.sync(harness.deadline(), &FakeEventSink::new()).await.unwrap();
            let calls = fake.calls();
            // Later versions go on by time.
            let is_resumed = calls.iter().any(|call| {
                call.route == Route::TokenHistory
                    && ["fingerprint=TmGrm87", "max_timestamp=1786584978000"]
                        .iter()
                        .any(|position| call.query.contains(position))
            });
            assert!(is_resumed, "{case:?}: {calls:?}");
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
