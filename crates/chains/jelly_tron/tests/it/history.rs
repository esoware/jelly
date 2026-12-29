use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    fixture, head_after, history_page, key_material, pass, quiet_history, ready, request, returned,
    sender, transfer_row, txids, watched, watching_owner, word,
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

/// `TronGrid` lists a row up to an hour late, and its list of token transfers names no block. A block
/// comes every three seconds.
#[tokio::test]
async fn an_old_token_transfer_is_placed_by_its_time_and_costs_no_lookup() {
    for (age_secs, height, lookups) in [(3_601, 85_304_913 - 1_200, 0), (3_600, 80_000_000, 1)] {
        let row = format!(
            r#"{{"transaction_id":"aa","token_info":{{"address":"{USDT}"}},
                "block_timestamp":{},
                "from":"{TRX_RECIPIENT}","to":"{TRX_OWNER}","type":"Transfer","value":"5"}}"#,
            HEAD_MILLIS - age_secs * 1_000
        );
        let fake = quiet_history(&balances_only(TRX_OWNER))
            .always(Route::TokenHistory, history_page(&[row.as_str()], None))
            .on(Route::TransactionInfoById, Answer::body(r#"{"id":"aa","blockNumber":80000000}"#));
        let harness = watching_owner(&fake, TronConfig::default()).await;
        let sink = FakeEventSink::new();
        pass(&harness, &sink).await;
        let [record] = records(&sink.drain()).try_into().expect("the transfer");
        assert_eq!(record.height, Some(height), "{age_secs} seconds old");
        assert_eq!(fake.count(Route::TransactionInfoById), lookups, "{age_secs} seconds old");
    }
}

#[tokio::test]
async fn bug_a_sync_the_user_asked_for_reads_every_history() {
    let fake = quiet_history(&balances_only(TRX_OWNER));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    reads(&harness);

    harness.adapter.hurry();
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [1, 1, 1]);
    pass(&harness, &sink).await;
    assert_eq!(reads(&harness), [0, 0, 0], "one click is one read");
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
    fake.always(Route::NativeHistory, history_page(&[newer.as_str()], None))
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
    fake.always(Route::NativeHistory, history_page(&[newer.as_str()], None));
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

    fake.always(Route::NativeHistory, history_page(&[late_row.as_str(), newer_row.as_str()], None))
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
    let clock = Arc::new(FakeClock::default());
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

fn received(n: i64) -> String {
    transfer_row(&txid_of(n), 1_786_575_000_000 + n * 100_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5)
}

/// Answers as `TronGrid` did on 2026-12-28: a time bound is inclusive in both orders, a fingerprint
/// goes on under the query it came from, and the last page carries none.
#[derive(Debug)]
struct Indexer {
    inner: Arc<FakeNode>,
    /// Oldest first, by block time, number, and size.
    rows: Mutex<Vec<(i64, usize, usize)>>,
    /// History pages answered before one is refused.
    pages_left: AtomicUsize,
}

impl Indexer {
    const MAX_BYTES: usize = 1_000;

    fn page(&self, query: &str) -> Result<String, NetError> {
        if self.pages_left.fetch_sub(1, Ordering::Relaxed) == 0 {
            return Err(NetError::RateLimited { endpoint: endpoint(), retry_after: None });
        }
        let asked = |name: &str| {
            query.split('&').find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
        };
        let from_millis: i64 =
            asked("min_timestamp").map_or(0, |text| text.parse().expect("a time"));
        let mut rows = self.rows.lock().clone();
        rows.sort_unstable();
        rows.retain(|(millis, ..)| *millis >= from_millis);
        if asked("order_by") == Some("block_timestamp,desc") {
            rows.reverse();
        }
        let start: usize = asked("fingerprint").map_or(0, |text| text.parse().expect("a row"));
        let limit = asked("limit").and_then(|text| text.parse::<usize>().ok()).expect("a limit");
        let end = rows.len().min(start + limit);
        let listed = &rows[start..end];
        if listed.iter().map(|(.., bytes)| bytes).sum::<usize>() > Self::MAX_BYTES {
            let max_bytes = Self::MAX_BYTES;
            return Err(NetError::TooLarge { endpoint: endpoint(), max_bytes });
        }
        let next = (end < rows.len()).then(|| format!(r#""fingerprint":"{end}""#));
        let listed: Vec<String> = listed
            .iter()
            .map(|(millis, id, _)| {
                transfer_row(&format!("{id:x}"), *millis, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5)
            })
            .collect();
        let next = next.unwrap_or_default();
        Ok(format!(r#"{{"data":[{}],"meta":{{{next}}}}}"#, listed.join(",")))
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

struct Indexed {
    indexer: Arc<Indexer>,
    clock: Arc<FakeClock>,
    adapter: TronAdapter,
}

const HEAD_MILLIS: i64 = 1_786_585_806_000;

/// Payments of the day before the head, three seconds apart.
fn payments(ids: Range<usize>) -> Vec<(i64, usize, usize)> {
    ids.zip(0i64..).map(|(id, index)| (HEAD_MILLIS - 86_400_000 + index * 3_000, id, 1)).collect()
}

impl Indexed {
    async fn over(rows: Vec<(i64, usize, usize)>, history_pages: u32) -> Self {
        let indexer = Arc::new(Indexer {
            inner: quiet_history(&balances_only(TRX_OWNER)),
            rows: Mutex::new(rows),
            pages_left: AtomicUsize::new(usize::MAX),
        });
        let clock = Arc::new(FakeClock::default());
        let adapter = TronAdapter::new(
            Arc::<Indexer>::clone(&indexer),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
            &[],
        )
        .config(TronConfig { history_pages, ..TronConfig::default() });
        adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.expect("the owner is watched");
        Self { indexer, clock, adapter }
    }

    /// The payments a pass reported, and whether it finished the history.
    async fn pass(&self) -> (BTreeSet<usize>, bool) {
        let sink = FakeEventSink::new();
        let deadline = self.clock.deadline_in(Duration::from_secs(30));
        let progress = self.adapter.sync(deadline, &sink).await.expect("the pass completes");
        let ids = records(&sink.drain())
            .into_iter()
            .map(|record| usize::from_str_radix(record.txid.value(), 16).expect("an id"))
            .collect();
        (ids, progress.is_history_complete)
    }
}

/// The last payment of a full page waits for the next one, since the page can cut its block.
#[tokio::test]
async fn an_unfinished_walk_goes_on_where_it_stopped_and_shows_new_payments_meanwhile() {
    let indexed = Indexed::over(Vec::new(), 1).await;
    assert_eq!(indexed.pass().await, (BTreeSet::new(), true));
    *indexed.indexer.rows.lock() = payments(0..500);
    indexed.clock.advance(HISTORY_SWEEP);
    let (mut reported, is_complete) = indexed.pass().await;
    assert_eq!((&reported, is_complete), (&(0..199).chain(301..500).collect(), false));

    indexed.indexer.rows.lock().push((HEAD_MILLIS - 30_000, 700, 1));
    let (second, is_complete) = indexed.pass().await;
    assert!(second.contains(&700) && !is_complete);
    reported.extend(second);
    assert_eq!(reported, (0..500).chain([700]).collect());
    assert_eq!(indexed.pass().await, (BTreeSet::new(), true));
}

#[tokio::test]
async fn bug_a_page_refused_partway_through_a_walk_keeps_the_pages_already_read() {
    let indexed = Indexed::over(payments(0..500), 5).await;
    indexed.indexer.pages_left.store(1, Ordering::Relaxed);
    assert_eq!(indexed.pass().await, ((0..199).chain(301..500).collect(), false));
    assert_eq!(indexed.pass().await, ((199..301).collect(), true));
}

#[tokio::test]
async fn bug_a_page_of_rows_nobody_can_read_hides_no_newer_payment() {
    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&["7"], Some("Fp1")))
        .on_matching(Route::NativeHistory, "fingerprint=Fp1", history_page(&[&received(1)], None));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    assert!(pass(&harness, &sink).await.is_history_complete);
    assert_eq!(txids(&records(&sink.drain())), [txid_of(1)]);
}

#[tokio::test]
async fn bug_a_payment_listed_an_hour_late_is_read_although_the_walk_ended_hours_later() {
    let indexed = Indexed::over(payments(0..300), 1).await;
    indexed.indexer.rows.lock().push((HEAD_MILLIS - 600_000, 301, 1));
    assert!(!indexed.pass().await.1);

    indexed.indexer.rows.lock().push((HEAD_MILLIS - 900_000, 302, 1));
    indexed.indexer.inner.always(Route::NowBlock, head_after(7_200));
    let (reported, is_complete) = indexed.pass().await;
    assert!(is_complete);
    assert!(reported.contains(&302), "{reported:?}");
}

#[tokio::test]
async fn large_rows_deep_in_a_history_are_read_and_so_is_everything_around_them() {
    let rows = (0..600usize)
        .map(|index| {
            // Three of the large rows and more small ones than a page holds each share a block.
            let block = match index {
                110..=112 => 110,
                150..=405 => 150,
                other => other,
            };
            let bytes = if (105..=116).contains(&index) { 600 } else { 1 };
            (HEAD_MILLIS - 86_400_000 + i64::try_from(block).unwrap() * 3_000, index, bytes)
        })
        .collect();
    let indexed = Indexed::over(rows, 5).await;
    let mut reported = BTreeSet::new();
    for _ in 0..30u8 {
        let (ids, is_complete) = indexed.pass().await;
        reported.extend(ids);
        if is_complete {
            break;
        }
        indexed.clock.advance(Duration::from_secs(12));
    }
    assert_eq!(reported.len(), 600, "every row is reported once the walk is done");
}

/// `TronGrid` lists the transactions of blocks that aren't solidified yet unless asked not to, and
/// java-tron's `Manager.switchFork` drops a block that lost a fork.
#[tokio::test]
async fn bug_a_payment_a_fork_dropped_is_no_longer_reported_as_mined() {
    let earlier = received(1);
    let dropped = transfer_row(&txid_of(2), 1_786_585_767_000, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5);
    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, history_page(&[&earlier, &dropped].map(String::as_str), None))
        .always(Route::NowBlock, head_after(-36))
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body("{}"));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let mut events = sink.drain();
    assert_eq!(block_kept(&events, &txid_of(2)), Some(85_304_900), "two blocks deep");

    fake.always(Route::NativeHistory, history_page(&[], None))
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
