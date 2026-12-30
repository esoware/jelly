use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, Clock as _, CursorBytes, CursorScope, CursorStore as _,
    Deadline, ReservationSlot, SignedTx, TxDirection, TxOutcome,
    test_util::{
        ControlledCursorStore, FakeClock, FakeEventSink, MemoryCursorStore, detected, records,
    },
};
use jelly_tron::{
    Route, TronAdapter, TronConfig,
    test_util::{OWNER, OWNER_KEY, RECIPIENT},
};

use crate::common::{
    Answer, FakeNode, Harness, TRX, USDT_ASSET, block_kept, body_of, clock_at_head, head_after,
    history_page, key_material, ready, request, sender, set_clock_after, transfer_row, watched,
};

/// Past the expiration of every build in these tests.
pub(crate) const PAST_EXPIRY_SECS: i64 = 14_193;

async fn sent(harness: &Harness) -> SignedTx {
    let unsigned =
        harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.expect("a build");
    let signed =
        harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).expect("a signature");
    harness.adapter.broadcast(&signed).await.expect("an accepted broadcast");
    signed
}

async fn restarted(harness: &Harness) -> Harness {
    let cursors = Arc::clone(&harness.cursors);
    let restarted = Harness::carrying(&[], &harness.fake, TronConfig::default(), cursors);
    restarted.adapter.set_watch_set(&[watched(1, OWNER)]).await.expect("the watch set is admitted");
    restarted
}

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_reads_no_stored_coverage_again() {
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = TronAdapter::new(
        sender(),
        Arc::<ControlledCursorStore>::clone(&cursors),
        Arc::new(FakeClock::default()),
        &[],
    );
    let watched = [watched(1, OWNER)];
    adapter.set_watch_set(&watched).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1, "admission validates durable coverage");
    adapter.set_watch_set(&watched).await.unwrap();
    adapter.set_watch_set(&watched).await.unwrap();
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(
        cursors.scan_read_count(),
        2,
        "unchanged watches must not duplicate the sync scan read"
    );
    let (first, second) =
        tokio::join!(adapter.set_watch_set(&watched), adapter.set_watch_set(&watched));
    first.unwrap();
    second.unwrap();
    assert_eq!(cursors.scan_read_count(), 2);
}

#[tokio::test]
async fn a_landed_send_is_reported_with_the_fee_the_network_charged() {
    let fake = sender().on(
        Route::TransactionInfoById,
        Answer::body(
            r#"{"id":"aa","blockNumber":85304890,"blockTimeStamp":1786585800000,"fee":265000}"#,
        ),
    );
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;

    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    let reported = records(&sink.drain());
    let record = reported.first().expect("the send was reported");
    assert_eq!(record.txid, signed.txid);
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!(record.direction, TxDirection::Outgoing);
    assert_eq!(record.amount, Amount::from_base_units(1_000_000));
    assert_eq!(
        record.fee,
        Some(Amount::from_base_units(265_000)),
        "the charged fee, not the estimate"
    );
    assert_eq!(record.height, Some(85_304_890));
    assert_eq!(record.timestamp, Some(1_786_585_800), "milliseconds become seconds");
    assert_eq!(
        harness.adapter.in_flight(),
        0,
        "twenty-four blocks deep is past the nineteen TRON solidifies at, so it is settled"
    );
}

/// The store refuses to drop a payment whose last row it lost.
#[tokio::test]
async fn bug_a_payment_whose_end_was_lost_is_reported_again() {
    const LANDED: &str = r#"{"id":"aa","blockNumber":85304890,"fee":265000}"#;
    for (receipt, secs, outcome) in
        [(LANDED, 0, TxOutcome::Success), ("{}", PAST_EXPIRY_SECS, TxOutcome::Failed)]
    {
        for has_restarted in [false, true] {
            let fake = sender()
                .always(Route::TransactionInfoById, Answer::body(receipt))
                .always(Route::TransactionById, Answer::body("{}"));
            let mut harness = ready(&fake).await;
            let signed = sent(&harness).await;
            fake.always(Route::NowBlock, head_after(secs));
            harness.cursors.reservation_refusal().store(true, Ordering::SeqCst);
            let refused = harness.adapter.sync(harness.deadline(), &FakeEventSink::new()).await;
            refused.expect_err("the store refuses the end");

            harness.cursors.reservation_refusal().store(false, Ordering::SeqCst);
            if has_restarted {
                harness = restarted(&harness).await;
            }
            for reported in [&[(signed.txid.clone(), outcome)][..], &[]] {
                let sink = FakeEventSink::new();
                harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
                let ends: Vec<_> = records(&sink.drain())
                    .into_iter()
                    .map(|record| (record.txid, record.outcome))
                    .collect();
                assert_eq!(ends, reported, "restarted: {has_restarted}");
            }
        }
    }
}

/// The app can close between a broadcast and the record of it.
#[tokio::test]
async fn bug_a_payment_that_was_never_recorded_is_listed_after_a_restart() {
    let fake = sender().on(Route::TransactionInfoById, Answer::body("{}"));
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;
    let harness = restarted(&harness).await;
    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    let [row] = detected(&sink.drain()).try_into().expect("the payment");
    assert!(row.is_only_broadcast(), "{row:?}");
    assert_eq!(
        (row.txid, row.outcome, row.direction, row.timestamp, row.fee),
        (signed.txid, TxOutcome::Unknown, TxDirection::Outgoing, None, None)
    );
    assert_eq!(
        (row.asset, row.amount, row.counterparty.as_deref()),
        (TRX, Amount::from_base_units(1_000_000), Some(RECIPIENT))
    );
}

#[tokio::test]
async fn a_landed_send_that_is_not_deep_enough_is_still_followed() {
    let fake = sender().on(
        Route::TransactionInfoById,
        Answer::body(r#"{"id":"aa","blockNumber":85304913,"fee":0}"#),
    );
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;
    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    assert_eq!(records(&sink.drain()).len(), 1, "it is reported at every depth");
    assert_eq!(
        harness.adapter.in_flight(),
        1,
        "one block deep is not solidified, so the wallet keeps watching"
    );
}

#[tokio::test]
async fn a_landed_failure_moves_nothing_and_still_records_what_it_burned() {
    let fake = sender().on(
        Route::TransactionInfoById,
        Answer::body(
            r#"{"id":"aa","blockNumber":85304800,"fee":345000,"receipt":{"result":"OUT_OF_ENERGY"}}"#,
        ),
    );
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;
    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    let reported = records(&sink.drain());
    let record = reported.first().expect("the send was reported");
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.amount, Amount::ZERO, "a failure never contributes to a total");
    assert_eq!(record.fee, Some(Amount::from_base_units(345_000)));
}

#[tokio::test]
async fn bug_a_send_only_the_indexer_lists_as_failed_is_not_reported_failed() {
    let fake = sender().on(Route::TransactionInfoById, Answer::body("{}"));
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;
    let [owner, recipient] = [OWNER, RECIPIENT].map(|address| hex::encode(body_of(address)));
    let row = transfer_row(signed.txid.value(), 1_786_585_800_000, &owner, &recipient, 1_000_000)
        .replace("SUCCESS", "OUT_OF_TIME");
    fake.always(Route::NativeHistory, history_page(&[&row], None));

    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    assert_eq!(records(&sink.drain()), []);
    assert_eq!(harness.adapter.in_flight(), 1);
}

/// The first answer to each question is one endpoint's, and the next one is another's.
#[tokio::test]
async fn bug_a_send_fails_only_once_a_second_endpoint_says_so() {
    const REVERTED: &str =
        r#"{"id":"aa","blockNumber":85304800,"fee":345000,"receipt":{"result":"REVERT"}}"#;
    const LANDED: &str = r#"{"id":"aa","blockNumber":85304800,"receipt":{"net_usage":265}}"#;
    for (second, outcomes, in_flight) in [
        ("{}", &[][..], 1),
        (REVERTED, &[TxOutcome::Failed], 0),
        (LANDED, &[TxOutcome::Success], 0),
    ] {
        let fake = sender()
            .on(Route::TransactionInfoById, Answer::body(REVERTED))
            .on(Route::TransactionInfoById, Answer::body(second));
        let harness = ready(&fake).await;
        let signed = sent(&harness).await;
        let owner = hex::encode(body_of(OWNER));
        let listed = transfer_row(signed.txid.value(), 1_786_585_800_000, &owner, &owner, 1)
            .replace("SUCCESS", "REVERT");
        fake.always(Route::NativeHistory, history_page(&[&listed], None));

        let sink = FakeEventSink::new();
        harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        let mut reported: Vec<TxOutcome> =
            records(&sink.drain()).iter().map(|record| record.outcome).collect();
        reported.dedup();
        assert_eq!(reported.first(), outcomes.first(), "{second}: {reported:?}");
        assert_eq!(harness.adapter.in_flight(), in_flight, "{second}");
    }
}

#[tokio::test]
async fn bug_a_send_only_one_endpoint_knows_to_have_failed_ends_an_hour_after_its_window() {
    const REVERTED: &str =
        r#"{"id":"aa","blockNumber":85304800,"fee":345000,"receipt":{"result":"REVERT"}}"#;
    const LANDED: &str = r#"{"id":"aa","blockNumber":85304800,"receipt":{"net_usage":265}}"#;
    const HOUR_AFTER_EXPIRY: i64 = 600 + 3_600;
    for (secs, second, outcome) in [
        (HOUR_AFTER_EXPIRY, Answer::Transport, None),
        (HOUR_AFTER_EXPIRY + 3, Answer::Transport, Some(TxOutcome::Failed)),
        (HOUR_AFTER_EXPIRY + 3, Answer::body("{}"), Some(TxOutcome::Failed)),
        (HOUR_AFTER_EXPIRY + 3, Answer::body(LANDED), Some(TxOutcome::Success)),
    ] {
        let fake = sender()
            .on(Route::TransactionInfoById, Answer::body(REVERTED))
            .on(Route::TransactionInfoById, second.clone())
            .on(Route::TransactionById, Answer::body("{}"));
        let harness = ready(&fake).await;
        sent(&harness).await;
        fake.always(Route::NowBlock, head_after(secs));
        set_clock_after(&harness.clock, secs);
        let sink = FakeEventSink::new();
        harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        let reported = records(&sink.drain()).first().map(|record| record.outcome);
        assert_eq!(reported, outcome, "{second:?} after {secs} seconds");
        assert_eq!(harness.adapter.in_flight(), usize::from(outcome.is_none()));
    }
}

/// java-tron names both results of every contract call, and only a gateway in between can drop one.
/// It has no name for a code newer than itself, and gives its number.
#[tokio::test]
async fn bug_a_send_has_failed_if_either_result_of_its_receipt_says_so() {
    for (asset, results, outcome) in [
        (USDT_ASSET, r#""result":"FAILED","receipt":{}"#, TxOutcome::Failed),
        (USDT_ASSET, r#""result":"FAILED","receipt":{"result":"DEFAULT"}"#, TxOutcome::Failed),
        (USDT_ASSET, r#""receipt":{"result":17}"#, TxOutcome::Failed),
        (USDT_ASSET, r#""receipt":{}"#, TxOutcome::Success),
        (USDT_ASSET, r#""receipt":{"result":"DEFAULT"}"#, TxOutcome::Success),
        (USDT_ASSET, r#""receipt":{"result":"SUCCESS"}"#, TxOutcome::Success),
        (TRX, r#""result":"FAILED","receipt":{}"#, TxOutcome::Failed),
        (TRX, r#""receipt":{}"#, TxOutcome::Success),
    ] {
        let receipt = format!(r#"{{"id":"aa","blockNumber":85304800,"fee":345000,{results}}}"#);
        let fake = sender().on(Route::TransactionInfoById, Answer::body(&receipt));
        let harness = ready(&fake).await;
        let unsigned = harness.adapter.build_tx(&request(asset, RECIPIENT, 1)).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
        harness.adapter.broadcast(&signed).await.unwrap();

        let sink = FakeEventSink::new();
        harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        let [record] = records(&sink.drain()).try_into().expect("the send, once");
        let moved = Amount::from_base_units(u128::from(outcome != TxOutcome::Failed));
        assert_eq!((record.outcome, record.amount), (outcome, moved), "{asset:?}: {results}");
        assert_eq!(harness.adapter.in_flight(), 0, "a settled block is the end of it");
    }
}

#[tokio::test]
async fn a_send_with_no_receipt_inside_its_window_is_resent_not_rebuilt() {
    let fake = sender().on(Route::TransactionInfoById, Answer::body("{}"));
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;
    harness.fake.forget_calls();

    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    assert!(records(&sink.drain()).is_empty(), "nothing is reported about a transaction in flight");
    assert_eq!(harness.adapter.in_flight(), 1);
    assert_eq!(harness.fake.count(Route::BroadcastHex), 1, "the identical bytes went out again");
    let resent = harness.fake.last_body(Route::BroadcastHex).expect("a body");
    assert!(
        resent.contains(&hex::encode(signed.raw.as_bytes())),
        "a resend is the same bytes, because a rebuild would be a second transaction"
    );
}

#[tokio::test]
async fn a_send_whose_window_has_closed_and_that_a_node_still_holds_is_not_reported_dead() {
    let fake = sender()
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body(r#"{"txID":"aa"}"#))
        .on(Route::NowBlock, head_after(PAST_EXPIRY_SECS));
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;

    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    assert_eq!(records(&sink.drain()), []);
    assert_eq!(harness.adapter.in_flight(), 1);
}

#[tokio::test]
async fn a_send_whose_window_has_closed_and_that_no_node_holds_is_reported_dead() {
    let fake = sender()
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body("{}"))
        // Queued after the shared head block, so the build reads that one and the pass this one.
        .on(Route::NowBlock, head_after(PAST_EXPIRY_SECS));
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;
    harness.clock.set_unix_millis(0);

    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    let reported = records(&sink.drain());
    let record = reported.first().expect("a dead send is reported");
    assert_eq!(record.txid, signed.txid);
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.amount, Amount::from_base_units(1_000_000), "what was attempted");
    assert_eq!(record.fee, Some(Amount::ZERO), "nothing was charged, because nothing ran");
    assert_eq!(record.height, None);
    assert_eq!(
        record.timestamp,
        Some(1_786_599_999),
        "the head block that decided the expiry, not the signer's clock"
    );
    assert_eq!(harness.adapter.in_flight(), 0, "past its window it can never land");
}

#[tokio::test]
async fn a_follow_up_that_will_not_answer_leaves_the_send_alone() {
    let fake = sender().on(Route::TransactionInfoById, Answer::Transport);
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;
    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    assert!(records(&sink.drain()).is_empty());
    assert_eq!(
        harness.adapter.in_flight(),
        1,
        "a pass that could not ask has not learned anything"
    );
}

#[tokio::test]
async fn a_send_survives_a_restart_because_it_was_written_before_the_bytes_left() {
    let fake = sender().on(
        Route::TransactionInfoById,
        Answer::body(r#"{"id":"aa","blockNumber":85304900,"fee":265000}"#),
    );
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;
    let stored = harness
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::TronSends)
        .await
        .unwrap()
        .expect("the send was written");
    assert!(
        stored.with_bytes(|bytes| String::from_utf8_lossy(bytes).contains(signed.txid.value())),
        "the record names the transaction a restart has to ask about"
    );

    let restarted = TronAdapter::new(
        Arc::<FakeNode>::clone(&fake),
        Arc::<MemoryCursorStore>::clone(&harness.cursors),
        Arc::new(FakeClock::default()),
        &[],
    );
    restarted.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    assert_eq!(restarted.in_flight(), 1, "the send is picked up again");

    let sink = FakeEventSink::new();
    restarted.sync(harness.deadline(), &sink).await.unwrap();
    let events = sink.drain();
    let listed = detected(&events);
    assert!(listed[0].is_only_broadcast(), "in case the broadcast never recorded it");
    let reported = records(&events);
    assert_eq!(reported.first().map(|record| record.txid.clone()), Some(signed.txid.clone()));
}

#[tokio::test]
async fn a_follow_up_runs_before_the_history_walk() {
    let fake = sender().on(
        Route::TransactionInfoById,
        Answer::body(r#"{"id":"aa","blockNumber":85304900,"fee":0}"#),
    );
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;
    harness.fake.forget_calls();
    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();

    let calls = harness.fake.calls();
    let receipt = calls
        .iter()
        .position(|call| call.route == Route::TransactionInfoById)
        .expect("the follow-up asked for the receipt");
    let history = calls
        .iter()
        .position(|call| call.route == Route::NativeHistory)
        .expect("the walk read the history");
    assert!(
        receipt < history,
        "a transaction that has just landed is reported from its own receipt rather than \
         waiting for an indexer"
    );
}

#[tokio::test]
async fn a_pass_whose_deadline_has_passed_leaves_the_send_alone() {
    let fake = sender().on(Route::TransactionInfoById, Answer::body("{}"));
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;
    let sink = FakeEventSink::new();
    harness.adapter.sync(Deadline::EXPIRED, &sink).await.unwrap();
    assert_eq!(harness.fake.count(Route::TransactionInfoById), 0);
    assert_eq!(harness.adapter.in_flight(), 1);
    assert!(records(&sink.drain()).is_empty());
}

async fn unwritable(fake: &Arc<FakeNode>) -> (TronAdapter, Arc<MemoryCursorStore>, Arc<FakeClock>) {
    let store = Arc::new(MemoryCursorStore::default());
    let clock = Arc::new(clock_at_head());
    let adapter = TronAdapter::new(
        Arc::<FakeNode>::clone(fake),
        Arc::<MemoryCursorStore>::clone(&store),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER)]).await.expect("the watch set is admitted");
    (adapter, store, clock)
}

#[tokio::test]
async fn a_send_whose_record_could_not_be_written_never_goes_out() {
    let fake = sender()
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body("{}"));
    let (adapter, store, clock) = unwritable(&fake).await;
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();

    store.reservation_refusal().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.expect_err("an unrecorded send never leaves");
    assert!(!matches!(error, ChainError::Rejected(_)), "{error:?}");
    assert_eq!(fake.count(Route::BroadcastHex), 0, "the failed write stopped the send");

    let sink = FakeEventSink::new();
    adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
    assert_eq!(
        fake.count(Route::BroadcastHex),
        0,
        "the broadcast reported failure, so no later pass may put these bytes on the network"
    );
}

#[tokio::test]
async fn a_send_whose_record_could_not_be_written_leaves_no_record_when_its_window_closes() {
    let fake = sender()
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body("{}"))
        .on(Route::NowBlock, head_after(PAST_EXPIRY_SECS));
    let (adapter, store, clock) = unwritable(&fake).await;
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    store.reservation_refusal().store(true, Ordering::SeqCst);
    adapter.broadcast(&signed).await.expect_err("an unrecorded send never leaves");
    store.reservation_refusal().store(false, Ordering::SeqCst);
    fake.forget_calls();

    let sink = FakeEventSink::new();
    adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
    assert!(
        records(&sink.drain()).is_empty(),
        "bytes that never reached the network are not a failed transaction"
    );
    assert_eq!(
        fake.count(Route::TransactionInfoById) + fake.count(Route::TransactionById),
        0,
        "nothing is asked about a transaction no endpoint was ever given"
    );
    assert_eq!(adapter.in_flight(), 0, "its window has closed, so nothing is left to follow");
}

#[tokio::test]
async fn unreadable_stored_sends_block_every_build_broadcast_and_pass() {
    let fake = sender();
    let original = ready(&fake).await;
    let signed = sent(&original).await;
    for bytes in [
        b"not json".as_slice(),
        br#"{"version":99,"pending":[]}"#,
        br#"{"version":1,"pending":[{}]}"#,
    ] {
        let cursors = Arc::new(MemoryCursorStore::new());
        cursors
            .reserve(
                CursorScope::Address(1),
                ReservationSlot::TronSends,
                CursorBytes::copied(bytes),
            )
            .await
            .unwrap();
        let restarted = TronAdapter::new(
            Arc::<FakeNode>::clone(&fake),
            Arc::<MemoryCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&original.clock),
            &[],
        );
        fake.forget_calls();
        assert!(restarted.set_watch_set(&[watched(1, OWNER)]).await.is_err());
        assert!(restarted.set_watch_set(&[watched(1, OWNER)]).await.is_err());
        restarted.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap_err();
        restarted.broadcast(&signed).await.unwrap_err();
        restarted.sync(original.deadline(), &FakeEventSink::new()).await.unwrap_err();
        assert_eq!(cursors.reserve_count(), 1);
        assert!(
            cursors
                .load_reservation(CursorScope::Address(1), ReservationSlot::TronSends)
                .await
                .unwrap()
                .unwrap()
                .with_bytes(|stored| stored == bytes)
        );
    }
}

/// java-tron solidifies a block once 19 of the 27 super representatives build on it, and two calls
/// to one public gateway can reach nodes some blocks apart.
#[tokio::test]
async fn bug_a_send_is_not_reported_dead_before_the_blocks_it_could_be_in_are_solidified() {
    let fake = sender()
        .on(Route::NowBlock, head_after(603))
        .on(Route::NowBlock, head_after(615))
        .on(Route::TransactionById, Answer::body("{}"))
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(
            Route::TransactionInfoById,
            Answer::body(r#"{"id":"aa","blockNumber":85305113,"fee":265000}"#),
        );
    let harness = ready(&fake).await;
    let _ = sent(&harness).await;

    let sink = FakeEventSink::new();
    let mut outcomes = Vec::new();
    for _ in 0..2u8 {
        harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        outcomes.extend(records(&sink.drain()).into_iter().map(|record| record.outcome));
    }
    assert_eq!(
        outcomes,
        [TxOutcome::Success],
        "a send mined in its last block is not first reported failed by a head one block past its \
         expiration"
    );
}

/// java-tron's `Manager.switchFork` puts the transactions of a dropped block back in the pool.
#[tokio::test]
async fn bug_a_send_a_fork_took_out_of_its_block_is_reported_as_no_longer_in_one() {
    let fake = sender()
        .on(Route::NowBlock, head_after(3))
        .on(Route::NowBlock, head_after(30))
        .on(Route::NowBlock, head_after(90))
        .on(
            Route::TransactionInfoById,
            Answer::body(r#"{"id":"aa","blockNumber":85304914,"blockTimeStamp":1786585809000}"#),
        )
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body(r#"{"txID":"aa"}"#));
    let harness = ready(&fake).await;
    let signed = sent(&harness).await;

    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
    let mut events = sink.drain();
    assert_eq!(block_kept(&events, signed.txid.value()), Some(85_304_914), "the send landed");
    for _ in 0..3u8 {
        harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        events.extend(sink.drain());
    }
    assert_eq!(
        block_kept(&events, signed.txid.value()),
        None,
        "a send back in the pool, with no receipt thirty blocks on, does not go on gaining \
         confirmations in the block that lost it"
    );
}
