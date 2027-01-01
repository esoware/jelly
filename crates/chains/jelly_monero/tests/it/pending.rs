use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainId, Clock as _, CursorBytes, Deadline, FailureKind,
    FeeSelection, RejectionKind, SignedTx, TxDirection, TxOutcome, TxRecord, WalletEvent,
    test_util::{
        ControlledCursorStore, FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder,
        detected, records,
    },
};
use jelly_monero::{
    MoneroAdapter, MoneroConfig,
    test_util::{account_balance, in_flight, key_images, refusal},
};
use monero_address::SubaddressIndex;
use tokio::time::timeout;

use crate::common::{
    ENDPOINT, FakeNode, Harness, PRIMARY_ID, base_chain, bytes32, config, owned_in, payment,
    reopen, replace_scan, replace_sends, row, stored_scan, stored_sends, stranger, synced_height,
    watched,
};

/// The blocks a reorganization can undo.
const REORG_WINDOW: u64 = 128;

/// The blocks one node can undo.
const TRUSTED_REORG_BLOCKS: u64 = 20;

const OTHER: [u8; 32] = [0xee; 32];

#[tokio::test]
async fn a_pass_reloading_the_committed_scan_keeps_a_reservation_broadcast_meanwhile() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.cursors.scan_pause().store(true, Ordering::SeqCst);
    let broadcasting = async {
        harness.cursors.entered().notified().await;
        harness.adapter.broadcast(&signed).await.unwrap();
        let durable = stored_sends(harness.cursors.as_ref()).await.unwrap().unwrap();
        assert!(durable.with_bytes(|bytes| {
            bytes.windows(signed.raw.as_bytes().len()).any(|window| window == signed.raw.as_bytes())
        }));
        harness.cursors.resume().notify_one();
        durable
    };
    let (_, durable) = tokio::join!(harness.sync(), broadcasting);
    assert_eq!(in_flight(&harness.adapter), 1);
    assert!(!account_balance(&harness.adapter, 0).reserved().is_zero());
    assert_eq!(stored_sends(harness.cursors.as_ref()).await.unwrap(), Some(durable));
}

#[tokio::test(start_paused = true)]
async fn bug_a_pass_does_not_send_a_transaction_whose_reservation_is_not_stored_yet() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.cursors.reservation_pause().store(true, Ordering::SeqCst);
    let pass = async {
        harness.cursors.entered().notified().await;
        let _ = timeout(Duration::from_secs(1), harness.sync()).await;
        let sent = harness.node.published().len();
        harness.cursors.resume().notify_one();
        sent
    };
    let (broadcast, sent) = tokio::join!(harness.adapter.broadcast(&signed), pass);
    broadcast.unwrap();
    assert_eq!(
        sent, 0,
        "expected nothing to leave before the reservation is durable, since a crash here frees \
         the inputs for a second send, but the pass sent the transaction"
    );
}

#[derive(Clone, Copy)]
enum Session {
    Kept,
    Restarted,
}

async fn cross_funded() -> (Harness, SignedTx) {
    let harness = Harness::new().await;
    let funding = harness.account.address(0, 1);
    harness
        .adapter
        .set_watch_set(&[watched(PRIMARY_ID, 0, 0, &harness.primary), watched(8, 0, 1, &funding)])
        .await
        .expect("the watch set is taken");
    let sweep = TxRequestBuilder::new(PRIMARY_ID, &funding, MONERO, Amount::ZERO)
        .fee(FeeSelection::NORMAL)
        .send_max()
        .build();
    let unsigned = harness.adapter.build_tx(&sweep).await.expect("the sweep builds");
    let swept = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs");
    harness.adapter.broadcast(&swept).await.expect("it broadcasts");
    let moved = harness.tip + 1;
    let blocks = base_chain(harness.height).landed(moved, 1, &swept).run(moved + 1, 10, 1).finish();
    let moved_block = blocks
        .iter()
        .find(|block| block.block.number() as u64 == moved)
        .expect("the sweep's block");
    let funding_index = SubaddressIndex::new(0, 1).expect("(0, 1) is a subaddress");
    for output in owned_in(&harness.recorded, moved_block.clone(), &[funding_index]) {
        harness.node.register_real(&output);
    }
    harness.node.serve(blocks);
    harness.node.set_tip(moved + 10);
    harness.sync().await;
    harness.sync().await;
    harness.clock.advance(Duration::from_secs(601));
    (harness, swept)
}

fn terminal_record(events: &[WalletEvent], signed: &SignedTx) -> TxRecord {
    let mut found: Vec<_> =
        records(events).into_iter().filter(|row| row.txid == signed.txid).collect();
    assert_eq!(found.len(), 1, "expected exactly one record for the send, got {found:?}");
    found.remove(0)
}

async fn landed_replay(session: Session) {
    let (mut harness, swept) = cross_funded().await;
    let funding = harness.account.address(0, 1);
    let watches = [watched(PRIMARY_ID, 0, 0, &harness.primary), watched(8, 0, 1, &funding)];
    let moved = harness.tip + 1;
    let cursors = Arc::new(ControlledCursorStore::default());
    let committed = stored_scan(harness.cursors.as_ref()).await.expect("a load").expect("a scan");
    replace_scan(cursors.committed(), committed).await.expect("a store");
    let build = || {
        MoneroAdapter::new(
            Arc::<FakeNode>::clone(&harness.node),
            harness.account.clone(),
            config(),
            Arc::<ControlledCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&harness.clock),
            harness.height,
            None,
        )
    };
    harness.adapter = build().await.expect("the adapter builds");
    harness.adapter.set_watch_set(&watches).await.expect("the watch set is taken");
    let request = payment(&stranger().address(0, 0), 1_000);
    let unsigned = harness.adapter.build_tx(&request).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs");
    harness.adapter.broadcast(&signed).await.expect("it broadcasts");
    let landed = moved + 11;
    let chain = base_chain(harness.height).landed(moved, 1, &swept).run(moved + 1, 10, 1);
    harness.node.serve(chain.landed(landed, 1, &signed).run(landed + 1, REORG_WINDOW, 1).finish());
    harness.node.set_tip(landed + REORG_WINDOW);
    let baseline = stored_scan(cursors.as_ref()).await.expect("a load");
    let (_, emitted) = harness.sync().await;
    let initial = terminal_record(&emitted, &signed);
    assert_eq!(initial.outcome, TxOutcome::Success, "the settling pass reports the send's fate");
    assert_eq!(initial.address_id, PRIMARY_ID, "the first scan uses the request's address");
    assert_eq!(initial.direction, TxDirection::Outgoing, "change is not a payment in");
    assert_eq!(initial.amount, Amount::from_base_units(1_000), "the payment is net of change");
    assert_eq!(
        (in_flight(&harness.adapter), account_balance(&harness.adapter, 0).reserved()),
        (0, Amount::ZERO),
        "an ended send must not reserve inputs"
    );
    let saved = stored_sends(cursors.as_ref()).await.expect("a load").expect("the sends");
    assert!(
        saved.with_bytes(|bytes| !bytes
            .windows(signed.raw.as_bytes().len())
            .any(|window| window == signed.raw.as_bytes())),
        "an ended send must not retain signed bytes"
    );
    cursors.discard();
    assert_eq!(
        stored_scan(cursors.as_ref()).await.expect("a load"),
        baseline,
        "the stored scan still lags"
    );
    if matches!(session, Session::Restarted) {
        harness.adapter = build().await.expect("the adapter builds");
        harness.adapter.set_watch_set(&watches).await.expect("the watch set is taken");
        assert_eq!(
            (in_flight(&harness.adapter), account_balance(&harness.adapter, 0).reserved()),
            (0, Amount::ZERO),
            "an ended send must not reserve inputs"
        );
    }
    let (_, replay) = harness.sync().await;
    let replayed = terminal_record(&replay, &signed);
    assert_eq!(
        replayed.address_id, PRIMARY_ID,
        "the replay must retain the request's address, not the funding address"
    );
    assert_eq!(replayed.amount, initial.amount, "the replay keeps the amount");
    assert_eq!(replayed.fee, initial.fee, "the replay keeps the fee");
    assert_eq!(replayed.outcome, initial.outcome, "the replay keeps the outcome");
    cursors.commit().await;
    let (_, quiet) = harness.sync().await;
    assert!(
        !records(&quiet).iter().any(|row| row.txid == signed.txid),
        "acknowledged settlements stay quiet"
    );
}

#[tokio::test]
async fn a_landed_send_replays_under_its_sender_after_a_discarded_checkpoint() {
    landed_replay(Session::Kept).await;
}

#[tokio::test]
async fn a_landed_send_replays_under_its_sender_after_a_discarded_checkpoint_and_a_restart() {
    landed_replay(Session::Restarted).await;
}

#[tokio::test]
async fn a_payment_whose_end_was_lost_is_reported_again() {
    let config = MoneroConfig { abandon_after_blocks: 5, ..config() };
    let mut harness = Harness::with(config.clone()).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    harness.node.forget(&bytes32(signed.txid.value()));
    harness.node.serve(base_chain(harness.height).run(harness.tip + 1, 5, 1).finish());
    harness.node.set_tip(harness.tip + 5);
    harness.cursors.reservation_refusal().store(true, Ordering::SeqCst);
    let events = FakeEventSink::new();
    harness.adapter.sync(Deadline::NEVER, &events).await.unwrap_err();
    assert_eq!(in_flight(&harness.adapter), 1, "its end could not be written");
    harness.cursors.reservation_refusal().store(false, Ordering::SeqCst);
    let lost = events.records();
    harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config).await;
    let (_, emitted) = harness.sync().await;
    let again = records(&emitted);
    assert_eq!(again, lost);
    let ended = again.last().expect("its end");
    assert_eq!((&ended.txid, ended.outcome), (&signed.txid, TxOutcome::Failed));
    assert_eq!((ended.address_id, ended.fee), (PRIMARY_ID, Some(Amount::ZERO)));
    assert_eq!(ended.counterparty.as_deref(), Some(harness.primary.as_str()));
    assert_eq!(ended.timestamp, harness.clock.now_secs().ok());
    assert_eq!(in_flight(&harness.adapter), 0);
}

fn failed(records: &[TxRecord]) -> Option<&TxRecord> {
    records.iter().find(|record| record.outcome == TxOutcome::Failed)
}

#[tokio::test]
async fn a_send_that_lands_stops_being_in_flight_and_is_reported_once() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let images = key_images(&signed);
    let txid = bytes32(signed.txid.value());

    let landed = harness.tip + 1;
    let chain = |on_top: u64| {
        base_chain(harness.height)
            .spending(landed, 1, txid, &images, 6_000)
            .run(landed + 1, on_top, 1)
            .finish()
    };
    harness.node.serve(chain(3));
    harness.node.set_tip(landed + 3);

    let (_, events) = harness.sync().await;
    assert_eq!(account_balance(&harness.adapter, 0).reserved(), Amount::ZERO, "it landed");
    let reported = records(&events);
    let spends: Vec<&TxRecord> =
        reported.iter().filter(|record| record.txid == signed.txid).collect();
    assert_eq!(spends.len(), 1, "the spend is reported exactly once: {spends:?}");
    let spend = spends[0];
    assert_eq!(spend.outcome, TxOutcome::Success);
    assert_eq!(spend.fee, Some(Amount::from_base_units(6_000)));
    assert!(failed(&reported).is_none(), "a landed send is not a failure");
    assert_eq!(spend.confirmations, 4);

    for (on_top, expected) in [(REORG_WINDOW - 1, 1), (REORG_WINDOW, 0)] {
        harness.node.serve(chain(on_top));
        harness.node.set_tip(landed + on_top);
        let asked = harness.node.known_endpoints().len();
        let (_, events) = harness.sync().await;
        assert!(records(&events).is_empty(), "it is not reported again: {events:?}");
        assert_eq!(in_flight(&harness.adapter), expected, "under {on_top} blocks");
        assert_eq!(harness.node.known_endpoints().len(), asked, "no node is asked about it");
    }
    let raw = signed.raw.as_bytes();
    let blob = stored_sends(&*harness.cursors).await.unwrap().expect("the build stored its ring");
    assert!(
        blob.with_bytes(|bytes| !bytes.windows(raw.len()).any(|window| window == raw)),
        "a settled send is still reserved on disk"
    );
}

#[tokio::test]
async fn a_send_no_node_holds_is_resent_until_its_budget_runs_out() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let txid = bytes32(signed.txid.value());

    harness.node.forget(&txid);
    let sent = harness.node.published().len();
    let (_, events) = harness.sync().await;
    assert_eq!(in_flight(&harness.adapter), 1, "still inside its budget");
    assert!(harness.node.published().len() > sent, "the identical bytes went out again");
    assert!(failed(&records(&events)).is_none());
    let ring_node = Some(ENDPOINT.to_owned());
    assert!(
        harness.node.broadcast_endpoints().iter().all(|endpoint| *endpoint == ring_node),
        "they went back only to the node that served the ring"
    );
    assert!(harness.node.known_endpoints().iter().all(|endpoint| *endpoint == ring_node));

    harness.node.set_tip(harness.tip + 30);
    harness.node.serve(base_chain(harness.height).run(harness.tip + 1, 30, 1).finish());
    harness.node.forget(&txid);
    let (_, events) = harness.sync().await;
    assert_eq!(in_flight(&harness.adapter), 0, "its budget ran out");
    let reported = records(&events);
    let failure = failed(&reported).expect("it was reported failed");
    assert_eq!(failure.txid, signed.txid);
    assert!(
        account_balance(&harness.adapter, 0).spendable() > Amount::ZERO,
        "its inputs went back"
    );

    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    assert_eq!(in_flight(&reopened), 0, "a dead send does not come back at the next unlock");
    assert!(account_balance(&reopened, 0).spendable() > Amount::ZERO);
}

#[tokio::test]
async fn a_send_no_node_admits_to_holding_is_resent_once_a_block() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    for (tip, expected) in [(harness.tip, 2), (harness.tip, 2), (harness.tip + 1, 3)] {
        harness.node.serve(base_chain(harness.height).run(harness.tip + 1, 1, 1).finish());
        harness.node.set_tip(tip);
        harness.node.forget(&bytes32(signed.txid.value()));
        harness.sync().await;
        assert_eq!(harness.node.published().len(), expected, "at block {tip}");
    }
}

#[tokio::test]
async fn a_send_its_ring_node_still_holds_is_never_resent() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    harness.send(Some(1_000)).await;
    let sent = harness.node.published().len();

    harness.node.set_tip(harness.tip + 29);
    for _ in 0..3 {
        let (_, events) = harness.sync().await;
        assert!(failed(&records(&events)).is_none());
    }
    assert_eq!(in_flight(&harness.adapter), 1, "the node still holds it, so it is still alive");
    assert_eq!(harness.node.published().len(), sent, "bytes the node holds are not sent again");
    assert!(harness.node.known_endpoints().len() >= 3, "the node was asked every pass");
    assert!(
        harness.node.known_endpoints().iter().all(|endpoint| endpoint.as_deref() == Some(ENDPOINT)),
        "and only the node that served the ring was asked"
    );
}

#[tokio::test]
async fn an_unreachable_ring_node_hands_the_follow_up_to_another_node() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let txid = bytes32(signed.txid.value());
    harness.node.forget(&txid);
    harness.node.set_named_unreachable(true);
    let sent = harness.node.published().len();

    harness.sync().await;
    let asked = harness.node.known_endpoints();
    assert_eq!(
        asked[asked.len() - 2..],
        [Some(ENDPOINT.to_owned()), None],
        "the ring node first, and the pool once it could not be reached"
    );
    assert_eq!(harness.node.broadcast_endpoints().last(), Some(&None));
    assert!(harness.node.published().len() > sent, "the bytes reached another node");
    assert_eq!(in_flight(&harness.adapter), 1);
}

#[tokio::test]
async fn an_in_flight_send_survives_a_restart() {
    let harness = Harness::new().await;
    harness.send(Some(1_000)).await;
    let reserved = account_balance(&harness.adapter, 0).reserved();
    assert!(reserved > Amount::ZERO);

    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    assert_eq!(in_flight(&reopened), 1, "a payment in the air survives a lock and unlock");
    assert_eq!(account_balance(&reopened, 0).reserved(), reserved);
}

const MONERO: AssetId = AssetId::Native(ChainId::Monero);

#[tokio::test]
async fn a_payment_to_another_of_its_own_accounts_leaves_the_account_it_spent_from() {
    let harness = Harness::new().await;
    let request = payment(&harness.account.address(1, 0), 1_000);
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.adapter.broadcast(&signed).await.unwrap();

    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    let (_, events) = harness.sync().await;

    let spend = records(&events)
        .into_iter()
        .find(|record| record.txid == signed.txid && record.address_id == PRIMARY_ID)
        .expect("the send was reported against account 0");
    assert_eq!(
        (spend.direction, spend.amount),
        (TxDirection::Outgoing, Amount::from_base_units(1_000)),
        "expected account 0 to record 1000 piconero leaving it, got {:?} of {:?}",
        spend.direction,
        spend.amount
    );
}

async fn landed_cross_funded_payment() -> (Harness, SignedTx) {
    let (harness, swept) = cross_funded().await;
    let moved = harness.tip + 1;
    let unlocked = moved + 10;
    let request = payment(&stranger().address(0, 0), 1_000);
    let unsigned = harness.adapter.build_tx(&request).await.expect("it builds");
    let paid = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs");
    harness.adapter.broadcast(&paid).await.expect("it broadcasts");
    let landed = unlocked + 1;
    harness.node.serve(
        base_chain(harness.height)
            .landed(moved, 1, &swept)
            .run(moved + 1, 10, 1)
            .landed(landed, 1, &paid)
            .finish(),
    );
    harness.node.set_tip(landed);
    (harness, paid)
}

fn filed_under(events: &[WalletEvent], signed: &SignedTx) -> Vec<i64> {
    records(events)
        .into_iter()
        .filter(|record| record.txid == signed.txid)
        .map(|record| record.address_id)
        .collect()
}

#[tokio::test]
async fn a_send_made_right_after_a_long_lock_stays_in_flight_inside_its_budget() {
    let harness = Harness::new().await;
    let budget = config().abandon_after_blocks;
    let gap = budget + 10;
    let grown = harness.tip + gap;
    harness.node.serve(base_chain(harness.height).run(harness.tip + 1, gap, 1).finish());
    harness.node.set_tip(grown);

    let adapter = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    let unsigned = adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let txid = bytes32(signed.txid.value());

    harness.node.forget(&txid);
    let events = FakeEventSink::new();
    adapter.sync(harness.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    let reported = records(&events.drain());
    assert!(
        failed(&reported).is_none() && in_flight(&adapter) == 1,
        "expected a send broadcast zero blocks ago to stay in flight inside its {budget}-block \
         budget, but it was reported {:?} with {} sends left in flight",
        failed(&reported).map(|record| record.outcome),
        in_flight(&adapter)
    );
}

#[tokio::test]
async fn an_unreadable_sends_blob_refuses_every_unlock_and_is_left_as_it_was() {
    let harness = Harness::new().await;
    harness.send(Some(1_000)).await;
    let saved = stored_sends(&*harness.cursors).await.unwrap().unwrap();
    let mut future = saved.with_bytes(<[u8]>::to_vec);
    future[8] = 99;
    let truncated = saved.with_bytes(|bytes| bytes[..bytes.len() - 1].to_vec());
    let broadcasts = harness.node.broadcast_endpoints().len();
    for bytes in [future, truncated, b"unreadable".to_vec()] {
        replace_sends(&*harness.cursors, CursorBytes::copied(&bytes)).await.unwrap();
        for _ in 0..2 {
            MoneroAdapter::new(
                Arc::<FakeNode>::clone(&harness.node),
                harness.account.clone(),
                config(),
                Arc::<MemoryCursorStore>::clone(&harness.cursors),
                Arc::<FakeClock>::clone(&harness.clock),
                harness.height,
                None,
            )
            .await
            .unwrap_err();
        }
        assert!(
            stored_sends(&*harness.cursors)
                .await
                .unwrap()
                .unwrap()
                .with_bytes(|stored| stored == bytes)
        );
        assert_eq!(harness.node.broadcast_endpoints().len(), broadcasts);
    }
}

#[tokio::test]
async fn an_unreadable_scan_blob_is_rescanned_with_every_send_in_flight_still_reserved() {
    let harness = Harness::new().await;
    harness.send(Some(1_000)).await;
    let saved = stored_sends(&*harness.cursors).await.unwrap().unwrap();
    let reserved = account_balance(&harness.adapter, 0).reserved();
    replace_scan(&*harness.cursors, CursorBytes::copied(b"unreadable scan")).await.unwrap();
    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    assert_eq!(in_flight(&reopened), 1);
    reopened
        .sync(harness.clock.deadline_in(Duration::from_secs(30)), &FakeEventSink::new())
        .await
        .unwrap();
    assert_eq!(account_balance(&reopened, 0).reserved(), reserved);
    assert_eq!(stored_sends(&*harness.cursors).await.unwrap(), Some(saved));
}

#[tokio::test]
async fn bug_a_rescan_keeps_a_settled_send_under_the_address_it_was_sent_from() {
    let (harness, paid) = landed_cross_funded_payment().await;
    harness.sync().await;
    harness.sync().await;

    let subaddresses = harness.adapter.subaddresses().expect("monero mints subaddresses");
    subaddresses.register_window(9, 9).await.unwrap();
    let (_, rescanned) = harness.sync().await;
    assert_eq!(
        filed_under(&rescanned, &paid),
        [PRIMARY_ID],
        "expected a rescan to file the send once, under the address it was sent from and not the \
         subaddress that funded it"
    );
}

#[tokio::test]
async fn bug_a_ring_node_that_answers_only_with_errors_hands_the_follow_up_to_another_node() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    harness.node.forget(&bytes32(signed.txid.value()));
    harness.node.fail_named_with(FailureKind::Server);

    harness.node.serve(base_chain(harness.height).run(harness.tip + 1, 30, 1).finish());
    harness.node.set_tip(harness.tip + 30);
    for _ in 0..3 {
        harness.sync().await;
    }
    let asked = harness.node.known_endpoints();
    assert!(
        asked.contains(&None),
        "expected another node to be asked about a send whose ring node only fails, long past \
         its budget, but its inputs stay reserved while the wallet asks only {asked:?}"
    );
}

#[tokio::test]
async fn bug_a_sweep_does_not_pay_to_spend_the_empty_change_of_the_last_one() {
    let harness = Harness::new().await;
    let (_, swept) = harness.send(None).await;
    let landed = harness.tip + 1;
    let blocks = base_chain(harness.height).landed(landed, 1, &swept).run(landed + 1, 10, 1);
    let blocks = blocks.finish();
    let mined = blocks.iter().find(|block| block.block.number() as u64 == landed).unwrap();
    for output in owned_in(&harness.recorded, mined.clone(), &[]) {
        harness.node.register_real(&output);
    }
    harness.node.serve(blocks);
    harness.node.set_tip(landed + 10);
    harness.sync().await;
    let unsigned = harness.adapter.build_tx(&harness.request(None)).await.unwrap();
    // wallet2's `create_transactions_all` skips an output worth less than its input costs.
    assert_eq!(
        row(&unsigned.preview.details, "Inputs"),
        Some("1"),
        "expected a sweep to spend only the coin that holds the balance, but a second input \
         worth nothing raised its fee to {:?}",
        unsigned.preview.fee
    );
}

#[tokio::test]
async fn bug_a_transfer_from_a_subaddress_to_itself_is_not_reported_as_a_payment_in() {
    const SUBADDRESS_ID: i64 = 8;
    let harness = Harness::new().await;
    let subaddress = harness.account.address(0, 1);
    harness
        .adapter
        .set_watch_set(&[
            watched(PRIMARY_ID, 0, 0, &harness.primary),
            watched(SUBADDRESS_ID, 0, 1, &subaddress),
        ])
        .await
        .unwrap();
    let mut request = payment(&subaddress, 1_000);
    request.from_address_ids = vec![SUBADDRESS_ID];
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.adapter.broadcast(&signed).await.unwrap();

    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    let (_, events) = harness.sync().await;
    let reported: Vec<TxDirection> = records(&events)
        .into_iter()
        .filter(|record| record.txid == signed.txid && record.address_id == SUBADDRESS_ID)
        .map(|record| record.direction)
        .collect();
    // The last record sets the direction of the store's one row per address and transaction.
    assert_eq!(
        reported.last(),
        Some(&TxDirection::SelfTransfer),
        "expected coins sent from a subaddress to itself to read as a self transfer, but the \
         wallet reported {reported:?}"
    );
}

#[tokio::test]
async fn bug_a_refused_resend_keeps_the_inputs_of_a_send_a_node_already_accepted() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    harness.node.forget(&bytes32(signed.txid.value()));
    harness.node.refuse_with(refusal(RejectionKind::DoubleSpend));

    let (_, events) = harness.sync().await;
    assert_eq!(
        (in_flight(&harness.adapter), failed(&records(&events))),
        (1, None),
        "expected the accepted send to hold its inputs until one of its key images lands on \
         chain, but one node's word released them and reported the payment failed"
    );
}

#[tokio::test]
async fn bug_coins_an_address_sends_itself_keep_an_amount_in_history() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    let (_, events) = harness.sync().await;

    let record = terminal_record(&events, &signed);
    assert_eq!(record.direction, TxDirection::SelfTransfer);
    assert!(
        record.amount >= Amount::from_base_units(1_000),
        "expected the 1000 piconero the address sent itself to stay in its history, but once the \
         send landed its amount became {:?}",
        record.amount
    );
}

#[tokio::test]
async fn bug_a_send_is_not_given_up_before_the_blocks_it_could_be_in_are_scanned() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(
        base_chain(harness.height).landed(landed, 1, &signed).run(landed + 1, 10, 1).finish(),
    );
    harness.node.set_tip(landed + 10);
    // A ring node that is catching up does not know a transaction mined past its own last block.
    harness.node.forget(&bytes32(signed.txid.value()));

    let events = FakeEventSink::new();
    let progress = harness.adapter.sync(Deadline::EXPIRED, &events).await.unwrap();
    assert!(synced_height(progress) < Some(landed), "the pass ran out of time below the send");
    let reported = records(&events.drain());
    assert!(
        failed(&reported).is_none() && in_flight(&harness.adapter) == 1,
        "expected a send mined in block {landed} to stay in flight until the scan gets there, but \
         a pass that read only to {:?} reported {:?} and left {} sends in flight",
        synced_height(progress),
        failed(&reported).map(|record| record.outcome),
        in_flight(&harness.adapter)
    );
}

#[tokio::test]
async fn bug_a_send_only_its_ring_node_claims_is_offered_to_others_and_given_up_in_the_end() {
    // Resends stop 2,160 blocks before a send is given up.
    let budget = 2_200;
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: budget, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    // Its decoys are made up, say, so no other node takes it.
    harness.node.withhold(bytes32(signed.txid.value()));
    harness.node.refuse_with(refusal(RejectionKind::MissingOrSpent));
    harness.node.serve(base_chain(harness.height).run(harness.tip + 1, budget, 1).finish());
    for (age, offers, is_failed) in
        [(29, 0, false), (30, 1, false), (30, 1, false), (41, 1, false), (budget, 2, true)]
    {
        harness.node.set_tip(harness.tip + age);
        let (_, events) = harness.sync().await;
        let offered = harness.node.broadcast_endpoints();
        assert_eq!(offered.iter().filter(|to| to.is_none()).count(), offers, "after {age} blocks");
        assert_eq!(failed(&records(&events)).is_some(), is_failed, "after {age} blocks");
    }
    assert_eq!(account_balance(&harness.adapter, 0).reserved(), Amount::ZERO);
}

#[tokio::test]
async fn bug_a_send_no_other_node_was_offered_is_offered_before_it_is_given_up() {
    let budget = 2_200;
    let config = MoneroConfig { abandon_after_blocks: budget, ..config() };
    let mut harness = Harness::with(config.clone()).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let txid = bytes32(signed.txid.value());
    harness.node.withhold(txid);
    harness.node.serve(base_chain(harness.height).run(harness.tip + 1, budget, 1).finish());
    harness.node.set_tip(harness.tip + budget);

    let (_, events) = harness.sync().await;
    assert!(failed(&records(&events)).is_none(), "its ring node can still have it mined");
    assert_eq!(harness.node.broadcast_endpoints().last(), Some(&None), "another node has it now");

    // A restricted node hides a transaction while Dandelion++ relays it.
    harness.node.forget(&txid);
    harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config).await;
    let (_, events) = harness.sync().await;
    assert!(failed(&records(&events)).is_none(), "a node took it only just now");
    assert_eq!(in_flight(&harness.adapter), 1);
}

#[tokio::test]
async fn bug_a_send_a_reorganization_removed_is_sent_again() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    let chain = base_chain(harness.height).landed(landed, 1, &signed).run(landed + 1, 1, 1);
    harness.node.serve(chain.finish());
    harness.node.set_tip(landed + 1);
    harness.sync().await;
    let sent = harness.node.published().len();

    harness.node.forget(&bytes32(signed.txid.value()));
    harness.node.serve(base_chain(harness.height).run(landed, 3, 9).finish());
    harness.node.set_tip(landed + 2);
    let (_, events) = harness.sync().await;
    assert_eq!(harness.node.published().len(), sent + 1);
    assert!(failed(&records(&events)).is_none());
    assert!(account_balance(&harness.adapter, 0).reserved() > Amount::ZERO);
}

#[tokio::test]
async fn bug_a_send_another_one_replaced_fails_only_once_no_reorganization_can_bring_it_back() {
    let harness = Harness::new().await;
    let (_, swept) = harness.send(None).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &swept).finish());
    harness.node.set_tip(landed);
    harness.sync().await;

    let coin = key_images(&swept)[0];
    let chain = base_chain(harness.height).spending(landed, 9, OTHER, &[coin], 900);
    harness.node.serve(chain.run(landed + 1, TRUSTED_REORG_BLOCKS, 9).finish());
    let outcome = async |depth| {
        harness.node.set_tip(landed + depth);
        let (_, events) = harness.sync().await;
        failed(&records(&events)).map(|record| record.txid.clone())
    };
    harness.node.know(OTHER);
    assert_eq!(outcome(TRUSTED_REORG_BLOCKS - 1).await, None);
    harness.node.forget(&OTHER);
    assert_eq!(outcome(TRUSTED_REORG_BLOCKS).await, None, "one node can make the blocks up");
    harness.node.know(OTHER);
    assert_eq!(outcome(TRUSTED_REORG_BLOCKS).await, Some(swept.txid.clone()));
    let left = account_balance(&harness.adapter, 0);
    let other_coin = Amount::from(harness.recorded.output_amount);
    assert_eq!((left.total(), left.spendable()), (other_coin, other_coin), "it is free again");
}

/// The app can stop between the broadcast and the row the engine writes after it.
#[tokio::test]
async fn bug_a_payment_that_was_never_recorded_is_listed_after_a_restart() {
    let mut harness = Harness::new().await;
    let (unsigned, signed) = harness.send(Some(1_000)).await;
    let height = harness.height;
    harness.adapter = reopen(&harness, harness.account.clone(), height, config()).await;
    let (_, events) = harness.sync().await;
    let [record] = &detected(&events)[..] else { panic!("one record, not {events:?}") };
    assert_eq!(record.txid, signed.txid);
    assert_eq!((record.outcome, record.direction), (TxOutcome::Unknown, TxDirection::SelfTransfer));
    assert_eq!((record.address_id, record.amount), (PRIMARY_ID, unsigned.preview.amount));
}

#[tokio::test]
async fn bug_a_send_a_reorganization_removed_for_good_ends_as_failed() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    harness.sync().await;

    // The new branch lacks the send, and no pool holds it, as when one of its decoys went too.
    harness.node.forget(&bytes32(signed.txid.value()));
    harness.node.refuse_with(refusal(RejectionKind::MissingOrSpent));
    let coin = Amount::from(harness.recorded.output_amount);
    // monerod keeps what a reorganization put back in its pool for a week of 5040 blocks.
    harness.node.serve(base_chain(harness.height).run(landed, 5_041, 9).finish());
    for (tip, is_failed) in [(landed + 9, false), (landed + 5_039, false), (landed + 5_040, true)] {
        harness.node.set_tip(tip);
        let mut events = harness.sync().await.1;
        events.extend(harness.sync().await.1);
        assert_eq!(failed(&records(&events)).is_some(), is_failed, "at {tip}: {events:?}");
        let reserved = account_balance(&harness.adapter, 0).reserved();
        assert_eq!(reserved, if is_failed { Amount::ZERO } else { coin }, "at {tip}");
    }
    let released = account_balance(&harness.adapter, 0).spendable();
    assert_eq!(released, coin.checked_add(coin).unwrap());
}

#[tokio::test]
async fn a_displaced_sweep_gives_back_only_the_coin_nothing_else_spent() {
    let harness = Harness::new().await;
    let (_, sweep) = harness.send(None).await;
    let spent = harness.own_key_images()[0];
    assert!(key_images(&sweep).contains(&spent), "the sweep spends both coins");
    let landed = harness.tip + 1;
    let chain = base_chain(harness.height).spending(landed, 1, OTHER, &[spent], 900);
    harness.node.serve(chain.run(landed + 1, TRUSTED_REORG_BLOCKS, 1).finish());
    harness.node.set_tip(landed + TRUSTED_REORG_BLOCKS);
    harness.node.know(OTHER);
    let (_, events) = harness.sync().await;
    assert_eq!(terminal_record(&events, &sweep).outcome, TxOutcome::Failed);

    let one_coin = Amount::from(harness.recorded.output_amount);
    let held = || {
        let balance = account_balance(&harness.adapter, 0);
        (balance.total(), balance.spendable())
    };
    assert_eq!(held(), (one_coin, one_coin));

    let subaddresses = harness.adapter.subaddresses().expect("monero mints subaddresses");
    subaddresses.register_window(9, 9).await.unwrap();
    harness.sync().await;
    assert_eq!(held(), (one_coin, one_coin), "and after reading the chain again");
}

/// The app stops once the sends no longer hold it, before the pass stores its scan.
#[tokio::test]
async fn a_failed_send_leaves_no_coin_held_when_the_app_stops_after_forgetting_it() {
    let mut harness = Harness::new().await;
    let (_, swept) = harness.send(None).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &swept).finish());
    harness.node.set_tip(landed);
    harness.sync().await;

    let chain =
        base_chain(harness.height).spending(landed, 9, OTHER, &key_images(&swept)[..1], 900);
    harness.node.serve(chain.run(landed + 1, TRUSTED_REORG_BLOCKS, 9).finish());
    harness.node.set_tip(landed + TRUSTED_REORG_BLOCKS);
    harness.node.know(OTHER);
    harness.cursors.reservation_pause().store(true, Ordering::SeqCst);
    let stopping = async {
        harness.cursors.entered().notified().await;
        harness.cursors.scan_refusal().store(true, Ordering::SeqCst);
        harness.cursors.resume().notify_one();
    };
    let events = FakeEventSink::new();
    let (stopped, ()) = tokio::join!(harness.adapter.sync(Deadline::NEVER, &events), stopping);
    stopped.unwrap_err();
    harness.cursors.scan_refusal().store(false, Ordering::SeqCst);

    harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    harness.sync().await;
    assert_eq!(in_flight(&harness.adapter), 0);
    let left = account_balance(&harness.adapter, 0);
    let other_coin = Amount::from(harness.recorded.output_amount);
    assert_eq!((left.total(), left.spendable()), (other_coin, other_coin));
}

#[tokio::test]
async fn a_send_that_landed_after_it_was_given_up_keeps_its_coin_through_a_reorganization() {
    let harness = Harness::with(MoneroConfig { abandon_after_blocks: 5, ..config() }).await;
    let (_, signed) = harness.send(Some(1_000)).await;
    harness.node.forget(&bytes32(signed.txid.value()));
    let given_up = harness.tip + 5;
    let chain = || base_chain(harness.height).run(harness.tip + 1, 5, 1);
    harness.node.serve(chain().finish());
    harness.node.set_tip(given_up);
    let (_, events) = harness.sync().await;
    assert!(failed(&records(&events)).is_some());

    harness.node.serve(chain().landed(given_up + 1, 1, &signed).finish());
    harness.node.set_tip(given_up + 1);
    harness.sync().await;
    harness.node.serve(chain().run(given_up + 1, 2, 9).finish());
    harness.node.set_tip(given_up + 2);
    harness.sync().await;
    let coin = Amount::from(harness.recorded.output_amount);
    let left = account_balance(&harness.adapter, 0);
    assert_eq!((left.spendable(), left.reserved()), (coin, coin), "a pool can still hold it");
}

#[tokio::test]
async fn a_send_that_landed_far_below_the_tip_keeps_its_coin_when_its_block_is_replaced() {
    let mut harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    let slow = MoneroConfig { blocks_per_pass: 5, batch_blocks: 5, ..config() };
    harness.adapter = reopen(&harness, harness.account.clone(), harness.height, slow).await;
    let chain = base_chain(harness.height).landed(landed, 1, &signed);
    harness.node.serve(chain.run(landed + 1, REORG_WINDOW, 1).finish());
    harness.node.set_tip(landed + REORG_WINDOW);
    let (progress, _) = harness.sync().await;
    assert_eq!(synced_height(progress), Some(landed + 4), "the scan is behind the node");
    assert_eq!(in_flight(&harness.adapter), 0, "and the send ended");

    harness.node.serve(base_chain(harness.height).run(landed, REORG_WINDOW + 1, 9).finish());
    harness.sync().await;
    let coin = Amount::from(harness.recorded.output_amount);
    let left = account_balance(&harness.adapter, 0);
    assert_eq!((left.spendable(), left.reserved()), (coin, coin), "a pool can still hold it");
}
