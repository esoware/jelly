use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainId, Clock as _, CursorBytes,
    CursorScope, CursorStore as _, Deadline, HeldReason, KeyKind, ScanStream, TokenId, TxDetection,
    TxDirection, TxOutcome, WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, balance_updates, balances, key_material_of,
        records,
    },
};
use jelly_tron::{
    Answered, ENTRY, Request, Route, TronAdapter, TronConfig, TronError, TronNode,
    test_util::{
        OWNER, OWNER_KEY, RECIPIENT, TRX_OWNER, TRX_OWNER_HEX, TRX_RECIPIENT, TRX_RECIPIENT_HEX,
        USDT,
    },
};
use tokio::time::sleep;

use crate::common::{
    Answer, FakeNode, HEAD_MILLIS, HISTORY_SWEEP, Harness, TOKEN_HISTORY, TRX, USDT_ASSET, account,
    balances_only, base, clock_at_head, fixture, funded, history_page, key_material, last_page,
    pass, quiet_history, ready, request, sender, transfer_row, txids, watched, watching_owner,
};

#[tokio::test]
async fn a_pass_reports_every_balance_and_the_tip() {
    let fake = quiet_history(&balances_only(OWNER));
    let harness = ready(&fake).await;
    let sink = FakeEventSink::new();

    let progress = pass(&harness, &sink).await;
    assert_eq!(progress.chain, ChainId::Tron);
    assert_eq!(progress.tip_height, Some(85_304_913));
    assert!(progress.is_history_complete, "an address whose whole history has been read is synced");

    let seen = balances(&sink.drain());
    assert!(seen.contains(&(1, TRX, Amount::from_base_units(7_000_000))));
    assert!(seen.contains(&(1, USDT_ASSET, Amount::from_base_units(30_577_741_502))));
    assert_eq!(seen.len(), 3, "one native balance and one per supported token");
}

#[tokio::test]
async fn a_recorded_mainnet_account_row_reports_its_recorded_balance() {
    let fake = FakeNode::new();
    let fake = quiet_history(
        &base(&fake)
            .on_matching(Route::Account, RECIPIENT, Answer::body(fixture!("account_active")))
            .on_matching(
                Route::ConstantContract,
                "balanceOf(address)",
                Answer::body(fixture!("constant_balance_of")),
            ),
    );
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(1, RECIPIENT)]).await.unwrap();
    let sink = FakeEventSink::new();

    pass(&harness, &sink).await;
    let seen = balances(&sink.drain());
    assert!(
        seen.contains(&(1, TRX, Amount::from_base_units(2_061_293_364_479_502))),
        "the recorded balance, in sun: {seen:?}"
    );
}

#[tokio::test]
async fn staked_trx_is_part_of_the_balance_and_moving_it_is_no_news() {
    let staking = |balance: u64, staked: u64| {
        Answer::body(&format!(
            r#"{{"address":"{TRX_OWNER}","balance":{balance},"create_time":1542274980000,
                "frozenV2":[{{"amount":{staked}}}]}}"#
        ))
    };
    let fake = quiet_history(&balances_only(TRX_OWNER)).on_matching(
        Route::Account,
        TRX_OWNER,
        staking(50, 20_000),
    );
    fake.always(Route::Account, staking(50, 20_000));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    let held = |staked: u128| {
        BalanceUpdate::new(4, TRX, Amount::from_base_units(20_050))
            .holding(HeldReason::Staked, Amount::from_base_units(staked))
    };
    pass(&harness, &sink).await;
    assert!(balance_updates(&sink.drain()).contains(&held(20_000)));

    fake.always(Route::Account, staking(20_050, 0));
    harness.fake.forget_calls();
    pass(&harness, &sink).await;
    assert!(balance_updates(&sink.drain()).contains(&held(0)));
    assert_eq!(harness.fake.count(Route::NativeHistory), 0);
}

#[tokio::test]
async fn native_history_classifies_direction_amount_and_fee() {
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, last_page(fixture!("native_page1")))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let records = records(&sink.drain());
    assert_eq!(records.len(), 2, "both rows on the recorded page are transfers from this account");
    let first = records.first().expect("a record");
    assert_eq!(
        first.txid.value(),
        "a46244abb4be3f4247c538712715c41476b5b0b0f515f657c6acd76b67674bc8"
    );
    assert_eq!(first.direction, TxDirection::Outgoing);
    assert_eq!(first.outcome, TxOutcome::Success);
    assert_eq!(first.asset, TRX);
    assert_eq!(first.amount, Amount::from_base_units(7));
    assert_eq!(first.address_id, 4);
    assert_eq!(first.height.value(), Some(85_304_913));
    assert_eq!(first.confirmations, 1, "the tip block is one confirmation deep");
    assert_eq!(first.fee, Some(Amount::ZERO), "the sender pays, and this one paid nothing");
    assert_eq!(first.counterparty.as_deref(), Some(TRX_RECIPIENT));
    assert_eq!(first.detection, TxDetection::Full);
}

#[tokio::test]
async fn token_history_classifies_direction_amount_and_block() {
    let fake = balances_only(TOKEN_HISTORY)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, last_page(fixture!("token_page1")))
        .on(Route::TransactionInfoById, Answer::body(r#"{"blockNumber":85304913}"#));
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(9, TOKEN_HISTORY)]).await.unwrap();
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let records = records(&sink.drain());
    assert_eq!(records.len(), 3);
    let first = records.first().expect("a record");
    assert_eq!(first.asset, USDT_ASSET);
    assert_eq!(first.direction, TxDirection::Outgoing);
    assert_eq!(first.amount, Amount::from_base_units(125_000_000));
    assert_eq!(first.height.value(), Some(85_304_913));
    assert!(first.confirmations > 0, "a mined transfer is at least one deep");
    assert_eq!(first.fee, None, "the TRX burned is on the native record for the same id");
    assert!(records.iter().all(|record| record.asset == USDT_ASSET));
}

#[tokio::test]
async fn a_budget_that_ran_out_moves_the_walk_no_further_than_it_read() {
    let rows: Vec<String> = [1_786_449_345_000, 1_786_500_000_000, 1_786_514_976_000]
        .into_iter()
        .enumerate()
        .map(|(index, millis)| {
            let txid = format!("{index:064x}");
            transfer_row(&txid, millis, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5)
        })
        .collect();
    let [oldest, unread, newest] = [0, 1, 2].map(|index| rows[index].as_str());
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[oldest, unread], Some("Fp1")))
        .on_matching(
            Route::NativeHistory,
            "order_by=block_timestamp,desc",
            history_page(&[newest, unread], Some("Fp2")),
        )
        .on_matching(
            Route::NativeHistory,
            "min_timestamp=1786500000000",
            history_page(&[unread, newest], None),
        )
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let config = TronConfig { history_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    for (expected, is_complete) in [(vec![0, 2], false), (vec![1], true)] {
        let sink = FakeEventSink::new();
        assert_eq!(pass(&harness, &sink).await.is_history_complete, is_complete);
        let expected: Vec<String> = expected.iter().map(|index| format!("{index:064x}")).collect();
        assert_eq!(txids(&records(&sink.drain())), expected);
    }
}

/// Every request takes some time.
#[derive(Debug)]
struct Slow {
    inner: Arc<FakeNode>,
    clock: Arc<FakeClock>,
    wallet: Duration,
    history: Duration,
}

#[async_trait]
impl TronNode for Slow {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        self.clock.advance(if request.route().is_indexer() { self.history } else { self.wallet });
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

fn addresses(count: u8) -> Vec<WatchedAddress> {
    let one = |id: u8| {
        let key = key_material_of(KeyKind::Secp256k1, vec![id; 32]);
        watched(id.into(), &ENTRY.address(&key, None).expect("a key has an address"))
    };
    (1..=count).map(one).collect()
}

#[tokio::test]
async fn bug_every_balance_of_a_large_wallet_shows_before_any_history_is_read() {
    let fake = quiet_history(&balances_only(OWNER));
    fake.always(Route::Account, account(OWNER, 7));
    let clock = Arc::new(clock_at_head());
    let adapter = TronAdapter::new(
        Arc::new(Slow {
            inner: Arc::clone(&fake),
            clock: Arc::clone(&clock),
            wallet: Duration::from_secs(1),
            history: Duration::from_secs(4),
        }),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    let crowd = addresses(20);
    adapter.set_watch_set(&crowd).await.unwrap();
    let mut histories = Vec::new();
    for pass in 1..=4 {
        fake.forget_calls();
        let sink = FakeEventSink::new();
        // The head, TRX and two tokens of twenty addresses, and the three lists of five.
        let deadline = clock.deadline_in(Duration::from_secs(1 + 20 * 3 + 5 * 3 * 4));
        let progress = adapter.sync(deadline, &sink).await.unwrap();
        assert_eq!(progress.is_history_complete, pass == 4, "pass {pass}");
        let mut shown: Vec<i64> = balances(&sink.drain())
            .into_iter()
            .filter(|(_, asset, _)| *asset == TRX)
            .map(|(address_id, ..)| address_id)
            .collect();
        shown.sort_unstable();
        assert_eq!(shown, (1..=20).collect::<Vec<i64>>(), "pass {pass}");
        let calls = fake.calls();
        histories.extend(calls.into_iter().filter(|call| call.route.is_indexer()));
    }
    for (index, entry) in crowd.iter().enumerate() {
        let read = &histories[index * 3..(index + 1) * 3];
        assert!(
            read.iter().all(|call| call.path.contains(entry.address.value())),
            "each history is read once, from where the last pass stopped: {read:?}"
        );
    }
    assert_eq!(histories.len(), 60);
}

/// At the pace of the shipped endpoints and the engine's budget for a pass, balances alone take up a
/// pass from 200 addresses on, and from fewer with added tokens or slower answers.
#[tokio::test]
async fn bug_a_wallet_with_too_many_addresses_for_one_pass_still_reads_its_histories() {
    let fake = sender()
        .on(Route::Account, account(RECIPIENT, 7))
        .on(Route::TransactionInfoById, Answer::body(r#"{"id":"aa","blockNumber":85304800}"#));
    let clock = Arc::new(clock_at_head());
    let adapter = TronAdapter::new(
        Arc::new(Slow {
            inner: Arc::clone(&fake),
            clock: Arc::clone(&clock),
            wallet: Duration::from_millis(200),
            history: Duration::from_millis(200),
        }),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    let mut crowd = addresses(240);
    crowd.push(watched(1_000, OWNER));
    adapter.set_watch_set(&crowd).await.unwrap();
    let mut payment = request(TRX, RECIPIENT, 1_000_000);
    payment.from_address_ids = vec![1_000];
    let unsigned = adapter.build_tx(&payment).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    fake.forget_calls();

    let mut shown = BTreeSet::new();
    let sink = FakeEventSink::new();
    // Three passes go once around, and the end of one can cut an address's lists short.
    for pass in 1..=6 {
        adapter.sync(clock.deadline_in(Duration::from_secs(120)), &sink).await.unwrap();
        let events = sink.drain();
        shown.extend(balances(&events).into_iter().map(|(address_id, ..)| address_id));
        if pass == 3 {
            assert_eq!(shown.len(), crowd.len(), "every balance within three passes");
        }
        if pass == 1 {
            let landed = records(&events).iter().any(|record| record.txid == signed.txid);
            assert!(landed, "a payment is followed up before anything else");
        }
        assert!(fake.count(Route::NativeHistory) > 0, "pass {pass} reads histories");
    }
    let calls = fake.calls();
    for entry in &crowd {
        let is_read = |route| {
            calls
                .iter()
                .any(|call| call.route == route && call.path.contains(entry.address.value()))
        };
        for route in [Route::NativeHistory, Route::TokenHistory, Route::InternalHistory] {
            assert!(is_read(route), "{route} of address {}", entry.id);
        }
    }
}

#[tokio::test]
async fn bug_a_pass_in_which_no_account_answered_is_an_error() {
    let fake = quiet_history(&balances_only(OWNER));
    fake.always(Route::Account, Answer::Transport);
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(1, OWNER), watched(4, TRX_OWNER)]).await.unwrap();
    let sink = FakeEventSink::new();
    harness.adapter.sync(harness.deadline(), &sink).await.expect_err("no balance was read");
    assert!(balances(&sink.drain()).is_empty());
    assert_eq!(fake.count(Route::Account), 1, "each try can take 45 seconds");
}

#[tokio::test]
async fn an_airdropped_token_never_reaches_the_interface() {
    let page = format!(
        r#"{{"data":[{{"transaction_id":"aa","token_info":{{"address":"{OWNER}","decimals":6,
            "symbol":"SCAM"}},"from":"{TOKEN_HISTORY}","to":"{OWNER}","type":"Transfer",
            "value":"1"}}],"meta":{{}}}}"#
    );
    let fake = balances_only(TOKEN_HISTORY)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, Answer::body(&page));
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(9, TOKEN_HISTORY)]).await.unwrap();
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert!(records(&sink.drain()).is_empty());
}

#[tokio::test]
async fn a_walk_goes_on_after_the_last_transaction_this_wallet_reported() {
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, last_page(fixture!("native_page1")))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;

    let first = FakeEventSink::new();
    pass(&harness, &first).await;
    assert_eq!(records(&first.drain()).len(), 2);

    harness.clock.advance(HISTORY_SWEEP);
    harness.fake.forget_calls();
    let second = FakeEventSink::new();
    pass(&harness, &second).await;
    assert!(records(&second.drain()).is_empty(), "nothing new is nothing reported");
    assert_eq!(
        harness.fake.count(Route::NativeHistory),
        1,
        "a caught-up stream costs one page, not a whole history"
    );
}

#[tokio::test]
async fn a_history_is_written_out_page_by_page_and_closes_with_its_last_one() {
    let row = |index: usize, millis: i64| {
        transfer_row(&format!("{index:064x}"), millis, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5)
    };
    let [oldest, newest] = [row(0, 1_786_449_345_000), row(1, 1_786_514_976_000)];
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[&oldest, &newest], Some("Fp1")))
        .on_matching(
            Route::NativeHistory,
            "min_timestamp=1786514976000",
            history_page(&[&newest], None),
        )
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let config = TronConfig { history_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;

    let sink = FakeEventSink::new();
    let progress = pass(&harness, &sink).await;
    assert!(!progress.is_history_complete, "a history still filling in is not synced");
    assert!(
        harness
            .cursors
            .load_scan(CursorScope::Address(4), ScanStream::TronTransfers)
            .await
            .unwrap()
            .is_some(),
        "the walk was written out"
    );

    let progress = pass(&harness, &sink).await;
    assert!(progress.is_history_complete);
    assert_eq!(records(&sink.drain()).len(), 2);
}

#[tokio::test]
async fn an_empty_page_whose_fingerprint_leads_nowhere_ends_the_history() {
    let fake = quiet_history(&balances_only(OWNER));
    for route in [Route::NativeHistory, Route::TokenHistory, Route::InternalHistory] {
        fake.always(route, history_page(&[], Some("unused-next-page")));
    }
    let harness = ready(&fake).await;
    let progress = pass(&harness, &FakeEventSink::new()).await;
    assert!(progress.is_history_complete);
    for route in [Route::NativeHistory, Route::TokenHistory, Route::InternalHistory] {
        assert_eq!(fake.count(route), 2, "the page it leads to is the same one");
    }
    let saved = harness
        .cursors
        .load_scan(CursorScope::Address(1), ScanStream::TronTransfers)
        .await
        .unwrap();
    assert!(saved.is_some());
}

#[tokio::test]
async fn a_quiet_pass_writes_no_cursor_at_all() {
    let fake = quiet_history(&balances_only(OWNER));
    let harness = ready(&fake).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let after_first = harness
        .cursors
        .load_scan(CursorScope::Address(1), ScanStream::TronTransfers)
        .await
        .unwrap();
    assert!(after_first.is_some(), "the first pass records that both streams are complete");
    let advances = harness.cursors.advance_count();

    pass(&harness, &sink).await;
    assert_eq!(harness.cursors.advance_count(), advances, "a quiet pass writes nothing");
    assert_eq!(
        harness
            .cursors
            .load_scan(CursorScope::Address(1), ScanStream::TronTransfers)
            .await
            .unwrap(),
        after_first,
        "a pass that found nothing new leaves the stored state alone"
    );
}

#[tokio::test]
async fn an_unreadable_stored_state_walks_the_address_again() {
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, last_page(fixture!("native_page1")))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = Harness::new(&fake);
    harness
        .cursors
        .advance(
            CursorScope::Address(4),
            ScanStream::TronTransfers,
            CursorBytes::copied(b"not json"),
        )
        .await
        .unwrap();
    harness.adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.unwrap();
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(records(&sink.drain()).len(), 2, "a cache miss costs a rescan, not correctness");
}

#[tokio::test]
async fn a_history_route_no_endpoint_serves_never_costs_a_balance() {
    let fake = balances_only(OWNER)
        .on(Route::NativeHistory, Answer::Status(404))
        .on(Route::TokenHistory, Answer::Status(404))
        .always(Route::InternalHistory, Answer::Status(404));
    let harness = ready(&fake).await;
    let sink = FakeEventSink::new();
    let progress = pass(&harness, &sink).await;

    let events = sink.drain();
    assert_eq!(balances(&events).len(), 3, "every balance still reported");
    assert!(records(&events).is_empty());
    assert!(
        !progress.is_history_complete,
        "a wallet whose history could not be read is not synced to the tip"
    );
    assert_eq!(harness.cursors.len(), 0, "no cursor moves over history nobody read");
}

/// A host that hangs takes fifteen seconds for each request, and an address has three lists.
#[tokio::test]
async fn an_indexer_that_is_out_of_reach_is_asked_once_a_pass_and_fails_none() {
    for (answer, asked) in [(Answer::Lost, 1), (Answer::Transport, 1), (Answer::Status(429), 12)] {
        let fake = quiet_history(&balances_only(TRX_OWNER)).on_matching(
            Route::Account,
            OWNER,
            account(OWNER, 1),
        );
        let histories = [Route::NativeHistory, Route::TokenHistory, Route::InternalHistory];
        for route in histories {
            fake.always(route, answer.clone());
        }
        let harness = Harness::new(&fake);
        harness.adapter.set_watch_set(&[watched(1, OWNER), watched(4, TRX_OWNER)]).await.unwrap();
        let sink = FakeEventSink::new();
        assert!(!pass(&harness, &sink).await.is_history_complete);
        let reported = balances(&sink.drain());
        let has_trx =
            |id: i64| reported.iter().any(|(owner, asset, _)| (*owner, *asset) == (id, TRX));
        assert!(has_trx(1) && has_trx(4), "{answer:?}");
        let requests: usize = histories.iter().map(|route| fake.count(*route)).sum();
        assert_eq!(requests, asked, "{answer:?}");
    }
}

#[tokio::test]
async fn an_account_the_node_cannot_read_leaves_the_other_addresses_alone() {
    let fake = quiet_history(&balances_only(TRX_OWNER)).on_matching(
        Route::Account,
        OWNER,
        Answer::Status(500),
    );
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(1, OWNER), watched(4, TRX_OWNER)]).await.unwrap();
    for _ in 0..2 {
        let sink = FakeEventSink::new();
        let failed = harness.adapter.sync(harness.deadline(), &sink).await;
        failed.expect_err("a balance is missing, so the engine backs off");
        let events = sink.drain();
        let shown = balances(&events);
        let assets_of = |address_id| -> Vec<AssetId> {
            shown.iter().filter(|(id, ..)| *id == address_id).map(|(_, asset, _)| *asset).collect()
        };
        let wbtc = AssetId::Token(TokenId::WbtcTrc20.into());
        assert_eq!(assets_of(1), [wbtc, USDT_ASSET], "no TRX rather than a confident zero");
        assert_eq!(assets_of(4), [TRX, wbtc, USDT_ASSET]);
        assert!(events.iter().any(|event| matches!(*event, WalletEvent::SyncProgress(_))));
    }
    assert!(harness.fake.count(Route::NativeHistory) >= 2, "both histories are read");
}

#[tokio::test]
async fn a_token_that_will_not_answer_does_not_cost_the_coin() {
    let usdt = TokenId::UsdtTrc20.contract();
    let fake = quiet_history(&balances_only(OWNER)).on_matching(
        Route::ConstantContract,
        usdt,
        Answer::Transport,
    );
    let harness = ready(&fake).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let assets: Vec<AssetId> =
        balances(&sink.drain()).into_iter().map(|(_, asset, _)| asset).collect();
    assert_eq!(
        assets,
        [TRX, AssetId::Token(TokenId::WbtcTrc20.into())],
        "the token that would not answer is absent, not zero"
    );
}

/// Each try can take 45 seconds.
#[tokio::test]
async fn contract_calls_nobody_answers_are_not_tried_for_every_address() {
    let fake = quiet_history(&balances_only(OWNER));
    fake.always(Route::Account, account(OWNER, 7));
    fake.always(Route::ConstantContract, Answer::Transport);
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&addresses(20)).await.unwrap();
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert_eq!(balances(&sink.drain()).len(), 20, "every address still reports its TRX");
    assert_eq!(fake.count(Route::ConstantContract), 1);
}

#[tokio::test]
async fn an_expired_deadline_stops_the_pass_before_any_address_work() {
    let fake = quiet_history(&balances_only(OWNER));
    let harness = ready(&fake).await;
    let sink = FakeEventSink::new();
    let progress = harness.adapter.sync(Deadline::EXPIRED, &sink).await.unwrap();
    assert_eq!(progress.tip_height, Some(85_304_913), "the tip is read before anything else");
    assert!(sink.is_empty(), "no address work starts after the deadline");
}

#[derive(Debug)]
struct SlowNode {
    inner: Arc<FakeNode>,
    clock: Arc<FakeClock>,
    route: Route,
    delay: Duration,
}

#[async_trait]
impl TronNode for SlowNode {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        if request.route() == self.route {
            sleep(self.delay).await;
            self.clock.advance(self.delay);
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

#[tokio::test(start_paused = true)]
async fn a_pass_whose_deadline_falls_during_a_page_returns_the_walk_it_made() {
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, Answer::body(fixture!("native_page1")))
        .on(Route::NativeHistory, Answer::body(fixture!("native_page2")))
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let clock = Arc::new(clock_at_head());
    let cursors = Arc::new(MemoryCursorStore::new());
    let slow = Arc::new(SlowNode {
        inner: fake,
        clock: Arc::clone(&clock),
        route: Route::NativeHistory,
        delay: Duration::from_secs(1),
    });
    let adapter = TronAdapter::new(
        slow,
        Arc::<MemoryCursorStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(4, TRX_OWNER)]).await.unwrap();

    let sink = FakeEventSink::new();
    let deadline = clock.deadline_in(Duration::from_millis(500));
    let progress = adapter
        .sync(deadline, &sink)
        .await
        .expect("a pass that ran out of time stops with what it has");
    assert_eq!(progress.tip_height, Some(85_304_913));
    assert!(
        cursors
            .load_scan(CursorScope::Address(4), ScanStream::TronTransfers)
            .await
            .unwrap()
            .is_some(),
        "the page that was read is kept for the next pass"
    );
}

#[tokio::test(start_paused = true)]
async fn token_balances_stop_at_the_deadline_and_the_next_pass_starts_one_address_on() {
    let fake = quiet_history(&balances_only(OWNER)).on_matching(
        Route::Account,
        TRX_OWNER,
        account(TRX_OWNER, 5),
    );
    let clock = Arc::new(clock_at_head());
    let slow = Arc::new(SlowNode {
        inner: Arc::clone(&fake),
        clock: Arc::clone(&clock),
        route: Route::ConstantContract,
        delay: Duration::from_secs(1),
    });
    let adapter = TronAdapter::new(
        slow,
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER), watched(4, TRX_OWNER)]).await.unwrap();

    for expected in [1, 4, 1] {
        fake.forget_calls();
        let sink = FakeEventSink::new();
        adapter.sync(clock.deadline_in(Duration::from_millis(500)), &sink).await.unwrap();
        assert_eq!(fake.count(Route::ConstantContract), 1, "the second token is left for later");
        assert!(balances(&sink.drain()).iter().all(|(id, _, _)| *id == expected));
    }
}

#[tokio::test]
async fn an_empty_watch_set_is_a_complete_pass() {
    let harness = Harness::new(&funded(1));
    harness.adapter.set_watch_set(&[]).await.unwrap();
    let sink = FakeEventSink::new();
    let progress = pass(&harness, &sink).await;
    assert!(progress.is_history_complete);
    assert!(sink.is_empty());
}

#[tokio::test]
async fn dropping_an_address_from_the_watch_set_stops_following_its_sends() {
    let harness = ready(&sender()).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1);

    harness.adapter.set_watch_set(&[]).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0, "a dropped address leaves nothing to follow");
    let progress = pass(&harness, &FakeEventSink::new()).await;
    assert!(progress.is_history_complete);
}

const TOKEN_TXID: &str = "abe1ec9aee76590c0d69681c7ac9f4f97c95d9516271244dd3d979b44c80a09d";

/// The owner pays 97 USDT and a fee of 3, and a page ends between the two.
#[tokio::test]
async fn a_transaction_split_across_two_pages_is_recorded_whole_and_once() {
    let row = |to: &str, value: &str| {
        format!(
            r#"{{"transaction_id":"{TOKEN_TXID}","token_info":{{"address":"{USDT}"}},
                "block_timestamp":1786585806000,"from":"{TRX_OWNER}","to":"{to}",
                "type":"Transfer","value":"{value}"}}"#
        )
    };
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, history_page(&[&row(TRX_RECIPIENT, "97")], Some("FpNext")))
        .on_matching(
            Route::TokenHistory,
            "fingerprint=FpNext",
            history_page(&[&row(OWNER, "3")], None),
        )
        .on(Route::TransactionInfoById, Answer::body(r#"{"blockNumber":85304913}"#));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    assert!(pass(&harness, &sink).await.is_history_complete);

    let [record] = records(&sink.drain()).try_into().expect("one record for both transfers");
    assert_eq!((record.direction, record.amount.base_units()), (TxDirection::Outgoing, 100));
    assert_eq!(record.counterparty.as_deref(), Some(TRX_RECIPIENT));
    assert_eq!(record.height.value(), Some(85_304_913));
}

/// A full node a block behind the indexer answers `{}` for the receipt at first.
#[tokio::test]
async fn an_incoming_trc20_transfer_listed_before_its_receipt_is_placed_once_a_node_has_it() {
    let row = format!(
        r#"{{"transaction_id":"{TOKEN_TXID}","token_info":{{"symbol":"USDT",
            "address":"{USDT}","decimals":6,"name":"Tether USD"}},"block_timestamp":1786585806000,
            "from":"{TRX_OWNER}","to":"{TOKEN_HISTORY}","type":"Transfer","value":"125000000"}}"#
    );
    let receipt = format!(
        r#"{{"id":"{TOKEN_TXID}","blockNumber":85304913,"blockTimeStamp":1786585806000,
            "receipt":{{"result":"SUCCESS"}}}}"#
    );
    let fake = balances_only(TOKEN_HISTORY)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .always(Route::TokenHistory, history_page(&[row.as_str()], None))
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionInfoById, Answer::body(&receipt));
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(9, TOKEN_HISTORY)]).await.unwrap();

    let mut heights = Vec::new();
    for _ in 0..4u8 {
        let sink = FakeEventSink::new();
        pass(&harness, &sink).await;
        heights.extend(
            records(&sink.drain())
                .into_iter()
                .filter(|record| record.txid.value() == TOKEN_TXID)
                .map(|record| record.height.value()),
        );
        harness.clock.advance(HISTORY_SWEEP);
    }
    assert!(
        heights.iter().any(Option::is_some),
        "the transfer is reported in block 85304913 once a node has its receipt, because the \
         store keeps an unplaced report as pending for good: {heights:?}"
    );
}

#[tokio::test]
async fn the_trx_a_trc20_send_burned_is_on_its_history_record() {
    let call = format!(
        r#"{{"txID":"{TOKEN_TXID}","blockNumber":85304913,"block_timestamp":1786585806000,
            "ret":[{{"contractRet":"SUCCESS","fee":13026600}}],
            "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
              "data":"a9059cbb000000000000000000000000df0c86c531205eb7a4e27d9589ba7188dfb32f080000000000000000000000000000000000000000000000000000000000004c4b40",
              "owner_address":"{TRX_OWNER_HEX}",
              "contract_address":"41a614f803b6fd780986a42c78ec9c7f77e6ded13c"}},
              "type_url":"type.googleapis.com/protocol.TriggerSmartContract"}}}}]}}}}"#
    );
    let transfer = format!(
        r#"{{"transaction_id":"{TOKEN_TXID}","token_info":{{"address":"{USDT}"}},
            "block_timestamp":1786585806000,"from":"{TRX_OWNER}","to":"{TRX_RECIPIENT}",
            "type":"Transfer","value":"5000000"}}"#
    );
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[call.as_str()], None))
        .on(Route::TokenHistory, history_page(&[transfer.as_str()], None));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let reported = records(&sink.drain());
    assert!(reported.iter().any(|record| record.txid.value() == TOKEN_TXID), "{reported:?}");
    assert!(
        reported.iter().any(|record| record.txid.value() == TOKEN_TXID
            && record.fee == Some(Amount::from_base_units(13_026_600))),
        "the 13.0266 TRX this send burned is on no record: {reported:?}"
    );
}

#[tokio::test]
async fn a_list_is_not_complete_while_a_row_of_its_last_page_is_unreported() {
    let row = format!(
        r#"{{"transaction_id":"{TOKEN_TXID}","token_info":{{"address":"{USDT}"}},
            "block_timestamp":1786585800000,"from":"{TRX_OWNER}","to":"{TOKEN_HISTORY}",
            "type":"Transfer","value":"1000000"}}"#
    );
    let fake = quiet_history(&balances_only(TOKEN_HISTORY))
        .always(Route::TokenHistory, history_page(&[&row], None))
        .on(Route::TransactionInfoById, Answer::Status(500))
        .on(Route::TransactionInfoById, Answer::body(r#"{"blockNumber":85304900}"#));
    let harness = Harness::new(&fake);
    harness.adapter.set_watch_set(&[watched(9, TOKEN_HISTORY)]).await.unwrap();
    let sink = FakeEventSink::new();
    assert!(!pass(&harness, &sink).await.is_history_complete);
    assert!(records(&sink.drain()).is_empty());
    assert!(pass(&harness, &sink).await.is_history_complete);
    assert_eq!(txids(&records(&sink.drain())), [TOKEN_TXID]);
}

/// Each row costs a lookup, which can take seconds over Tor. The engine gives a pass 120 seconds.
#[tokio::test(start_paused = true)]
async fn bug_a_page_whose_lookups_outlast_a_pass_is_finished_by_the_passes_after_it() {
    let rows: Vec<String> = (0..50i64)
        .map(|index| {
            format!(
                r#"{{"transaction_id":"{index:064x}","token_info":{{"address":"{USDT}"}},
                    "block_timestamp":{},"from":"{TRX_OWNER}","to":"{TOKEN_HISTORY}",
                    "type":"Transfer","value":"1000000"}}"#,
                HEAD_MILLIS - (50 - index) * 3_000
            )
        })
        .collect();
    let page: Vec<&str> = rows.iter().map(String::as_str).collect();
    let fake = balances_only(TOKEN_HISTORY)
        .on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, history_page(&page, None))
        .on(Route::TransactionInfoById, Answer::body(r#"{"id":"aa","blockNumber":85200000}"#));
    let clock = Arc::new(clock_at_head());
    let slow = Arc::new(SlowNode {
        inner: fake,
        clock: Arc::clone(&clock),
        route: Route::TransactionInfoById,
        delay: Duration::from_secs(3),
    });
    let adapter = TronAdapter::new(
        slow,
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(9, TOKEN_HISTORY)]).await.unwrap();

    let mut passes = Vec::new();
    for _ in 0..5u8 {
        let deadline = clock.deadline_in(Duration::from_secs(120));
        passes.push(adapter.sync(deadline, &FakeEventSink::new()).await);
    }
    assert!(
        passes.iter().flatten().any(|progress| progress.is_history_complete),
        "one page of fifty transfers is read in the end, since a pass keeps what the one before it \
         looked up: {passes:?}"
    );
}
