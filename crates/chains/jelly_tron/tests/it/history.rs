use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;
use std::{iter, mem};

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, Clock as _, TxId,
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
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tokio::runtime::Builder;

use crate::common::{
    Answer, FakeNode, HEAD_MILLIS, HISTORY_SWEEP, Harness, TRX, USDT_ASSET, account, balances_only,
    block_kept, clock_at_head, fixture, head_after, history_page, key_material, pass,
    quiet_history, ready, request, returned, sender, transfer_row, txids, watched, watching_owner,
    word,
};

const PROPERTY_SEED: u64 = 20_261_021;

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
    const HEAD: u64 = 85_304_913;
    for (age_secs, height, is_stand_in, lookups) in [
        (15_000_000, HEAD - 5_000_000, true, 0),
        (3_601, HEAD - 1_200, true, 0),
        (3_600, 80_000_000, false, 1),
    ] {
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
        assert_eq!(
            (record.height, record.has_stand_in_height),
            (Some(height), is_stand_in),
            "{age_secs} seconds old"
        );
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

const fn received_millis(n: i64) -> i64 {
    1_786_575_000_000 + n * 100_000
}

fn received(n: i64) -> String {
    transfer_row(&txid_of(n), received_millis(n), TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5)
}

/// How the indexer answers one request badly.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// As `TronGrid` did on 2026-12-24 for a page asked for right after another.
    TooMany,
    /// As it did that day for a fingerprint sent with another limit or time bound.
    BadFingerprint,
    NoList,
    NoRows,
}

/// Answers as `TronGrid` did on 2026-12-28: a time bound is inclusive in both orders, a fingerprint
/// goes on under the query it came from, and the last page carries none.
#[derive(Debug)]
struct Indexer {
    inner: Arc<FakeNode>,
    /// Oldest first.
    rows: Mutex<Vec<Listed>>,
    /// How many history calls to answer before one goes wrong.
    fault_after: Mutex<Option<(usize, Fault)>>,
    /// No page that would hold a row this old is ever answered.
    lost_before_millis: Mutex<Option<i64>>,
    queries: Mutex<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Listed {
    millis: i64,
    bytes: usize,
    /// Its transaction's.
    id: usize,
    is_readable: bool,
}

impl Listed {
    const fn new(id: usize, millis: i64) -> Self {
        Self { millis, bytes: 1, id, is_readable: true }
    }

    fn txid(&self) -> String {
        format!("{:064x}", self.id)
    }

    fn row(&self) -> String {
        let row = transfer_row(&self.txid(), self.millis, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5);
        if self.is_readable { row } else { row.replace(r#""txID":""#, r#""txID":7,"was":""#) }
    }
}

/// Payments three seconds apart, the last of them `last_secs` after the head.
fn payments(count: usize, last_secs: i64) -> Vec<Listed> {
    let millis = |id: usize| {
        let before = i64::try_from(count - id).expect("a small count") * 3;
        HEAD_MILLIS + (last_secs - before) * 1_000
    };
    (1..=count).map(|id| Listed::new(id, millis(id))).collect()
}

const DAY_SECS: i64 = 86_400;

impl Indexer {
    const MAX_BYTES: usize = 1_000;
    /// Fewer than asked for, so that a few hundred rows are many pages.
    const MAX_ROWS: usize = 50;

    fn page(&self, query: &str) -> Result<String, NetError> {
        let asked = |name: &str| {
            query.split('&').find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
        };
        let number = |text: &str| text.parse::<usize>().expect("a number");
        let time = |text: &str| text.parse::<i64>().expect("a time");
        let bounds = hex::encode(query.split("&fingerprint").next().unwrap_or_default());
        let from_millis = asked("min_timestamp").map_or(i64::MIN, time);
        let mut rows = self.rows.lock().clone();
        rows.sort_by_key(|row| (row.millis, row.id));
        rows.retain(|row| row.millis >= from_millis);
        match asked("order_by") {
            Some("block_timestamp,asc") => {}
            Some("block_timestamp,desc") => rows.reverse(),
            other => panic!("{other:?} is no order"),
        }
        let start = asked("fingerprint").map_or(0, |fingerprint| {
            let (given_for, last) = fingerprint.split_once('_').expect("a fingerprint");
            assert_eq!(given_for, bounds, "a fingerprint goes back under its own query");
            let last = number(last);
            rows.iter().position(|row| row.id == last).expect("the row it names") + 1
        });
        let limit = number(asked("limit").expect("a limit")).min(Self::MAX_ROWS);
        let end = rows.len().min(start + limit);
        let listed = &rows[start..end];
        let lost_before_millis = self.lost_before_millis.lock().unwrap_or(i64::MIN);
        if listed.iter().any(|row| row.millis < lost_before_millis) {
            return Err(NetError::Status { endpoint: endpoint(), status: 500 });
        }
        if listed.iter().map(|row| row.bytes).sum::<usize>() > Self::MAX_BYTES {
            let max_bytes = Self::MAX_BYTES;
            return Err(NetError::TooLarge { endpoint: endpoint(), max_bytes });
        }
        let next = listed
            .last()
            .filter(|_| end < rows.len())
            .map_or_else(String::new, |last| format!(r#""fingerprint":"{bounds}_{}""#, last.id));
        let listed: Vec<String> = listed.iter().map(Listed::row).collect();
        Ok(format!(r#"{{"data":[{}],"meta":{{{next}}}}}"#, listed.join(",")))
    }

    fn fault(&self) -> Option<Fault> {
        let mut fault_after = self.fault_after.lock();
        let (left, fault) = fault_after.as_mut()?;
        if *left > 0 {
            *left -= 1;
            return None;
        }
        let fault = *fault;
        *fault_after = None;
        Some(fault)
    }
}

#[async_trait]
impl TronNode for Indexer {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        if request.route() != Route::NativeHistory {
            return self.inner.call(request).await;
        }
        self.queries.lock().push(request.query().to_owned());
        let status = |status: u16| NetError::Status { endpoint: endpoint(), status };
        let page = match self.fault() {
            None => self.page(request.query()),
            Some(Fault::TooMany) => Err(NetError::rate_limited(&endpoint())),
            Some(Fault::BadFingerprint) => Err(status(400)),
            Some(Fault::NoList) => Ok(String::from(r#"{"success":true}"#)),
            Some(Fault::NoRows) => Ok(fixture!("page_empty").to_owned()),
        };
        let page = page.map_err(TronError::Net)?;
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

/// One address whose native history an [`Indexer`] lists.
struct Indexed {
    indexer: Arc<Indexer>,
    clock: Arc<FakeClock>,
    adapter: TronAdapter,
}

#[derive(Debug, PartialEq, Eq)]
struct Pass {
    /// The payments it reported, in order.
    reported: Vec<usize>,
    is_complete: bool,
    is_behind: bool,
}

impl Indexed {
    async fn over(rows: Vec<Listed>, history_pages: u32) -> Self {
        let indexer = Arc::new(Indexer {
            inner: quiet_history(&balances_only(TRX_OWNER)),
            rows: Mutex::new(rows),
            fault_after: Mutex::default(),
            lost_before_millis: Mutex::default(),
            queries: Mutex::default(),
        });
        let clock = Arc::new(clock_at_head());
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

    fn list(&self, rows: impl IntoIterator<Item = Listed>) {
        self.indexer.rows.lock().extend(rows);
    }

    fn fail_after(&self, answered: usize, fault: Fault) {
        *self.indexer.fault_after.lock() = Some((answered, fault));
    }

    fn requests(&self) -> usize {
        mem::take(&mut *self.indexer.queries.lock()).len()
    }

    async fn pass(&self) -> Pass {
        let sink = FakeEventSink::new();
        let deadline = self.clock.deadline_in(Duration::from_secs(30));
        let progress = self.adapter.sync(deadline, &sink).await.expect("the pass completes");
        let id = |txid: &TxId| usize::from_str_radix(txid.value(), 16).expect("an id");
        Pass {
            reported: records(&sink.drain()).iter().map(|record| id(&record.txid)).collect(),
            is_complete: progress.is_history_complete,
            is_behind: progress.is_behind,
        }
    }

    /// Everything reported by a number of passes, each as late as a quiet list is read again.
    async fn sweeps(&self, count: usize) -> BTreeSet<usize> {
        let mut reported = BTreeSet::new();
        for _ in 0..count {
            self.clock.advance(HISTORY_SWEEP);
            reported.extend(self.pass().await.reported);
        }
        reported
    }
}

fn ids(ranges: &[RangeInclusive<usize>]) -> BTreeSet<usize> {
    ranges.iter().cloned().flatten().collect()
}

/// A page holds fifty payments, and the last of a full one waits for the next, since the page can cut
/// its block.
#[tokio::test]
async fn an_unfinished_walk_stays_due_until_it_is_done() {
    let indexed = Indexed::over(payments(120, -DAY_SECS), 1).await;
    let mut reported = 0;
    for (requests, expected) in [
        (2, ids(&[1..=49, 72..=120])),
        (2, BTreeSet::from_iter(50..=71)),
        (1, BTreeSet::new()),
        (0, BTreeSet::new()),
    ] {
        let pass = indexed.pass().await;
        assert_eq!(indexed.requests(), requests, "after {reported} payments");
        assert_eq!(pass.is_complete, requests < 2, "after {reported} payments");
        reported += pass.reported.len();
        assert_eq!(BTreeSet::from_iter(pass.reported), expected);
    }
    assert_eq!(reported, 120, "each payment once");
}

#[tokio::test]
async fn a_long_history_is_read_on_at_once_and_a_finished_or_refused_one_waits_for_the_poll() {
    let has_more_at_once = async |indexed: &Indexed| {
        let Pass { is_complete, is_behind, .. } = indexed.pass().await;
        (is_complete, is_behind)
    };
    let long = Indexed::over(payments(120, -DAY_SECS), 1).await;
    for expected in [(false, true), (false, true), (true, false), (true, false)] {
        assert_eq!(has_more_at_once(&long).await, expected);
    }

    let refused = Indexed::over(payments(120, -DAY_SECS), 1).await;
    assert_eq!(has_more_at_once(&refused).await, (false, true));
    *refused.indexer.lost_before_millis.lock() = Some(i64::MAX);
    assert_eq!(has_more_at_once(&refused).await, (false, false), "it would only be asked again");

    let busy = Indexed::over(payments(120, 0), 1).await;
    assert_eq!(has_more_at_once(&busy).await, (false, false), "its last hour is read every time");
}

/// Read upward alone, it would show last.
#[tokio::test]
async fn a_payment_that_comes_during_a_long_first_sync_shows_in_the_next_pass() {
    let indexed = Indexed::over(payments(2_000, -DAY_SECS), 1).await;
    assert!(!indexed.pass().await.is_complete);
    indexed.list([Listed::new(2_001, HEAD_MILLIS - 30_000)]);
    let pass = indexed.pass().await;
    assert!(!pass.is_complete);
    assert!(pass.reported.contains(&2_001), "{pass:?}");
}

#[tokio::test]
async fn a_page_the_indexer_never_answers_hides_no_newer_payment() {
    let indexed = Indexed::over(payments(200, -DAY_SECS), 5).await;
    *indexed.indexer.lost_before_millis.lock() = Some(payments(200, -DAY_SECS)[30].millis);
    let first = indexed.pass().await;
    assert!(!first.is_complete);
    assert_eq!(BTreeSet::from_iter(first.reported), BTreeSet::from_iter(152..=200));
    indexed.list([Listed::new(201, HEAD_MILLIS - 30_000)]);
    assert_eq!(indexed.sweeps(1).await, BTreeSet::from_iter(201..=201));
}

#[tokio::test]
async fn a_row_that_cannot_be_read_hides_no_other() {
    let mut rows = payments(120, -DAY_SECS);
    for id in [1, 50, 60, 120] {
        rows[id - 1].is_readable = false;
    }
    let pass = Indexed::over(rows, 5).await.pass().await;
    assert!(pass.is_complete);
    assert_eq!(BTreeSet::from_iter(pass.reported), ids(&[2..=49, 51..=59, 61..=119]));
}

#[tokio::test]
async fn bug_a_history_that_was_empty_at_first_is_read_past_the_budget_later() {
    let indexed = Indexed::over(Vec::new(), 1).await;
    assert_eq!(
        indexed.pass().await,
        Pass { reported: Vec::new(), is_complete: true, is_behind: false }
    );
    indexed.list(payments(120, -DAY_SECS));
    assert_eq!(indexed.sweeps(3).await, BTreeSet::from_iter(1..=120));
}

#[tokio::test]
async fn bug_a_walk_finished_hours_later_still_rereads_the_lag_it_began_under() {
    const HOURS_SECS: i64 = 7_200;
    let indexed = Indexed::over(payments(100, -DAY_SECS), 1).await;
    indexed.list([Listed::new(101, HEAD_MILLIS - 600_000)]);
    assert!(!indexed.pass().await.is_complete);

    indexed.list([Listed::new(102, HEAD_MILLIS - 900_000)]);
    indexed.indexer.inner.always(Route::NowBlock, head_after(HOURS_SECS));
    indexed.clock.advance(Duration::from_secs(HOURS_SECS.unsigned_abs()));
    assert_eq!(
        indexed.sweeps(3).await,
        ids(&[50..=52, 102..=102]),
        "a payment listed only after a later one was reported"
    );
}

#[tokio::test]
async fn bug_a_page_that_goes_wrong_loses_no_payment() {
    for fault in [Fault::TooMany, Fault::NoList, Fault::NoRows] {
        for answered in 0..8 {
            for history_pages in [1, 3] {
                let indexed = Indexed::over(payments(230, -DAY_SECS), history_pages).await;
                indexed.fail_after(answered, fault);
                let case = format!("{fault:?} after {answered}, {history_pages} pages a pass");
                assert_eq!(indexed.sweeps(8).await, BTreeSet::from_iter(1..=230), "{case}");
                assert!(indexed.pass().await.is_complete, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn bug_a_page_refused_partway_through_a_walk_keeps_the_pages_already_read() {
    let indexed = Indexed::over(payments(230, -DAY_SECS), 5).await;
    indexed.fail_after(2, Fault::TooMany);
    let first = indexed.pass().await;
    assert!(!first.is_complete);
    assert_eq!(BTreeSet::from_iter(first.reported), ids(&[1..=98, 182..=230]));
    let second = indexed.pass().await;
    assert!(second.is_complete);
    assert_eq!(
        BTreeSet::from_iter(second.reported),
        BTreeSet::from_iter(99..=181),
        "and reads none again"
    );
}

/// Only a fingerprint gets past a block that fills a page, and none is kept for a later pass.
#[tokio::test]
async fn bug_a_block_over_several_pages_is_reported_whole_although_a_fingerprint_is_refused() {
    const PAID_TOGETHER: usize = 120;
    let block = (2..=PAID_TOGETHER + 1).map(|id| Listed::new(id, HEAD_MILLIS - 86_000_000));
    let rows: Vec<Listed> =
        iter::once(Listed::new(1, HEAD_MILLIS - 87_000_000)).chain(block).collect();
    for history_pages in [1, 5] {
        for answered in 0..6 {
            let indexed = Indexed::over(rows.clone(), history_pages).await;
            indexed.fail_after(answered, Fault::BadFingerprint);
            let mut reported = BTreeSet::from_iter(indexed.pass().await.reported);
            indexed.list([Listed::new(PAID_TOGETHER + 2, HEAD_MILLIS - 30_000)]);
            reported.extend(indexed.sweeps(3).await);
            let case = format!("refused after {answered}, {history_pages} pages a pass");
            assert_eq!(reported, BTreeSet::from_iter(1..=PAID_TOGETHER + 2), "{case}");
            assert!(indexed.pass().await.is_complete, "{case}");
        }
    }
}

#[tokio::test]
async fn large_rows_deep_in_a_history_are_read_and_so_is_everything_around_them() {
    let rows: Vec<Listed> = (0..230usize)
        .map(|index| {
            // Three of the large rows and a whole page of small ones each share a block.
            let block = match index {
                110..=112 => 110,
                150..=205 => 150,
                other => other,
            };
            let millis = HEAD_MILLIS - DAY_SECS * 1_000 + i64::try_from(block).unwrap() * 3_000;
            let bytes = if (105..=116).contains(&index) { 600 } else { 1 };
            Listed { bytes, ..Listed::new(index + 1, millis) }
        })
        .collect();
    let row_count = rows.len();
    let indexed = Indexed::over(rows, 5).await;
    let mut reported = BTreeSet::new();
    for _ in 0..30u8 {
        let pass = indexed.pass().await;
        reported.extend(pass.reported);
        if pass.is_complete {
            break;
        }
        indexed.clock.advance(Duration::from_secs(12));
    }
    assert_eq!(reported.len(), row_count, "every row is reported once the walk is done");
}

#[tokio::test]
async fn bug_a_history_is_not_complete_while_newer_pages_are_still_unread() {
    let indexed = Indexed::over(vec![Listed::new(1, HEAD_MILLIS - 87_000_000)], 1).await;
    assert_eq!(
        indexed.pass().await,
        Pass { reported: vec![1], is_complete: true, is_behind: false }
    );

    let while_closed = payments(121, -DAY_SECS);
    indexed.list(while_closed.into_iter().skip(1));
    let mut is_complete = Vec::new();
    for _ in 0..3u8 {
        indexed.clock.advance(HISTORY_SWEEP);
        is_complete.push(indexed.pass().await.is_complete);
    }
    assert_eq!(is_complete, [false, false, true], "one page of fifty rows a pass");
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

#[tokio::test]
async fn a_payment_a_fork_moved_is_reported_once_more_in_its_new_block() {
    let mined_in = |block: &str, millis: i64| {
        let row = transfer_row(&txid_of(2), millis, TRX_RECIPIENT_HEX, TRX_OWNER_HEX, 5);
        history_page(&[&row.replace("85304900", block)], None)
    };
    let fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NativeHistory, mined_in("85304900", 1_786_585_767_000))
        .always(Route::NowBlock, head_after(-36));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(block_kept(&sink.drain(), &txid_of(2)), Some(85_304_900), "two blocks deep");

    fake.always(Route::NativeHistory, mined_in("85304901", 1_786_585_770_000))
        .always(Route::NowBlock, head_after(600));
    for block in [Some(85_304_901), None] {
        harness.clock.advance(HISTORY_SWEEP);
        pass(&harness, &sink).await;
        assert_eq!(block_kept(&sink.drain(), &txid_of(2)), block);
    }
}

/// How long after its block `TronGrid` can still list a row, behind rows it listed sooner.
const LISTED_WITHIN_SECS: i64 = 3_600;

#[derive(Debug, Clone)]
struct Sweep {
    secs: i64,
    blocks: Vec<Block>,
    fault_after: Option<(usize, Fault)>,
}

/// Payments of one block, by how long before the sweep it was made.
#[derive(Debug, Clone)]
struct Block {
    before_secs: i64,
    payments: usize,
    bytes: usize,
    listed_after_secs: i64,
}

fn sweeps() -> impl Strategy<Value = Vec<Sweep>> {
    let sweep = prop_oneof![600..4_000i64, 600..90_000i64].prop_flat_map(|secs| {
        let block = (
            0..secs,
            prop_oneof![4 => 1..4usize, 1 => 40..130usize],
            prop_oneof![5 => Just(1), 1 => Just(600)],
            prop_oneof![2 => Just(0), 1 => 0..LISTED_WITHIN_SECS],
        )
            .prop_map(|(before_secs, payments, bytes, listed_after_secs)| Block {
                before_secs,
                payments,
                bytes,
                listed_after_secs,
            });
        let fault = prop::sample::select(vec![
            Fault::TooMany,
            Fault::BadFingerprint,
            Fault::NoList,
            Fault::NoRows,
        ]);
        (prop::collection::vec(block, 0..5), prop::option::weighted(0.4, (0..8usize, fault)))
            .prop_map(move |(blocks, fault_after)| Sweep { secs, blocks, fault_after })
    });
    prop::collection::vec(sweep, 1..8)
}

/// Returns whether the walk is done, and what it never reported.
async fn walk_through(sweeps: &[Sweep], history_pages: u32) -> (bool, Vec<Listed>) {
    // The row's own block has to be behind the head by enough for no fork to drop it.
    const BEGIN_SECS: i64 = 600;
    let indexed = Indexed::over(Vec::new(), history_pages).await;
    indexed.clock.advance(Duration::from_secs(BEGIN_SECS.unsigned_abs()));
    let mut secs = BEGIN_SECS;
    let mut all: Vec<(i64, Listed)> = Vec::new();
    let mut reported = BTreeSet::new();
    let mut is_complete = false;
    let last_secs = sweeps.iter().map(|sweep| sweep.secs).sum::<i64>() + LISTED_WITHIN_SECS;
    let payments: usize =
        sweeps.iter().flat_map(|sweep| &sweep.blocks).map(|block| block.payments).sum();
    let most_passes = 10 + 3 * payments;
    let honest = Sweep { secs: 600, blocks: Vec::new(), fault_after: None };
    let first_honest = Sweep { secs: LISTED_WITHIN_SECS, ..honest.clone() };
    let finishing = iter::once(first_honest).chain(iter::repeat_n(honest, most_passes));
    for sweep in sweeps.iter().cloned().chain(finishing) {
        secs += sweep.secs;
        for block in &sweep.blocks {
            let made_secs = secs - block.before_secs;
            for _ in 0..block.payments {
                let listed = Listed::new(all.len() + 1, HEAD_MILLIS + made_secs * 1_000);
                let listed = Listed { bytes: block.bytes, ..listed };
                all.push((made_secs + block.listed_after_secs, listed));
            }
        }
        *indexed.indexer.rows.lock() =
            all.iter().filter(|(since, _)| *since <= secs).map(|(_, listed)| *listed).collect();
        *indexed.indexer.fault_after.lock() = sweep.fault_after;
        indexed.indexer.inner.always(Route::NowBlock, head_after(secs));
        indexed.clock.advance(Duration::from_secs(sweep.secs.unsigned_abs()));
        let pass = indexed.pass().await;
        reported.extend(pass.reported);
        is_complete = pass.is_complete;
        if is_complete && secs >= BEGIN_SECS + last_secs && reported.len() == all.len() {
            break;
        }
    }
    let lost = all.into_iter().map(|(_, listed)| listed);
    (is_complete, lost.filter(|listed| !reported.contains(&listed.id)).collect())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(PROPERTY_SEED),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_walk_over_any_history_reports_every_payment(
        sweeps in sweeps(),
        history_pages in 1..5u32,
    ) {
        let runtime = Builder::new_current_thread().enable_all().build().expect("a runtime");
        let (is_complete, lost) = runtime.block_on(walk_through(&sweeps, history_pages));
        prop_assert!(is_complete);
        prop_assert!(lost.is_empty(), "{:?}", lost);
    }
}

/// News of a balance is read every pass until payments add up to it.
#[tokio::test]
async fn an_old_payment_a_long_first_sync_reads_does_not_count_towards_a_new_balance() {
    let indexed = Indexed::over(payments(120, -DAY_SECS), 1).await;
    indexed.pass().await;
    indexed.indexer.inner.always(Route::Account, account(TRX_OWNER, 7_000_005));
    assert_eq!(indexed.pass().await.reported.len(), 22);
    indexed.list([Listed::new(121, HEAD_MILLIS - 30_000)]);
    assert_eq!(
        indexed.pass().await,
        Pass { reported: vec![121], is_complete: true, is_behind: false }
    );
    indexed.requests();
    indexed.pass().await;
    assert_eq!(indexed.requests(), 0, "the payment of five sun is all the balance moved by");
}
