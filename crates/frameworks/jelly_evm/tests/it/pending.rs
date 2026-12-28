use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use alloy::hex;
use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainError, ChainId, CursorBytes,
    CursorScope, CursorStore as _, CustomToken, EventSink, FeeSelection, HeldReason,
    ReservationSlot, ScanStream, TokenId, TxCall, TxDetection, TxDirection, TxId, TxOutcome,
    TxRecord, WalletEvent, WatchedAddress,
    test_util::{
        ControlledCursorStore, FakeClock, FakeEventSink, balance_updates, detected, records,
    },
};
use jelly_evm::{EvmAdapter, Method};
use tokio::time::timeout;

use crate::common::{
    Answer, BSC, DEEP_ETHEREUM, ETH, ETHEREUM, FakeNode, GWEI, Harness, PEER, SIGNER, Setup,
    TEST_KEY, TIP, TIP_HEX, USDT, added_token, aggregate, key_material, payment, pinned, quantity,
    receipt, receipt_for, sheet, sheet_index, sheets_on, usdt, watched, word,
};

async fn seed_settlement_store(harness: &Harness, cursors: &ControlledCursorStore) -> CursorBytes {
    let baseline = harness
        .cursors
        .load_scan(CursorScope::Address(7), ScanStream::EvmLogScan)
        .await
        .expect("the store answers")
        .expect("baseline");
    let reservation = harness.stored_sent_set().await.expect("reservation");
    cursors
        .committed()
        .advance(CursorScope::Address(7), ScanStream::EvmLogScan, baseline.clone())
        .await
        .expect("the store answers");
    cursors
        .reserve(CursorScope::Address(7), ReservationSlot::EvmNonces, reservation)
        .await
        .expect("the store answers");
    baseline
}

fn settlement_adapter(harness: &Harness, cursors: &Arc<ControlledCursorStore>) -> EvmAdapter {
    EvmAdapter::builder(
        ETHEREUM,
        Arc::<FakeNode>::clone(&harness.node),
        Arc::<ControlledCursorStore>::clone(cursors),
        Arc::<FakeClock>::clone(&harness.clock),
    )
    .config(Setup::default().one_window().config)
    .build()
}

async fn settlement_loss(should_restart: bool) {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.sync().await.expect("the first pass syncs");
    let signed = harness.send(&payment(PEER, 12)).await;
    let cursors = Arc::new(ControlledCursorStore::default());
    let baseline = seed_settlement_store(&harness, &cursors).await;
    let build = || settlement_adapter(&harness, &cursors);
    let mut adapter = build();
    adapter
        .set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)])
        .await
        .expect("the signer is watched");
    harness.node.quiet(&sheet(4 * ETH - 21_000 * 20 * GWEI));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(signed.txid.value(), TIP - 100)),
    );
    let events = FakeEventSink::new();
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    assert!(
        events
            .drain()
            .iter()
            .any(|event| matches!(event, WalletEvent::TxDetected(row) if row.txid == signed.txid)),
        "the initial pass emits the real receipt"
    );
    cursors.discard();
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    assert_eq!(
        cursors
            .committed()
            .load_scan(CursorScope::Address(7), ScanStream::EvmLogScan)
            .await
            .expect("the store answers"),
        Some(baseline),
        "queue acceptance must not commit the baseline"
    );
    if should_restart {
        drop(adapter);
        adapter = build();
        adapter
            .set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)])
            .await
            .expect("the signer is watched");
    }
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    let replay = events.drain();
    assert!(!replay.iter().any(|event| matches!(event, WalletEvent::TxDetected(row) if row.detection == TxDetection::BalanceDelta)), "settlement must still explain the committed native baseline: {replay:?}");
    assert!(replay.iter().any(|event| matches!(event, WalletEvent::TxDetected(row) if row.txid == signed.txid && row.outcome == TxOutcome::Success)), "the lost real receipt must replay: {replay:?}");
    cursors.commit().await;
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    assert!(
        !events.drain().iter().any(|event| matches!(event, WalletEvent::TxDetected(_))),
        "committed receipts are not replayed"
    );
}

#[tokio::test]
async fn a_receipt_whose_checkpoint_was_lost_is_reported_again_in_the_same_session() {
    settlement_loss(false).await;
}

#[tokio::test]
async fn a_receipt_whose_checkpoint_was_lost_is_reported_again_after_a_restart() {
    settlement_loss(true).await;
}

async fn outstanding_batch_loss(should_restart: bool, is_replaced: bool) {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    harness.node.quiet(&sheet(10 * ETH));
    known(&harness);
    harness.sync().await.expect("the first pass syncs");
    let first = harness.send(&payment(PEER, 12)).await;
    let second = harness.send(&payment(PEER, 13)).await;
    let third = harness.send(&payment(PEER, 14)).await;
    let cursors = Arc::new(ControlledCursorStore::default());
    let baseline = seed_settlement_store(&harness, &cursors).await;
    let build = || settlement_adapter(&harness, &cursors);
    let mut adapter = build();
    adapter
        .set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)])
        .await
        .expect("the signer is watched");
    harness
        .node
        .on(Method::GetTransactionReceipt, Answer::ok(&receipt_for(first.txid.value(), TIP - 100)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    let events = FakeEventSink::new();
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    assert!(
        events
            .drain()
            .iter()
            .any(|event| matches!(event, WalletEvent::TxDetected(row) if row.txid == first.txid)),
        "the earlier window includes its settlement"
    );
    assert_eq!(
        cursors
            .committed()
            .load_scan(CursorScope::Address(7), ScanStream::EvmLogScan)
            .await
            .expect("the store answers"),
        Some(baseline),
        "neither window committed"
    );

    if is_replaced {
        // Another wallet with the same key took both nonces.
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(15)));
        harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
        adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
        events.drain();
        harness.clock.advance(Duration::from_mins(5));
    } else {
        for signed in [&second, &third] {
            harness.node.on(
                Method::GetTransactionReceipt,
                Answer::ok(&receipt_for(signed.txid.value(), TIP - 100)),
            );
        }
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(15)));
    }
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    let later = events.drain();
    for signed in [&first, &second, &third] {
        assert!(
            later.iter().any(
                |event| matches!(event, WalletEvent::TxDetected(row) if row.txid == signed.txid)
            ),
            "later window includes every settlement: {later:?}"
        );
    }
    cursors.commit_prefix(1).await;
    let committed = cursors
        .committed()
        .load_scan(CursorScope::Address(7), ScanStream::EvmLogScan)
        .await
        .expect("the store answers")
        .expect("checkpoint");
    let committed: serde_json::Value =
        committed.with_bytes(|bytes| serde_json::from_slice(bytes)).expect("stored json");
    assert_eq!(
        committed.get("settledThrough").and_then(serde_json::Value::as_u64),
        Some(1),
        "only the earlier window committed"
    );
    cursors.discard();
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    if should_restart {
        drop(adapter);
        adapter = build();
        adapter
            .set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)])
            .await
            .expect("the signer is watched");
    }
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    let replay = events.drain();
    for signed in [&second, &third] {
        let outcome = if is_replaced { TxOutcome::Replaced } else { TxOutcome::Success };
        assert!(replay.iter().any(|event| matches!(event, WalletEvent::TxDetected(row) if row.txid == signed.txid && row.outcome == outcome)), "earlier checkpoint must not acknowledge the later settlement batch: {replay:?}");
    }
    cursors.commit().await;
    adapter.sync(harness.deadline(), &events).await.expect("the pass syncs");
    assert!(
        !events.drain().iter().any(|event| matches!(event, WalletEvent::TxDetected(_))),
        "committed settlements stay quiet"
    );
    let saved = cursors
        .load_reservation(CursorScope::Address(7), ReservationSlot::EvmNonces)
        .await
        .expect("the store answers")
        .expect("settlements");
    let saved: serde_json::Value =
        saved.with_bytes(|bytes| serde_json::from_slice(bytes)).expect("stored json");
    assert_eq!(
        saved.get("settled"),
        Some(&serde_json::json!([])),
        "loaded coverage cleans the outbox"
    );
}

#[tokio::test]
async fn receipts_after_the_last_committed_checkpoint_are_reported_again_in_the_same_session() {
    outstanding_batch_loss(false, false).await;
}

#[tokio::test]
async fn receipts_after_the_last_committed_checkpoint_are_reported_again_after_a_restart() {
    outstanding_batch_loss(true, false).await;
}

#[tokio::test]
async fn replacements_after_the_last_committed_checkpoint_are_reported_again_in_the_same_session() {
    outstanding_batch_loss(false, true).await;
}

#[tokio::test]
async fn replacements_after_the_last_committed_checkpoint_are_reported_again_after_a_restart() {
    outstanding_batch_loss(true, true).await;
}

#[tokio::test]
async fn a_settled_receipt_explains_the_balance_after_a_restart_and_is_cleared_once_the_nonce_shows_it()
 {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.sync().await.unwrap();
    let signed = harness.send(&payment(PEER, 12)).await;
    harness.node.always(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(signed.txid.value(), TIP - 100)),
    );
    harness.sync().await.unwrap();
    harness.sync().await.unwrap();
    let harness = harness.carrying(&[]);
    harness.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.quiet(&sheet(4 * ETH - 21_000 * 20 * GWEI));
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    harness.sync().await.unwrap();
    assert!(!harness.drain().iter().any(|event| matches!(event, WalletEvent::TxDetected(row) if row.detection == TxDetection::BalanceDelta)));
    harness.sync().await.unwrap();
    let saved = harness.stored_sent_set().await.unwrap();
    assert!(saved.with_bytes(|bytes| {
        serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["settled"]
            .as_array()
            .unwrap()
            .is_empty()
    }));
}

#[derive(Debug)]
struct StalledSink;

#[async_trait]
impl EventSink for StalledSink {
    async fn emit(&self, event: WalletEvent) {
        if matches!(event, WalletEvent::TxDetected(_)) {
            pending::<()>().await;
        }
    }

    fn try_emit(&self, _event: WalletEvent) {}
}

#[tokio::test(start_paused = true)]
async fn a_pass_cut_off_while_it_reports_a_receipt_leaves_the_record_to_the_next_pass() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));

    let pass = harness.adapter.sync(harness.deadline(), &StalledSink);
    timeout(Duration::from_secs(150), pass).await.expect_err("it hangs while it reports");

    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().any(|record| record.outcome == TxOutcome::Success),
        "a receipt record no sink took is reported by the next pass: {records:?}"
    );
}

#[tokio::test]
async fn a_receipt_is_reported_once_and_then_the_transaction_is_forgotten() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));

    harness.sync().await.unwrap();
    let drained = harness.drain();
    let record = records(&drained).remove(0);
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!(record.direction, TxDirection::Outgoing);
    assert_eq!(record.amount.base_units(), ETH);
    assert_eq!(record.fee.map(Amount::base_units), Some(65_000 * 20_000_000_000));
    assert_eq!(record.height.value(), Some(18_000_001));
    assert_eq!(record.counterparty.as_deref(), Some(PEER));

    let confirmed = drained
        .iter()
        .find_map(|event| match event {
            WalletEvent::TxConfirmed(txid) => Some(txid),
            WalletEvent::BalanceChanged(_)
            | WalletEvent::TxUpdated(_)
            | WalletEvent::TxDetected(_)
            | WalletEvent::TxDropped(_)
            | WalletEvent::TxRetracted(_)
            | WalletEvent::SyncProgress(_)
            | WalletEvent::ControlChanged(_) => None,
        })
        .expect("a confirmation");
    assert_eq!(*confirmed, record.txid);
    assert_eq!(
        harness.adapter.in_flight(),
        0,
        "a transaction past the confirmation target stops being watched"
    );

    harness.node.forget_calls();
    harness.sync().await.unwrap();
    assert!(
        harness.node.calls_to(Method::GetTransactionReceipt).is_empty(),
        "nothing is watched any more"
    );
}

#[tokio::test]
async fn a_reverted_receipt_records_no_movement_and_a_real_fee() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("reverted")));

    harness.sync().await.unwrap();
    let records = harness.records();
    let record = &records[0];
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.amount.base_units(), 0, "a reverted transaction moved nothing");
    assert_eq!(
        record.fee.map(Amount::base_units),
        Some(21_000 * 20_000_000_000),
        "and still paid for the gas it burned"
    );
}

#[tokio::test]
async fn an_inclusion_a_reorg_removed_is_reported_pending_again_and_then_re_recorded() {
    let harness = Harness::sent_with(Setup::on(&DEEP_ETHEREUM).one_window()).await;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    known(&harness);

    harness.node.on(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));
    harness.sync().await.unwrap();
    assert_eq!(harness.records().len(), 1, "reported once");

    harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.sync().await.unwrap();
    let drained = harness.drain();
    assert!(
        drained.iter().any(|event| matches!(event, WalletEvent::TxDropped(_))),
        "the interface is told it is pending again: {drained:?}"
    );
    assert_eq!(harness.adapter.in_flight(), 1, "and it is still watched");

    harness.node.on(Method::GetTransactionReceipt, Answer::ok(&receipt("success_reorganized")));
    harness.sync().await.unwrap();
    let records = harness.records();
    assert_eq!(records.len(), 1, "the new inclusion is recorded");
    assert_eq!(records[0].height.value(), Some(18_000_002));
}

/// The node has the send in its mempool, so a pass neither resends it nor counts its nonce
/// as taken.
fn known(harness: &Harness) {
    harness.node.always(Method::GetTransactionByHash, Answer::ok(r#"{"blockNumber":null}"#));
}

#[tokio::test]
async fn a_send_no_receipt_answers_for_is_watched_however_long_that_takes() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::refused("already known"));
    known(&harness);

    for tip in [TIP, TIP + 600, TIP + 10_000_000] {
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "no time limit ends a send, at {tip}");
    }
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.outcome != TxOutcome::Replaced),
        "nothing took its nonce: {records:?}"
    );
}

#[tokio::test]
async fn a_pending_send_costs_a_pass_one_batch_and_one_fee_read() {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.sync().await.unwrap();
    let quiet = harness.node.batch_count();
    harness.sync().await.unwrap();
    let quiet = harness.node.batch_count() - quiet;

    let signed = harness.send(&payment(PEER, 12)).await;
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    known(&harness);
    let before = harness.node.batch_count();
    harness.node.forget_calls();
    harness.sync().await.unwrap();
    assert_eq!(harness.node.batch_count() - before, quiet + 1);
    assert_eq!(harness.node.calls_to(Method::FeeHistory).len(), 1);
    assert_eq!(harness.adapter.in_flight(), 1);

    // Nodes that keep no old state, or refuse to say who sent what, still give its receipt.
    harness.node.always(Method::GetTransactionByHash, Answer::refused("the method is not served"));
    let landed = receipt_for(signed.txid.value(), TIP - 1);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    harness.sync().await.unwrap();
    assert!(harness.records().iter().any(|record| record.txid == signed.txid));
}

#[tokio::test]
async fn a_landed_send_is_stored_once_until_something_about_it_changes() {
    let harness = Harness::sent_with(Setup::on(&DEEP_ETHEREUM).one_window()).await;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));
    harness.sync().await.unwrap();
    let stored = harness.cursors.reserve_count();
    for _ in 0..3 {
        harness.sync().await.unwrap();
    }
    assert_eq!(harness.cursors.reserve_count(), stored, "the same bytes again");
    assert_eq!(harness.adapter.in_flight(), 1);
}

/// A rollup's replica keeps a copy of what it passed on, even when its sequencer lost it.
#[tokio::test]
async fn bug_a_send_a_node_only_lists_as_pending_goes_out_again_after_a_while() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::refused("already known"));
    known(&harness);
    let resent_after = |minutes: u64| {
        let resent = harness.node.calls_to(Method::SendRawTransaction).len();
        (minutes, resent)
    };
    let mut resent = Vec::new();
    for minutes in 0..=31 {
        let tip = TIP + minutes * 60_000 / ETHEREUM.block_millis;
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.sync().await.unwrap();
        resent.push(resent_after(minutes));
    }
    resent.dedup_by_key(|(_, resent)| *resent);
    assert_eq!(resent, [(0, 0), (15, 1), (30, 2)], "once every quarter of an hour");
}

#[tokio::test]
async fn a_send_no_node_knows_goes_out_again_as_the_bytes_it_was_signed_as() {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    let signed = harness.send(&payment(PEER, 12)).await;
    harness.node.forget_calls();
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::refused("already known"));

    harness.sync().await.unwrap();
    let sent = harness.node.calls_to(Method::SendRawTransaction);
    let [again] = sent.as_slice() else { panic!("one rebroadcast: {sent:?}") };
    assert_eq!(again.params, format!("[\"0x{}\"]", hex::encode(signed.raw.as_bytes())));
    assert_eq!(harness.adapter.in_flight(), 1, "it is still watched");

    let asked = harness.node.calls_to(Method::GetTransactionByHash);
    assert!(
        asked.iter().all(|call| call.params.contains(signed.txid.value())),
        "the node was asked about the send itself: {asked:?}"
    );
}

#[tokio::test]
async fn the_bytes_a_pass_sends_again_survive_a_restart() {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    let signed = harness.send(&payment(PEER, 12)).await;
    let stored = harness.stored_sent_set().await.expect("a stored set");

    let restarted = Harness::new(Setup::default().one_window());
    restarted.seed_sent_set(stored).await;
    restarted.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    restarted.node.quiet(&sheet(5 * ETH));
    restarted.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    restarted.node.always(Method::GetTransactionCount, Answer::ok(&quantity(12)));
    restarted.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    restarted
        .node
        .always(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));

    restarted.sync().await.unwrap();
    let sent = restarted.node.calls_to(Method::SendRawTransaction);
    assert_eq!(sent[0].params, format!("[\"0x{}\"]", hex::encode(signed.raw.as_bytes())));
}

#[tokio::test]
async fn a_send_whose_nonce_another_transaction_took_is_replaced_once_that_is_deep() {
    let harness = Harness::sent().await;
    let txid = harness.stored_txids().await.remove(0);
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    known(&harness);

    // The nonce at depth still says twelve, because the other transaction isn't deep yet.
    harness.node.on(Method::GetTransactionCount, Answer::ok(&quantity(12)));
    harness.node.on(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "a nonce taken shallow may still be reorganized");
    assert!(harness.records().is_empty());

    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.forget_calls();
    settle(&harness).await;
    assert_eq!(harness.adapter.in_flight(), 0, "the nonce is taken for good");
    let records = harness.records();
    let replaced =
        records.iter().find(|record| record.txid.value() == txid).expect("a replaced record");
    assert_eq!(replaced.outcome, TxOutcome::Replaced);
    assert_eq!(replaced.amount, Amount::ZERO, "it never ran, so it moved nothing");
    assert_eq!(replaced.fee, Some(Amount::ZERO), "and paid nothing");
    assert_eq!(replaced.direction, TxDirection::Outgoing);
    assert_eq!(replaced.counterparty.as_deref(), Some(PEER));

    let deep = harness.node.calls_to(Method::GetTransactionCount);
    assert!(
        deep.iter().any(|call| call.params.contains(&format!("{:#x}", TIP + 1 - 12))),
        "the nonce is read at the confirmation target's depth: {deep:?}"
    );
}

/// A gateway such as Pocket Network's gives each call of a batch to a node of its own, and one that
/// trails has yet to see the payment that took the nonce.
#[tokio::test]
async fn bug_a_mined_payment_is_never_called_replaced_by_nodes_that_trail_the_one_counting_it() {
    for unseen in ["null", r#"{"blockNumber":null}"#] {
        let harness = Harness::sent().await;
        let txid = harness.stored_txids().await.remove(0);
        harness.node.quiet(&sheet(4 * ETH - 21_000 * 20 * GWEI));
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.always(Method::GetTransactionByHash, Answer::ok(unseen));
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "{unseen}: the payment is still followed");

        let landed = Answer::ok(&receipt_for(&txid, TIP - 100));
        harness.node.always(Method::GetTransactionReceipt, landed);
        harness.sync().await.unwrap();
        let records = harness.records();
        assert!(records.iter().any(|record| record.outcome == TxOutcome::Success), "{records:?}");
        assert!(
            records.iter().all(|record| record.outcome != TxOutcome::Replaced
                && record.detection == TxDetection::Full),
            "{unseen}: a user told that it moved nothing pays again: {records:?}"
        );
    }
}

/// Another wallet with the same key replaced it.
#[tokio::test]
async fn bug_a_send_replaced_while_the_wallet_was_closed_ends() {
    let harness = Harness::sent().await;
    let txid = harness.stored_txids().await.remove(0);
    harness.clock.advance(Duration::from_hours(5));
    let tip = TIP + 5 * 3_600_000 / ETHEREUM.block_millis;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    settle(&harness).await;
    let records = harness.records();
    assert!(
        records
            .iter()
            .any(|record| record.txid.value() == txid && record.outcome == TxOutcome::Replaced),
        "no node has it and its nonce is spent, but it stays pending: {records:?}"
    );
    assert_eq!(harness.adapter.in_flight(), 0);
}

async fn sent_and_replaced() -> Harness {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::refused("already known"));
    harness
}

/// A tip from an endpoint that trails puts the nonce read below the block that took it.
#[tokio::test]
async fn only_a_nonce_free_at_the_same_height_starts_the_wait_for_a_replaced_send_again() {
    for (tip, in_flight) in [(TIP - 5, 0), (TIP, 1), (TIP + 5, 1)] {
        let harness = sent_and_replaced().await;
        harness.sync().await.unwrap();

        harness.clock.advance(Duration::from_mins(4));
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(12)));
        harness.sync().await.unwrap();

        harness.clock.advance(Duration::from_mins(1));
        harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), in_flight, "the nonce was free at {tip}");
    }
}

#[tokio::test]
async fn a_failed_recheck_neither_ends_nor_restarts_the_wait_for_a_replaced_send() {
    let harness = sent_and_replaced().await;
    harness.sync().await.unwrap();
    harness.clock.advance(Duration::from_mins(5));
    harness.node.always(Method::GetTransactionByHash, Answer::Unreachable);
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "nothing was learned in this pass");

    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_send_seen_in_a_block_waits_in_full_before_it_counts_as_replaced() {
    for has_receipt in [true, false] {
        let harness = sent_and_replaced().await;
        let txid = harness.stored_txids().await.remove(0);
        harness.sync().await.unwrap();

        harness.clock.advance(Duration::from_mins(5));
        if has_receipt {
            let landed = Answer::ok(&receipt_for(&txid, TIP));
            harness.node.always(Method::GetTransactionReceipt, landed);
        }
        let mined = format!(r#"{{"blockNumber":"{TIP:#x}"}}"#);
        harness.node.always(Method::GetTransactionByHash, Answer::ok(&mined));
        harness.sync().await.unwrap();

        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "a node had it in a block a moment ago");
        settle(&harness).await;
        assert_eq!(harness.adapter.in_flight(), 0);
    }
}

#[tokio::test]
async fn a_replaced_send_still_ends_when_it_grows_old_during_the_wait() {
    let harness = sent_and_replaced().await;
    harness.clock.advance(Duration::from_hours(24) - Duration::from_mins(2));
    let tip = TIP + 24 * 3_600_000 / ETHEREUM.block_millis;
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
    settle(&harness).await;
    assert_eq!(harness.adapter.in_flight(), 0, "a node would have found it when the wait began");
}

/// `blocks` pass while the wallet is closed, and its clock moves by `by`.
async fn reopened_after(harness: Harness, blocks: u64, by: Duration) -> Harness {
    harness.clock.advance(by);
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + blocks))));
    let harness = harness.carrying(&[]);
    harness.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.expect("the signer is watched");
    harness.sync().await.expect("the pass syncs");
    harness
}

const DAY: Duration = Duration::from_hours(24);

const BLOCKS_A_DAY: u64 = 86_400_000 / ETHEREUM.block_millis;

#[tokio::test]
async fn bug_a_replaced_send_ends_for_someone_who_opens_the_wallet_only_briefly() {
    let harness = sent_and_replaced().await;
    harness.clock.advance(Duration::from_hours(1));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "a node may only be behind");

    let harness = reopened_after(harness, BLOCKS_A_DAY, DAY).await;
    let records = harness.records();
    assert!(records.iter().any(|record| record.outcome == TxOutcome::Replaced), "{records:?}");
    assert_eq!(harness.adapter.in_flight(), 0, "its nonce was already spent a day ago");
}

#[tokio::test]
async fn a_clock_that_jumps_does_not_shorten_the_wait_for_a_replaced_send() {
    let harness = sent_and_replaced().await;
    harness.sync().await.unwrap();
    let harness = reopened_after(harness, 24, DAY).await;
    assert_eq!(harness.adapter.in_flight(), 1, "the chain moved on by less than five minutes");
    let harness = reopened_after(harness, 25, Duration::ZERO).await;
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_stored_wait_for_a_replaced_send_ends_when_it_is_disproved() {
    for is_mined in [true, false] {
        let harness = sent_and_replaced().await;
        let txid = harness.stored_txids().await.remove(0);
        harness.sync().await.unwrap();
        if is_mined {
            let landed = Answer::ok(&receipt_for(&txid, TIP + 20));
            harness.node.always(Method::GetTransactionReceipt, landed);
        } else {
            harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(12)));
        }
        let harness = reopened_after(harness, 25, Duration::from_mins(5)).await;

        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
        let harness = reopened_after(harness, 50, Duration::from_mins(5)).await;
        assert_eq!(harness.adapter.in_flight(), 1, "mined: {is_mined}, so the wait starts again");
        let harness = reopened_after(harness, 75, Duration::from_mins(5)).await;
        assert_eq!(harness.adapter.in_flight(), 0, "mined: {is_mined}");
    }
}

/// The first pass can have asked a node that was behind, and by the next one the nodes forgot.
#[tokio::test]
async fn a_send_no_node_would_find_any_more_is_not_called_replaced_by_a_stored_wait() {
    let harness = sent_and_replaced().await;
    harness.sync().await.unwrap();
    let harness = reopened_after(harness, 14 * BLOCKS_A_DAY, 14 * DAY).await;
    settle(&harness).await;
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.outcome != TxOutcome::Replaced),
        "a user told that it moved nothing pays again: {records:?}"
    );
    assert_eq!(harness.adapter.in_flight(), 1);
}

/// Two passes far enough apart to settle a send whose nonce another transaction took.
async fn settle(harness: &Harness) {
    harness.sync().await.expect("the pass syncs");
    harness.clock.advance(Duration::from_mins(5));
    harness.sync().await.expect("the pass syncs");
}

/// The receipt poll and the recheck can reach different nodes.
#[tokio::test]
async fn a_send_the_rechecking_node_has_a_receipt_for_is_never_replaced() {
    let harness = Harness::sent().await;
    let txid = harness.stored_txids().await.remove(0);
    harness.node.quiet(&sheet(5 * ETH));
    known(&harness);
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.on(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, TIP - 100)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));

    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "the poll's node was behind the recheck's");
    assert!(
        harness.records().iter().all(|record| record.outcome != TxOutcome::Replaced),
        "a send its node holds a receipt for took its own nonce"
    );
}

#[tokio::test]
async fn a_recheck_no_node_answers_leaves_the_send_as_it_was() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionByHash, Answer::Unreachable);

    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1);
    assert!(harness.node.calls_to(Method::SendRawTransaction).is_empty());
}

/// Receipts come before the balances, and an endpoint can serve the one and refuse the other.
#[tokio::test]
async fn bug_a_receipt_no_endpoint_gives_does_not_keep_the_balances_from_being_reported() {
    for has_landed in [false, true] {
        let harness = Harness::sent_with(Setup::on(&DEEP_ETHEREUM).one_window()).await;
        let txid = harness.stored_txids().await.remove(0);
        harness.node.quiet(&sheet(5 * ETH));
        known(&harness);
        let landed = receipt_for(&txid, TIP);
        let receipt = if has_landed { &landed } else { "null" };
        harness.node.always(Method::GetTransactionReceipt, Answer::ok(receipt));
        harness.sync().await.unwrap();
        harness.drain();

        harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
        harness.node.quiet(&sheet(4 * ETH - 21_000 * 20 * GWEI));
        let pass = harness.sync().await;
        assert!(pass.is_ok(), "landed {has_landed}: {pass:?}");
        let events = harness.drain();
        assert!(
            events.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(_))),
            "landed {has_landed}: {events:?}"
        );
        assert!(
            records(&events).is_empty()
                && !events.iter().any(|event| matches!(event, WalletEvent::TxDropped(_))),
            "landed {has_landed}: nothing was learned of the send: {events:?}"
        );
        assert_eq!(harness.adapter.in_flight(), 1);
    }
}

#[tokio::test]
async fn a_balance_another_wallet_spent_at_a_held_nonce_is_judged_once_the_send_is_replaced() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    known(&harness);
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.quiet(&sheet(4 * ETH));
    harness.node.on(Method::GetTransactionCount, Answer::ok(&quantity(12)));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.detection != TxDetection::BalanceDelta),
        "the send at that nonce may still be the one that spent it: {records:?}"
    );

    settle(&harness).await;
    let records = harness.records();
    let delta = records.iter().find(|record| record.detection == TxDetection::BalanceDelta);
    assert!(
        delta
            .is_some_and(|record| record.direction == TxDirection::Outgoing
                && record.amount.base_units() == ETH),
        "the other wallet's payment is recorded once nothing of this wallet explains it: \
         {records:?}"
    );
}

#[tokio::test]
async fn the_sent_set_survives_a_restart_of_the_adapter() {
    let harness = Harness::sent().await;
    let stored = harness.stored_sent_set().await.expect("a stored set");
    assert!(!stored.is_empty());

    let restarted = Harness::new(Setup::on(&DEEP_ETHEREUM).one_window());
    restarted.seed_sent_set(stored.clone()).await;
    restarted.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    assert_eq!(restarted.adapter.in_flight(), 1, "the send survived the restart");

    restarted.node.quiet(&sheet(4 * ETH));
    restarted.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));
    restarted.sync().await.unwrap();
    assert_eq!(restarted.records().len(), 1, "and its receipt was still asked for");
}

#[tokio::test]
async fn watching_the_same_address_again_does_not_duplicate_its_sends() {
    let harness = Harness::sent().await;
    for _ in 0..3 {
        harness.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    }
    assert_eq!(harness.adapter.in_flight(), 1);
}

#[tokio::test]
async fn an_address_that_left_the_watch_set_is_forgotten() {
    let harness = Harness::sent().await;
    assert_eq!(harness.adapter.in_flight(), 1);
    harness.watch(&[watched(9, ChainId::Ethereum, PEER)]).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn an_unreadable_stored_sent_set_blocks_every_operation_and_is_never_overwritten() {
    let original = Harness::signer(Setup::default().one_window(), 12).await;
    let signed = original.send(&payment(PEER, 12)).await;
    let saved = original.stored_sent_set().await.unwrap();
    let mut invalid_fee: serde_json::Value =
        saved.with_bytes(|bytes| serde_json::from_slice(bytes)).unwrap();
    invalid_fee["entries"][0]["maxFeePerGas"] = serde_json::json!("0");
    invalid_fee["entries"][0]["maxPriorityFeePerGas"] = serde_json::json!("1");
    let invalid_fee = serde_json::to_vec(&invalid_fee).unwrap();
    for bytes in [
        b"not json".as_slice(),
        br#"{"version":99,"entries":[]}"#,
        br#"{"version":1,"entries":[{}]}"#,
        invalid_fee.as_slice(),
    ] {
        let restarted = Harness::new(Setup::default().one_window());
        restarted.seed_sent_set(saved.clone()).await;
        restarted.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
        restarted
            .cursors
            .reserve(
                CursorScope::Address(9),
                ReservationSlot::EvmNonces,
                CursorBytes::copied(bytes),
            )
            .await
            .unwrap();
        let addresses =
            [watched(7, ChainId::Ethereum, SIGNER), watched(9, ChainId::Ethereum, PEER)];
        let (first, second) =
            tokio::join!(restarted.watch(&addresses), restarted.watch(&addresses));
        assert!(first.is_err());
        assert!(second.is_err());
        assert!(restarted.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.is_err());
        restarted.adapter.build_tx(&payment(PEER, 13)).await.unwrap_err();
        restarted.adapter.broadcast(&signed).await.unwrap_err();
        restarted.sync().await.unwrap_err();
        assert!(restarted.node.calls_to(Method::SendRawTransaction).is_empty());
        assert_eq!(restarted.cursors.reserve_count(), 2);
    }
}

#[tokio::test]
async fn bug_a_mined_send_whose_receipt_was_pruned_is_never_called_replaced() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    let mined = format!(r#"{{"blockNumber":"{:#x}"}}"#, TIP - 20_000);
    harness.node.always(Method::GetTransactionByHash, Answer::ok(&mined));

    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.outcome != TxOutcome::Replaced),
        "the node has the send in a block, so it paid its recipient: {records:?}"
    );
}

#[tokio::test]
async fn bug_a_receipt_for_another_transaction_does_not_lock_the_wallet_out_after_a_restart() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(4 * ETH));
    let foreign = receipt_for(&format!("0x{}", "ab".repeat(32)), TIP - 100);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&foreign));
    harness.node.always(Method::GetTransactionByHash, Answer::Unreachable);
    harness.sync().await.unwrap();

    let restarted = harness.carrying(&[]);
    let watched = restarted.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await;
    assert!(watched.is_ok(), "one endpoint's wrong answer blocks every operation: {watched:?}");
}

/// Version 0.5.0 let custom data go to a token's contract and named the typed recipient.
#[tokio::test]
async fn an_approval_an_older_version_sent_as_a_token_payment_moves_no_tokens() {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    let approve = format!("0x095ea7b3{:0>64}{:064x}", PEER.trim_start_matches("0x"), 1);
    let mut approval = pinned(USDT, ETHEREUM.native(), 0, 30 * GWEI, GWEI, 65_000);
    approval.data = Some(approve);
    let signed = harness.send(&approval).await;
    let stored = harness.stored_sent_set().await.expect("a stored set");
    let mut stored: serde_json::Value =
        stored.with_bytes(|bytes| serde_json::from_slice(bytes)).expect("a json sent set");
    let entry = &mut stored["entries"][0];
    assert_eq!(entry["amount"], "0", "a call named no amount");
    entry["asset"] = serde_json::to_value(usdt()).expect("an asset is json");
    entry["to"] = PEER.into();

    let harness = harness.carrying(&[]);
    harness.seed_sent_set(CursorBytes::new(stored.to_string().into_bytes())).await;
    harness.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    let bump = harness.adapter.fee_bump().expect("ethereum can replace a transaction");
    let refused = bump.quote_bump(&signed.txid, &FeeSelection::NORMAL).await;
    assert!(
        matches!(refused, Err(ChainError::InvalidInput { ref detail, .. })
            if detail.contains("still cancel")),
        "a rebuild would pay the recipient named beside the call: {refused:?}"
    );
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    let cancel = harness.adapter.tx_cancel().expect("ethereum can cancel");
    cancel.quote_cancel(&signed.txid, &FeeSelection::NORMAL).await.expect("a cancel is safe");

    harness.node.quiet(&sheet(5 * ETH));
    let landed = receipt_for(signed.txid.value(), TIP - 100);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    harness.sync().await.unwrap();
    let records = harness.records();
    let landed = records.iter().find(|record| record.txid == signed.txid).expect("a record");
    assert_eq!(landed.call, Some(TxCall::Approval), "{records:?}");
    let moved: u128 = records
        .iter()
        .filter(|record| record.asset == usdt())
        .map(|record| record.amount.base_units())
        .sum();
    assert_eq!(moved, 0, "an approval moves no tokens");
}

#[tokio::test]
async fn bug_a_mined_send_older_than_the_node_remembers_is_never_called_replaced() {
    const CLOSED_SECS: u64 = 14 * 86_400;
    let harness = Harness::signer(Setup::on(BSC).one_window(), 12).await;
    harness.send(&pinned(PEER, BSC.native(), ETH, 5 * GWEI, GWEI, 21_000)).await;

    harness.clock.advance(Duration::from_secs(CLOSED_SECS));
    let tip = TIP + CLOSED_SECS * 1_000 / BSC.block_millis;
    harness.node.quiet(&sheets_on(BSC, 1, 4 * ETH));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.outcome != TxOutcome::Replaced),
        "the send may have landed in a block the node no longer looks up, and a user told that it \
         moved nothing pays again: {records:?}"
    );
}

#[tokio::test]
async fn a_send_replaced_hours_after_it_went_out_is_settled_when_passes_saw_its_nonce_free() {
    const HOURS: u64 = 5;
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::refused("already known"));
    for hour in 1..=HOURS {
        let tip = TIP + hour * 3_600_000 / ETHEREUM.block_millis;
        harness.clock.advance(Duration::from_hours(1));
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "its nonce is free after {hour} hours");
    }

    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    settle(&harness).await;
    assert_eq!(harness.adapter.in_flight(), 0, "a node would still find it, had it been mined");
}

#[tokio::test]
async fn a_send_no_node_remembers_does_not_keep_later_income_out_of_the_history() {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    known(&harness);
    harness.sync().await.unwrap();

    // The first node asked is stuck on the old tip, where the nonce is still free.
    harness.clock.advance(Duration::from_hours(14 * 24));
    harness.sync().await.unwrap();
    let tip = TIP + 14 * 86_400_000 / ETHEREUM.block_millis;
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "it may have been mined, so it is still followed");
    harness.drain();

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().any(|record| record.detection == TxDetection::BalanceDelta
            && record.direction == TxDirection::Incoming
            && record.amount.base_units() == 2 * ETH),
        "{records:?}"
    );
}

#[tokio::test]
async fn a_send_seen_in_a_block_keeps_it_once_no_node_remembers() {
    let harness = Harness::sent().await;
    let txid = harness.stored_txids().await.remove(0);
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, TIP)));
    harness.sync().await.unwrap();
    harness.drain();

    harness.clock.advance(Duration::from_hours(14 * 24));
    let tip = TIP + 14 * 86_400_000 / ETHEREUM.block_millis;
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.sync().await.unwrap();
    let events = harness.drain();
    assert!(
        !events.iter().any(|event| {
            matches!(event, WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_))
        }),
        "nothing says its block is gone: {events:?}"
    );
}

/// EIP-20 makes callers handle a `transfer` that returns `false`. BAT's does so and logs nothing.
#[tokio::test]
async fn bug_a_token_transfer_that_logged_nothing_is_not_recorded_as_sent() {
    const BAT: &str = "0x0D8775F648430679A709E98d2b0Cb6250d2887EF";
    let bat = CustomToken::new(ChainId::Ethereum, BAT, 18).unwrap();
    let harness = Harness::signer(Setup::default(), 12).await.carrying(&[bat]);
    harness.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    harness.node.always(Method::Call, added_token(3 * ETH, 18));
    let asset = AssetId::Token(bat.into());
    let signed = harness.send(&pinned(PEER, asset, ETH, 30 * GWEI, GWEI, 65_000)).await;

    let mut balances = sheet(5 * ETH).to_vec();
    balances.push(Some(3 * ETH));
    harness.node.quiet(&balances);
    let landed = receipt_for(signed.txid.value(), TIP - 100).replacen('{', r#"{"logs":[],"#, 1);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    harness.sync().await.unwrap();
    let records = harness.records();
    let sent = records
        .iter()
        .find(|record| record.txid == signed.txid && record.asset == asset)
        .expect("the send is recorded");
    assert_eq!(sent.outcome, TxOutcome::Failed, "the receipt logs no transfer");
    assert_eq!(sent.amount, Amount::ZERO, "so the recipient got nothing");
}

/// Two competing blocks can hold two transactions of one nonce, such as a payment and its speed-up.
#[tokio::test]
async fn bug_a_payment_between_own_addresses_that_lost_its_nonce_is_taken_back_at_both() {
    let harness = Harness::sent().await;
    let txid = harness.stored_txids().await.remove(0);
    harness
        .watch(&[watched(7, ChainId::Ethereum, SIGNER), watched(8, ChainId::Ethereum, PEER)])
        .await
        .unwrap();
    harness.node.quiet(&sheets_on(ETHEREUM, 2, 5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, TIP)));
    harness.sync().await.unwrap();
    assert!(
        harness.records().iter().any(|record| record.address_id == 8),
        "the payment is recorded at the address it paid too"
    );

    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    settle(&harness).await;
    let events = harness.drain();
    let is_taken_back_at = |address_id: i64| {
        events.iter().any(|event| {
            matches!(event, WalletEvent::TxDetected(record)
                if record.address_id == address_id
                    && record.txid.value() == txid
                    && matches!(record.outcome, TxOutcome::Replaced | TxOutcome::Failed))
                || matches!(event, WalletEvent::TxRetracted(retraction)
                    if retraction.address_id == address_id && retraction.txid.value() == txid)
        })
    };
    assert!(is_taken_back_at(7), "the sender's row ends: {events:?}");
    assert!(
        is_taken_back_at(8),
        "the recipient's row still says the coin arrived, which keeps the whole payment pending \
         in Activity: {events:?}"
    );
}

const OWN_PAYMENT_AT: u64 = TIP + 1;
const OWN_PAYMENT_FEE_WEI: u128 = 21_000 * 20 * GWEI;

fn own_addresses() -> [WatchedAddress; 2] {
    [watched(7, ChainId::Ethereum, SIGNER), watched(8, ChainId::Ethereum, PEER)]
}

fn show_own_payment(harness: &Harness, tip: u64) {
    let sheets = [sheet(4 * ETH - OWN_PAYMENT_FEE_WEI), sheet(2 * ETH)].concat();
    harness.node.quiet(&sheets);
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
}

/// Address 7 pays address 8, which held one coin. Everything up to the broadcast is stored.
async fn own_payment_sent() -> (Harness, Arc<ControlledCursorStore>, EvmAdapter, TxId) {
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = settlement_adapter(&harness, &cursors);
    adapter.set_watch_set(&own_addresses()).await.expect("both addresses are watched");
    harness.node.quiet(&[sheet(5 * ETH), sheet(ETH)].concat());
    adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
    cursors.commit().await;

    let unsigned = adapter.build_tx(&payment(PEER, 12)).await.expect("the payment builds");
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).expect("the owner signs");
    let sent = Answer::ok(&format!("\"{}\"", signed.txid.value()));
    harness.node.on(Method::SendRawTransaction, sent);
    adapter.broadcast(&signed).await.expect("the payment goes out");
    (harness, cursors, adapter, signed.txid)
}

async fn restarted(harness: &Harness, cursors: &Arc<ControlledCursorStore>) -> EvmAdapter {
    let adapter = settlement_adapter(harness, cursors);
    adapter.set_watch_set(&own_addresses()).await.expect("both addresses are watched");
    adapter
}

fn income_in(records: &[TxRecord]) -> Option<&TxRecord> {
    records.iter().find(|record| record.address_id == 8 && record.detection == TxDetection::Full)
}

/// The sent set is stored at once, but the rows and cursors of a pass wait for the next write.
#[tokio::test]
async fn bug_a_payment_between_own_addresses_whose_rows_were_lost_is_reported_at_both_again() {
    let settled = ETHEREUM.confirmations_target;
    for (depth, should_restart) in [(1, true), (1, false), (settled, true), (settled, false)] {
        let (harness, cursors, mut adapter, txid) = own_payment_sent().await;
        let tip = OWN_PAYMENT_AT + u64::from(depth) - 1;
        show_own_payment(&harness, tip);
        let landed = receipt_for(txid.value(), OWN_PAYMENT_AT);
        harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        assert!(income_in(&harness.records()).is_some(), "the first pass reports the income");
        cursors.discard();
        if should_restart {
            adapter = restarted(&harness, &cursors).await;
        }

        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        let records = harness.records();
        let income = income_in(&records);
        assert!(
            income.is_some_and(|record| record.txid == txid
                && record.direction == TxDirection::Incoming
                && record.amount.base_units() == ETH),
            "at depth {depth} the income is reported again: {records:?}"
        );
        assert!(
            records.iter().all(|record| record.detection == TxDetection::Full),
            "at depth {depth} it explains the coin the recipient has: {records:?}"
        );

        cursors.commit().await;
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        let records = harness.records();
        assert!(records.is_empty(), "stored rows are not reported again: {records:?}");
    }
}

/// The recipient's balance shows the coin before the drop, or only in the pass that drops it.
#[tokio::test]
async fn bug_income_from_an_own_address_that_lands_again_after_a_drop_is_reported_until_stored() {
    let cases = [(false, false), (false, true), (true, false)];
    for (is_recipient_behind, is_drop_cut_short) in cases {
        let (harness, cursors, adapter, txid) = own_payment_sent().await;
        let landed = Answer::ok(&receipt_for(txid.value(), OWN_PAYMENT_AT));
        show_own_payment(&harness, OWN_PAYMENT_AT);
        if is_recipient_behind {
            let trailing = [sheet(4 * ETH - OWN_PAYMENT_FEE_WEI), sheet(ETH)].concat();
            harness.node.always(Method::Call, Answer::ok(&aggregate(&trailing)));
        }
        harness.node.always(Method::GetTransactionReceipt, landed.clone());
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        cursors.commit().await;
        harness.drain();

        show_own_payment(&harness, OWN_PAYMENT_AT);
        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        known(&harness);
        harness.node.on(Method::GetTransactionCount, Answer::ok(&quantity(12)));
        if is_drop_cut_short {
            harness.node.always(Method::Call, Answer::Unreachable);
        }
        let dropping = adapter.sync(harness.deadline(), &harness.events).await;
        assert_eq!(dropping.is_err(), is_drop_cut_short, "{dropping:?}");
        cursors.commit().await;
        let events = harness.drain();
        let is_dropped = |event: &WalletEvent| matches!(event, WalletEvent::TxDropped(_));
        assert!(events.iter().any(is_dropped), "both rows lose their block: {events:?}");
        let delta = records(&events)
            .into_iter()
            .find(|record| record.detection == TxDetection::BalanceDelta)
            .map(|record| record.txid);

        show_own_payment(&harness, OWN_PAYMENT_AT);
        harness.node.always(Method::GetTransactionReceipt, landed);
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        harness.drain();
        cursors.discard();

        let adapter = restarted(&harness, &cursors).await;
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        let records = harness.records();
        let income = income_in(&records).unwrap_or_else(|| {
            panic!("behind {is_recipient_behind}, cut short {is_drop_cut_short}: {records:?}")
        });
        assert_eq!(income.height.value(), Some(OWN_PAYMENT_AT));
        assert_eq!(income.replaces, delta, "the coin is shown once: {income:?}");
    }
}

#[tokio::test]
async fn bug_income_from_an_own_address_that_was_lost_still_names_its_placeholder() {
    let (harness, cursors, adapter, txid) = own_payment_sent().await;
    show_own_payment(&harness, OWN_PAYMENT_AT);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::Unreachable);
    adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
    cursors.commit().await;
    let deltas = harness.records();
    assert_eq!(deltas.len(), 1, "the balance shows the income before a receipt does: {deltas:?}");

    let landed = receipt_for(txid.value(), OWN_PAYMENT_AT);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
    harness.drain();
    cursors.discard();

    let adapter = restarted(&harness, &cursors).await;
    adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
    let records = harness.records();
    let income = income_in(&records).expect("the income is reported again");
    assert_eq!(income.replaces.as_ref(), Some(&deltas[0].txid), "{income:?}");
}

/// The node that gives the balances can lag the one that gave the receipt.
#[tokio::test]
async fn bug_a_settled_payment_between_own_addresses_is_kept_until_the_recipients_balance_shows_it()
{
    let (harness, cursors, adapter, txid) = own_payment_sent().await;
    show_own_payment(&harness, OWN_PAYMENT_AT + 100);
    let landed = receipt_for(txid.value(), OWN_PAYMENT_AT);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    let trailing = [sheet(4 * ETH - OWN_PAYMENT_FEE_WEI), sheet(ETH)].concat();
    harness.node.always(Method::Call, Answer::ok(&aggregate(&trailing)));
    for _ in 0..2 {
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        cursors.commit().await;
    }
    harness.drain();

    let adapter = restarted(&harness, &cursors).await;
    show_own_payment(&harness, OWN_PAYMENT_AT + 101);
    adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.detection == TxDetection::Full),
        "the payment explains the coin that arrived: {records:?}"
    );
}

#[tokio::test]
async fn a_settled_payment_between_own_addresses_is_forgotten_once_both_have_stored_it() {
    let (harness, cursors, adapter, txid) = own_payment_sent().await;
    show_own_payment(&harness, OWN_PAYMENT_AT + 100);
    let landed = receipt_for(txid.value(), OWN_PAYMENT_AT);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    for _ in 0..3 {
        adapter.sync(harness.deadline(), &harness.events).await.expect("the pass syncs");
        cursors.commit().await;
    }

    let scope = CursorScope::Address(7);
    let sent = cursors.load_reservation(scope, ReservationSlot::EvmNonces).await;
    let sent = sent.expect("the store answers").expect("a stored set");
    let recipient = CursorScope::Address(8);
    let scan = cursors.load_scan(recipient, ScanStream::EvmLogScan).await;
    let scan = scan.expect("the store answers").expect("a stored cursor");
    for stored in [sent, scan] {
        let text = stored.with_bytes(|bytes| String::from_utf8(bytes.to_vec())).expect("json");
        assert!(!text.contains(&txid.value().to_ascii_lowercase()), "{text}");
    }
}

/// The app can stop between the broadcast and the row the engine writes after it.
#[tokio::test]
async fn bug_a_payment_that_was_never_recorded_is_listed_after_a_restart() {
    let harness = Harness::signer(Setup::default().one_window(), 7).await;
    harness.node.quiet(&sheet(5 * ETH));
    let signed = harness.send(&payment(PEER, 7)).await;
    let stored = harness.stored_sent_set().await.unwrap();
    let restarted = Harness::new(Setup::default().one_window());
    restarted.seed_sent_set(stored).await;
    restarted.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    restarted.node.quiet(&sheet(5 * ETH));
    known(&restarted);
    restarted.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    restarted.sync().await.unwrap();
    let sent = detected(&restarted.drain());
    let [record] = sent.as_slice() else { panic!("expected one record, got {sent:?}") };
    assert_eq!((&record.txid, record.outcome), (&signed.txid, TxOutcome::Unknown));
    let sum = Amount::from_base_units(ETH);
    assert_eq!((record.asset, record.amount), (AssetId::Native(ChainId::Ethereum), sum));
    assert_eq!((record.direction, record.timestamp), (TxDirection::Outgoing, None));
    assert_eq!(record.counterparty.as_deref(), Some(PEER));
}

/// What the pass says of `asset`, or `None` if it says nothing.
async fn told(harness: &Harness, asset: AssetId) -> Option<BalanceUpdate> {
    harness.drain();
    harness.sync().await.expect("the pass syncs");
    balance_updates(&harness.drain()).into_iter().find(|update| update.asset == asset)
}

#[tokio::test]
async fn bug_a_pending_send_is_held_from_the_balance_until_it_is_mined() {
    let native = ETHEREUM.native();
    let harness = Harness::signer(Setup::default().one_window(), 12).await;
    known(&harness);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.quiet(&sheet(5 * ETH));
    let whole = BalanceUpdate::new(7, native, Amount::from_base_units(5 * ETH));
    assert_eq!(told(&harness, native).await, Some(whole.clone()));

    let unsigned = harness.adapter.build_tx(&payment(PEER, 12)).await.unwrap();
    let signed = harness.send_built(&unsigned).await;
    let fee = unsigned.preview.fee;
    let taken = fee.checked_add(Amount::from_base_units(ETH)).unwrap();
    let held = whole.holding(HeldReason::Sending, taken);
    for _ in 0..2 {
        assert_eq!(told(&harness, native).await, Some(held.clone()), "it is held once");
    }

    let left = 4 * ETH - 21_000 * 20 * GWEI;
    harness.node.quiet(&sheet(left));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(signed.txid.value(), TIP - 1)),
    );
    let mined = BalanceUpdate::new(7, native, Amount::from_base_units(left));
    assert_eq!(told(&harness, native).await, Some(mined), "the balance counts it now");

    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(12)));
    assert_eq!(told(&harness, native).await, None, "a node that lags is not believed");
}

#[tokio::test]
async fn a_pending_token_send_holds_the_token_and_the_fee_and_one_to_oneself_only_the_fee() {
    const HELD_USDT: u128 = 9_000_000;
    let (native, usdt) = (ETHEREUM.native(), AssetId::Token(TokenId::UsdtErc20.into()));
    for (to, moved) in [(PEER, 2_000_000), (SIGNER, 0)] {
        let harness = Harness::signer(Setup::default().one_window(), 12).await;
        known(&harness);
        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.always(Method::Call, Answer::ok(&word(HELD_USDT)));
        harness.send(&pinned(to, usdt, 2_000_000, 30 * GWEI, GWEI, 65_000)).await;
        let mut balances = sheet(5 * ETH);
        balances[sheet_index(ETHEREUM, TokenId::UsdtErc20)] = Some(HELD_USDT);
        harness.node.quiet(&balances);

        let told_usdt = told(&harness, usdt).await.unwrap();
        let token = BalanceUpdate::new(7, usdt, Amount::from_base_units(HELD_USDT));
        let expected = token.holding(HeldReason::Sending, Amount::from_base_units(moved));
        assert_eq!(told_usdt, expected, "{to}");
        let told_native = told(&harness, native).await.unwrap();
        let fee_wei = told_native.held[&HeldReason::Sending].base_units();
        assert!((1..=65_000 * 30 * GWEI).contains(&fee_wei), "{to}: {fee_wei}");
    }
}
