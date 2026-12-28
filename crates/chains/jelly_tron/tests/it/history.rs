use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, Clock as _,
    test_util::{
        ControlledCursorStore, FakeClock, FakeEventSink, MemoryCursorStore, balances, endpoint,
        records,
    },
};
use jelly_net::NetError;
use jelly_tron::{
    Answered, Request, Route, TronAdapter, TronConfig, TronError, TronNode,
    test_util::{
        OWNER, OWNER_KEY, RECIPIENT, TRX_OWNER, TRX_OWNER_HEX, TRX_RECIPIENT, TRX_RECIPIENT_HEX,
        USDT,
    },
};
use parking_lot::Mutex;

use crate::common::{
    Answer, FakeNode, HISTORY_SWEEP, Harness, TRX, USDT_ASSET, account, balances_only, block_kept,
    clock_at_head, fixture, head_after, history_page, key_material, pass, quiet_history, ready,
    request, returned, sender, transfer_row, txids, watched, watching_owner, word,
};

fn reads(harness: &Harness) -> [usize; 3] {
    let calls = harness.fake.calls();
    harness.fake.forget_calls();
    [Route::NativeHistory, Route::TokenHistory, Route::InternalHistory]
        .map(|route| calls.iter().filter(|call| call.route == route).count())
}

#[tokio::test]
async fn a_pass_that_sees_no_news_reads_no_history() {
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 1], "the first pass reads every stream");

    for _ in 0..3u8 {
        harness.clock.advance(Duration::from_secs(12));
        pass(&harness, &sink).await;
        assert_eq!(reads(&harness), [0, 0, 0], "nothing moved, so nothing was asked");
    }
    assert_eq!(balances(&sink.drain()).len(), 12, "every pass still reports every balance");
}

#[tokio::test]
async fn a_trx_balance_change_is_read_in_the_pass_that_sees_it() {
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &FakeEventSink::new()).await;
    pass(&harness, &FakeEventSink::new()).await;
    harness.fake.forget_calls();

    let paid = "c1".repeat(32);
    let row = transfer_row(&paid, 1_786_585_800_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 1_000_000);
    fake.always(Route::NativeHistory, history_page(&[row.as_str()], None))
        .always(Route::Account, account(TRX_OWNER, 8_000_000));
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(
        reads(&harness),
        [1, 1, 0],
        "the native row explains the move, so no contract's transfer is looked for"
    );
    assert_eq!(txids(&records(&sink.drain())), vec![paid.as_str()]);

    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "reported news is not read again");
}

#[tokio::test]
async fn a_token_balance_change_is_read_in_the_pass_that_sees_it() {
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &FakeEventSink::new()).await;
    pass(&harness, &FakeEventSink::new()).await;
    harness.fake.forget_calls();

    let paid = "d1".repeat(32);
    let row = format!(
        r#"{{"transaction_id":"{paid}","token_info":{{"address":"{USDT}"}},
            "block_timestamp":1786585800000,
            "from":"{TRX_RECIPIENT}","to":"{TRX_OWNER}","type":"Transfer","value":"5"}}"#
    );
    fake.on_matching(Route::ConstantContract, USDT, returned(&word(30_577_741_507)))
        .on(Route::TransactionInfoById, Answer::body(r#"{"blockNumber":85304900}"#))
        .always(Route::TokenHistory, history_page(&[row.as_str()], None));
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 0], "no TRX moved, so no contract's transfer is looked for");
    let reported = records(&sink.drain());
    assert_eq!(txids(&reported), vec![paid.as_str()]);
    assert_eq!(reported.first().map(|record| record.asset), Some(USDT_ASSET));

    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "reported news is not read again");
}

#[tokio::test]
async fn an_own_send_is_read_as_it_lands_and_settles() {
    let fake = sender();
    let harness = ready(&fake).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    pass(&harness, &sink).await;
    harness.fake.forget_calls();

    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    harness.adapter.broadcast(&signed).await.unwrap();

    fake.on(
        Route::TransactionInfoById,
        Answer::body(r#"{"id":"aa","blockNumber":85304913,"fee":0}"#),
    );
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 0], "a send landing is news");

    fake.always(
        Route::TransactionInfoById,
        Answer::body(r#"{"id":"aa","blockNumber":85304890,"fee":0}"#),
    );
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 0], "a send settling is news");
    assert_eq!(harness.adapter.in_flight(), 0);

    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "a send no longer followed is no news");
}

#[tokio::test]
async fn an_unfinished_walk_stays_due_until_it_is_done() {
    let [r1, r2, r3, r4, r5, r6] = [1, 2, 3, 4, 5, 6].map(received);
    let fake = balances_only(TRX_OWNER)
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")))
        .on(Route::NativeHistory, history_page(&[r3.as_str(), r2.as_str()], Some("FpOlder")))
        .on_matching(
            Route::NativeHistory,
            &up_to(2),
            history_page(&[r1.as_str()], Some("FpOldest")),
        )
        .on_matching(Route::NativeHistory, &up_to(1), Answer::body(fixture!("page_empty")));
    let config = TronConfig { forward_pages: 1, backfill_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    let sink = FakeEventSink::new();

    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [2, 1, 1], "the newest page and one older page");
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [2, 0, 0], "the backfill goes on with nothing new");
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "and stops once it reaches the end");
    assert_eq!(records(&sink.drain()).len(), 3);

    fake.always(Route::NativeHistory, history_page(&[r6.as_str(), r5.as_str()], Some("FpNewer")))
        .on_matching(
            Route::NativeHistory,
            &up_to(5),
            history_page(&[r4.as_str(), r3.as_str()], None),
        )
        .always(Route::Account, account(TRX_OWNER, 7_000_015));
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 1]);

    harness.clock.advance(Duration::from_secs(61));
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 1], "the walk goes on and the first rereads are due");
    assert_eq!(txids(&records(&sink.drain())), vec![txid_of(6), txid_of(5), txid_of(4)]);

    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "caught up and nothing new");
}

#[tokio::test]
async fn a_backfill_page_that_fails_keeps_what_the_forward_walk_reported() {
    let [r1, r2] = [101, 102].map(received);
    let fake = balances_only(TRX_OWNER)
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")))
        .on(Route::NativeHistory, history_page(&[r2.as_str()], Some("FpOlder")))
        .on_matching(Route::NativeHistory, &up_to(102), Answer::Status(503))
        .on_matching(Route::NativeHistory, &up_to(102), history_page(&[r1.as_str()], None));
    let config = TronConfig { forward_pages: 1, backfill_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    let sink = FakeEventSink::new();

    pass(&harness, &sink).await;
    assert_eq!(txids(&records(&sink.drain())), vec![txid_of(102)]);
    pass(&harness, &sink).await;
    assert_eq!(
        txids(&records(&sink.drain())),
        vec![txid_of(101)],
        "the retry reads only the page that failed"
    );
}

#[tokio::test]
async fn a_cold_address_is_read_on_its_first_pass() {
    let fake = quiet_history(&balances_only(TRX_OWNER)).on_matching(
        Route::Account,
        OWNER,
        account(OWNER, 1),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let history_of = |address: &str| {
        let calls = harness.fake.calls();
        calls.iter().filter(|call| call.route.is_indexer() && call.path.contains(address)).count()
    };
    let both = [watched(4, TRX_OWNER), watched(1, OWNER)];

    harness.fake.forget_calls();
    harness.adapter.set_watch_set(&both).await.unwrap();
    pass(&harness, &sink).await;
    assert_eq!(history_of(OWNER), 3, "a new address is read on every stream at once");
    assert_eq!(history_of(TRX_OWNER), 0, "the address already read had no news");

    harness.adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.unwrap();
    pass(&harness, &sink).await;
    harness.fake.forget_calls();
    harness.adapter.set_watch_set(&both).await.unwrap();
    pass(&harness, &sink).await;
    assert_eq!(history_of(OWNER), 3, "an address watched again is read at once");
    assert_eq!(history_of(TRX_OWNER), 0);
}

#[tokio::test]
async fn a_restart_reads_every_address_once() {
    let oldest =
        transfer_row(&"e0".repeat(32), 1_786_575_000_000, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5);
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[oldest.as_str()], None))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &FakeEventSink::new()).await;
    pass(&harness, &FakeEventSink::new()).await;
    harness.fake.forget_calls();

    let sent = "e1".repeat(32);
    let newer = transfer_row(&sent, 1_786_585_100_000, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5);
    fake.always(Route::NativeHistory, history_page(&[newer.as_str(), oldest.as_str()], None))
        .always(Route::Account, account(TRX_OWNER, 6_999_995));
    let restarted = TronAdapter::new(
        Arc::<FakeNode>::clone(&fake),
        Arc::<MemoryCursorStore>::clone(&harness.cursors),
        Arc::<FakeClock>::clone(&harness.clock),
        &[],
    );
    restarted.set_watch_set(&[watched(4, TRX_OWNER)]).await.unwrap();

    let sink = FakeEventSink::new();
    restarted.sync(harness.deadline(), &sink).await.unwrap();
    assert_eq!(reads(&harness), [1, 1, 1], "a restart reads every stream once");
    assert_eq!(txids(&records(&sink.drain())), vec![sent.as_str()]);

    restarted.sync(harness.deadline(), &sink).await.unwrap();
    assert_eq!(reads(&harness), [0, 0, 0], "and then only on news");
}

#[tokio::test]
async fn a_quiet_address_is_read_at_growing_intervals_up_to_the_sweep() {
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    harness.fake.forget_calls();

    for wait in [60, 120, 240, 480, 600, 600].map(Duration::from_secs) {
        harness.clock.advance(wait.saturating_sub(Duration::from_secs(1)));
        pass(&harness, &sink).await;
        assert_eq!(reads(&harness), [0, 0, 0], "not due before {wait:?}");

        harness.clock.advance(Duration::from_secs(1));
        pass(&harness, &sink).await;
        assert_eq!(reads(&harness), [1, 1, 1], "due after {wait:?}");
    }
}

/// Modeled on keyless `TronGrid` sessions, which answer the first stream and refuse the rest.
#[tokio::test]
async fn a_stream_the_indexer_refused_is_read_again_within_a_minute() {
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, Answer::Status(429))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    for _ in 0..2u8 {
        pass(&harness, &sink).await;
        harness.clock.advance(Duration::from_secs(60));
    }
    harness.fake.forget_calls();
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 1, 0], "only the refused stream is due");
}

#[tokio::test]
async fn a_change_the_indexer_reports_a_pass_late_is_read_again_and_then_left_alone() {
    let oldest =
        transfer_row(&"f0".repeat(32), 1_786_585_000_000, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5);
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[oldest.as_str()], None))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &FakeEventSink::new()).await;
    harness.fake.forget_calls();

    fake.always(Route::Account, account(TRX_OWNER, 6_999_995));
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(
        reads(&harness),
        [1, 1, 1],
        "nothing explains the move yet, so a contract's transfer is looked for too"
    );
    assert!(records(&sink.drain()).is_empty(), "the indexer has nothing yet");

    let sent = "f1".repeat(32);
    let newer = transfer_row(&sent, 1_786_585_100_000, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5);
    fake.always(Route::NativeHistory, history_page(&[newer.as_str(), oldest.as_str()], None));
    harness.clock.advance(Duration::from_secs(12));
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 0], "unreported news is read again");
    assert_eq!(txids(&records(&sink.drain())), vec![sent.as_str()]);

    harness.clock.advance(Duration::from_secs(12));
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "reported news is not read again");
}

#[tokio::test]
async fn a_move_no_transfer_explains_is_read_every_pass_only_for_a_short_window() {
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &FakeEventSink::new()).await;
    harness.fake.forget_calls();

    fake.always(Route::Account, account(TRX_OWNER, 6_000_000));
    let mut seen = Vec::new();
    for _ in 0..10u8 {
        pass(&harness, &FakeEventSink::new()).await;
        seen.push(reads(&harness));
        harness.clock.advance(Duration::from_secs(12));
    }
    let mut expected = vec![[1, 1, 1]; 5];
    expected.extend([[0, 0, 0]; 4]);
    expected.push([1, 1, 1]);
    assert_eq!(seen, expected, "every pass for a minute, then a reread a minute later");
}

#[tokio::test]
async fn a_payment_listed_late_below_a_newer_one_is_still_reported_once() {
    let newer = "c3".repeat(32);
    let late = "c4".repeat(32);
    let newer_row = transfer_row(&newer, 1_786_585_700_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 7);
    let late_row = transfer_row(&late, 1_786_585_600_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 9);
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[newer_row.as_str()], None))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(txids(&records(&sink.drain())), vec![newer.as_str()]);

    fake.always(Route::NativeHistory, history_page(&[newer_row.as_str(), late_row.as_str()], None))
        .always(Route::NowBlock, head_after(60));
    harness.clock.advance(Duration::from_secs(60));
    pass(&harness, &sink).await;
    assert_eq!(
        txids(&records(&sink.drain())),
        vec![late.as_str()],
        "the reread reaches below the newest row it reported"
    );

    harness.fake.forget_calls();
    harness.clock.advance(Duration::from_secs(120));
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 1], "the second reread is due");
    assert!(records(&sink.drain()).is_empty(), "and reports neither row again");
}

#[tokio::test]
async fn rows_the_engine_dropped_with_their_cursor_are_reported_again() {
    let paid = "c5".repeat(32);
    let row = transfer_row(&paid, 1_786_585_800_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 7);
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[row.as_str()], None))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let cursors = Arc::new(ControlledCursorStore::default());
    let clock = Arc::new(clock_at_head());
    let adapter = TronAdapter::new(
        Arc::<FakeNode>::clone(&fake),
        Arc::<ControlledCursorStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.unwrap();
    let sink = FakeEventSink::new();

    adapter.sync(clock.deadline_in(Duration::from_secs(60)), &sink).await.unwrap();
    assert_eq!(txids(&records(&sink.drain())), vec![paid.as_str()]);
    cursors.discard();

    clock.advance(HISTORY_SWEEP);
    adapter.sync(clock.deadline_in(Duration::from_secs(60)), &sink).await.unwrap();
    assert_eq!(
        txids(&records(&sink.drain())),
        vec![paid.as_str()],
        "the stored cursor no longer vouches for the row"
    );
}

fn txid_of(n: i64) -> String {
    format!("{n:02x}").repeat(32)
}

const fn received_millis(n: i64) -> i64 {
    1_786_575_000_000 + n * 100_000
}

fn received(n: i64) -> String {
    transfer_row(&txid_of(n), received_millis(n), TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5)
}

/// The query for the page below one that ends with `received(n)`.
fn up_to(n: i64) -> String {
    format!("max_timestamp={}", received_millis(n))
}

async fn reported_by_four_sweeps(harness: &Harness) -> Vec<String> {
    let sink = FakeEventSink::new();
    for _ in 0..4u8 {
        harness.clock.advance(HISTORY_SWEEP);
        pass(harness, &sink).await;
    }
    txids(&records(&sink.drain())).into_iter().map(ToOwned::to_owned).collect()
}

#[tokio::test]
async fn bug_a_history_that_was_empty_at_first_is_read_past_the_forward_budget_later() {
    let [older, newer, newest] = [1, 2, 3].map(received);
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let config = TronConfig { forward_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    pass(&harness, &FakeEventSink::new()).await;

    fake.always(
        Route::NativeHistory,
        history_page(&[newest.as_str(), newer.as_str()], Some("FpOlder")),
    )
    .on_matching(Route::NativeHistory, &up_to(2), history_page(&[older.as_str()], None));
    let reported = reported_by_four_sweeps(&harness).await;
    assert!(
        reported.contains(&txid_of(1)),
        "the payment below the newest page is reported by a later pass: {reported:?}"
    );
}

#[tokio::test]
async fn bug_a_walk_finished_hours_later_still_rereads_the_lag_it_began_under() {
    let [oldest, older, newer, late, newest] = [1, 2, 102, 103, 105].map(received);
    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&[oldest.as_str()], None));
    let config = TronConfig { forward_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    pass(&harness, &FakeEventSink::new()).await;

    fake.always(
        Route::NativeHistory,
        history_page(&[newest.as_str(), newer.as_str()], Some("FpOlder")),
    );
    harness.clock.advance(HISTORY_SWEEP);
    pass(&harness, &FakeEventSink::new()).await;

    fake.always(
        Route::NativeHistory,
        history_page(&[&newest, &late, &newer, &older, &oldest].map(String::as_str), None),
    )
    .on_matching(
        Route::NativeHistory,
        &up_to(102),
        history_page(&[older.as_str(), oldest.as_str()], None),
    )
    .always(Route::NowBlock, head_after(7_200));
    let reported = reported_by_four_sweeps(&harness).await;
    assert!(
        reported.contains(&txid_of(103)),
        "a payment listed only after the walk read past it is reported, though the walk ends two \
         hours later: {reported:?}"
    );
}

#[tokio::test]
async fn bug_an_empty_page_above_a_known_frontier_does_not_end_an_unfinished_backfill() {
    let [oldest, older, newest] = [1, 2, 3].map(received);
    let newest_page = history_page(&[newest.as_str()], Some("FpOlder"));
    let fake = quiet_history(&balances_only(TRX_OWNER));
    fake.always(Route::NativeHistory, newest_page.clone())
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::NativeHistory, newest_page)
        .on_matching(
            Route::NativeHistory,
            &up_to(3),
            history_page(&[older.as_str()], Some("FpOldest")),
        )
        .on_matching(Route::NativeHistory, &up_to(2), history_page(&[oldest.as_str()], None));
    let config = TronConfig { forward_pages: 1, backfill_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    let reported = reported_by_four_sweeps(&harness).await;
    assert!(
        reported.contains(&txid_of(1)),
        "one empty answer for an address with recorded history does not write off its older rows: \
         {reported:?}"
    );
}

#[tokio::test]
async fn bug_an_answer_without_rows_does_not_end_the_history() {
    const NO_DATA: &str = r#"{"success":true}"#;
    let [oldest, older, newer, newest] = [1, 2, 3, 4].map(received);
    let config = TronConfig { forward_pages: 1, backfill_pages: 1, ..TronConfig::default() };

    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&[newest.as_str()], Some("Fp1")))
        .on_matching(Route::NativeHistory, &up_to(4), Answer::body(NO_DATA))
        .on_matching(Route::NativeHistory, &up_to(4), history_page(&[older.as_str()], None));
    let harness = watching_owner(&fake, config.clone()).await;
    let reported = reported_by_four_sweeps(&harness).await;
    assert!(reported.contains(&txid_of(2)), "below the first page: {reported:?}");

    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&[oldest.as_str()], None));
    let harness = watching_owner(&fake, config).await;
    pass(&harness, &FakeEventSink::new()).await;
    fake.always(Route::NativeHistory, history_page(&[newest.as_str()], Some("Fp1")))
        .on_matching(Route::NativeHistory, &up_to(4), Answer::body(NO_DATA))
        .on_matching(
            Route::NativeHistory,
            &up_to(4),
            history_page(&[newer.as_str(), older.as_str(), oldest.as_str()], None),
        );
    let reported = reported_by_four_sweeps(&harness).await;
    assert!(reported.contains(&txid_of(2)), "between two walks: {reported:?}");
}

/// On 2026-12-24, keyless `TronGrid` answered most history pages asked for right after another
/// with 429.
#[derive(Debug)]
struct RefusesBackToBack {
    inner: Arc<FakeNode>,
    has_just_answered: AtomicBool,
}

#[async_trait]
impl TronNode for RefusesBackToBack {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        if request.route() == Route::NativeHistory
            && self.has_just_answered.fetch_not(Ordering::SeqCst)
        {
            let refusal = NetError::RateLimited { endpoint: endpoint(), retry_after: None };
            return Err(TronError::Net(refusal));
        }
        self.inner.call(request).await
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        self.inner.broadcast(preferred, fallback).await
    }
}

#[tokio::test]
async fn bug_a_page_refused_partway_through_a_walk_keeps_the_pages_already_read() {
    let [oldest, older, newer] = [1, 2, 3].map(received);
    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&[oldest.as_str()], None));
    let node =
        RefusesBackToBack { inner: Arc::clone(&fake), has_just_answered: AtomicBool::new(false) };
    let clock = Arc::new(clock_at_head());
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter = TronAdapter::new(
        Arc::new(node),
        Arc::<MemoryCursorStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.unwrap();
    let harness = Harness { fake, cursors, clock, adapter };
    pass(&harness, &FakeEventSink::new()).await;

    harness
        .fake
        .always(Route::NativeHistory, history_page(&[newer.as_str()], Some("FpOlder")))
        .on_matching(
            Route::NativeHistory,
            &up_to(3),
            history_page(&[older.as_str(), oldest.as_str()], None),
        );
    let reported = reported_by_four_sweeps(&harness).await;
    assert!(
        reported.contains(&txid_of(2)),
        "a walk refused its second page goes on from there, not from the newest page every time: \
         {reported:?}"
    );
}

/// Answers as `TronGrid` did on 2026-12-24, when a fingerprint sent with another limit or time bound
/// than it came from got HTTP 400 and `max_timestamp` was inclusive.
#[derive(Debug)]
struct Indexer {
    inner: Arc<FakeNode>,
    /// The time and size of each, newest first.
    rows: Mutex<Vec<(i64, usize)>>,
    /// A fingerprint an earlier edition gave out gets HTTP 400 too.
    edition: AtomicUsize,
}

impl Indexer {
    const MAX_BYTES: usize = 1_000;

    fn page(&self, query: &str) -> Result<String, NetError> {
        let asked = |name: &str| {
            query.split('&').find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
        };
        let number = |text: &str| text.parse::<usize>().expect("a number");
        let edition = self.edition.load(Ordering::SeqCst);
        let bounds = hex::encode(query.split("&fingerprint").next().unwrap_or_default());
        let bounds = format!("{edition}{bounds}");
        let rows = self.rows.lock();
        let start = if let Some(fingerprint) = asked("fingerprint") {
            let (given_for, start) = fingerprint.split_once('_').expect("a fingerprint");
            if given_for != bounds {
                return Err(NetError::Status { endpoint: endpoint(), status: 400 });
            }
            number(start)
        } else {
            let until: i64 =
                asked("max_timestamp").map_or(i64::MAX, |text| text.parse().expect("a time"));
            rows.iter().take_while(|(time, _)| *time > until).count()
        };
        let row_count = rows.len();
        let end = row_count.min(start + number(asked("limit").expect("a limit")));
        let listed = &rows[start..end];
        if listed.iter().map(|(_, bytes)| bytes).sum::<usize>() > Self::MAX_BYTES {
            let max_bytes = Self::MAX_BYTES;
            return Err(NetError::TooLarge { endpoint: endpoint(), max_bytes });
        }
        let rows: Vec<String> = (start..end)
            .zip(listed)
            .map(|(index, (time, _))| {
                let txid = format!("{:064x}", row_count - index);
                transfer_row(&txid, *time, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5)
            })
            .collect();
        let next = if end < row_count {
            format!(r#""fingerprint":"{bounds}_{end}""#)
        } else {
            String::new()
        };
        Ok(format!(r#"{{"data":[{}],"meta":{{{next}}}}}"#, rows.join(",")))
    }
}

#[async_trait]
impl TronNode for Indexer {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        if request.route() != Route::NativeHistory {
            return self.inner.call(request).await;
        }
        let page = self.page(request.query()).map_err(TronError::Net)?;
        Ok(Answered::new(endpoint(), request.route(), page))
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        self.inner.broadcast(preferred, fallback).await
    }
}

async fn over_indexer(
    rows: Vec<(i64, usize)>,
    config: TronConfig,
) -> (Arc<Indexer>, Arc<FakeClock>, TronAdapter) {
    let indexer = Arc::new(Indexer {
        inner: quiet_history(&balances_only(TRX_OWNER)),
        rows: Mutex::new(rows),
        edition: AtomicUsize::new(0),
    });
    let clock = Arc::new(clock_at_head());
    let adapter = TronAdapter::new(
        Arc::<Indexer>::clone(&indexer),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    )
    .config(config);
    adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.expect("the owner is watched");
    (indexer, clock, adapter)
}

#[tokio::test]
async fn bug_a_walk_whose_stored_fingerprint_is_refused_still_reports_every_payment() {
    const PAID_TOGETHER: usize = 120;
    let first = vec![(1_786_570_000_000, 1)];
    // One block fills more than two pages, and only a fingerprint gets past the first.
    let block = vec![(1_786_580_000_000, 1); PAID_TOGETHER];
    let config = TronConfig { forward_pages: 1, backfill_pages: 1, ..TronConfig::default() };
    for (has_older_frontier, refused_from) in [(false, 1), (true, 3)] {
        let whole = [block.clone(), first.clone()].concat();
        let rows = if has_older_frontier { first.clone() } else { whole.clone() };
        let (indexer, clock, adapter) = over_indexer(rows, config.clone()).await;
        let sink = FakeEventSink::new();
        let mut reported = BTreeSet::new();
        for sweep in 0..12u8 {
            if sweep == 1 {
                indexer.rows.lock().clone_from(&whole);
            }
            if sweep == refused_from {
                indexer.edition.fetch_add(1, Ordering::SeqCst);
                indexer.rows.lock().insert(0, (1_786_585_000_000, 1));
            }
            let deadline = clock.deadline_in(Duration::from_secs(30));
            adapter.sync(deadline, &sink).await.unwrap();
            reported.extend(records(&sink.drain()).into_iter().map(|record| record.txid));
            clock.advance(HISTORY_SWEEP);
        }
        assert_eq!(
            reported.len(),
            1 + PAID_TOGETHER + 1,
            "the rows below the cut and the payment that came later, with a frontier below: \
             {has_older_frontier}"
        );
    }
}

#[tokio::test]
async fn large_rows_deep_in_a_history_are_read_and_so_is_everything_around_them() {
    let rows: Vec<(i64, usize)> = (0..230i64)
        .map(|index| {
            // Three of the large rows and a whole page of small ones each share a block.
            let block = match index {
                110..=112 => 110,
                150..=205 => 150,
                other => other,
            };
            let bytes = if (105..=116).contains(&index) { 600 } else { 1 };
            (1_786_585_000_000 - block * 3_000, bytes)
        })
        .collect();
    let row_count = rows.len();
    let (_, clock, adapter) = over_indexer(rows, TronConfig::default()).await;

    let sink = FakeEventSink::new();
    let mut reported = BTreeSet::new();
    for _ in 0..30u8 {
        let deadline = clock.deadline_in(Duration::from_secs(30));
        let progress = adapter.sync(deadline, &sink).await.unwrap();
        reported.extend(records(&sink.drain()).into_iter().map(|record| record.txid));
        if progress.is_history_complete {
            break;
        }
        clock.advance(Duration::from_secs(12));
    }
    assert_eq!(reported.len(), row_count, "every row is reported once the walk is done");
}

/// `TronGrid` lists the transactions of blocks that aren't solidified yet unless asked not to, and
/// java-tron's `Manager.switchFork` drops a block that lost a fork.
#[tokio::test]
async fn bug_a_payment_a_fork_dropped_is_no_longer_reported_as_mined() {
    let earlier = received(1);
    let dropped = transfer_row(&txid_of(2), 1_786_585_767_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5);
    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&[&dropped, &earlier].map(String::as_str), None))
        .always(Route::NowBlock, head_after(-36))
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body("{}"));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let mut events = sink.drain();
    assert_eq!(block_kept(&events, &txid_of(2)), Some(85_304_900), "two blocks deep");

    fake.always(Route::NativeHistory, history_page(&[earlier.as_str()], None))
        .always(Route::NowBlock, head_after(600));
    for _ in 0..4u8 {
        harness.clock.advance(HISTORY_SWEEP);
        pass(&harness, &sink).await;
    }
    events.extend(sink.drain());
    assert!(
        block_kept(&events, &txid_of(2)).is_none(),
        "a payment neither the indexer nor any node has two hundred blocks on does not stay \
         received in block 85304900"
    );
}
