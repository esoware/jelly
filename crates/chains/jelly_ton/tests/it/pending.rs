use std::mem::replace;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, Clock as _, CursorBytes, CursorScope, CursorStore as _,
    Deadline, ReservationSlot, ScanStream, ScriptKind, SignedTx, TokenId, TxOutcome,
    test_util::{ControlledCursorStore, FakeEventSink, RefusingCursorStore, assert_refused},
};
use jelly_ton::TonAdapter;
use serde_json::{Value, json};
use tonlib_core::cell::Cell;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;

use super::common::{
    Node, RECIPIENT, USDT_SECRET, key, key_of, outbound, replay_usdt, request, row, three_passes,
    watched, watched_as,
};

const BUSY: &str = "Wait for the pending TON payment to finish before sending again.";

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_does_not_restore_a_settled_send() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let saved = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
        .await
        .unwrap()
        .unwrap();
    node.clock.advance(Duration::from_secs(301));
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.cursors.reserve(CursorScope::Address(1), ReservationSlot::TonSends, saved).await.unwrap();
    let watched = [watched()];
    let (first, second) =
        tokio::join!(adapter.set_watch_set(&watched), adapter.set_watch_set(&watched));
    first.unwrap();
    second.unwrap();
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_reads_no_stored_coverage_again() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    let watched = [watched()];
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
async fn a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing() {
    for is_scan in [false, true] {
        for is_initial in [true, false] {
            let node = Node::new();
            let cursors = Arc::new(ControlledCursorStore::default());
            let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
            let watched = watched();
            if !is_initial {
                adapter.set_watch_set(from_ref(&watched)).await.unwrap();
                adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
            }
            let failure =
                if is_scan { cursors.scan_failure() } else { cursors.reservation_failure() };
            failure.store(true, Ordering::SeqCst);
            if is_scan && !is_initial {
                adapter.set_watch_set(from_ref(&watched)).await.unwrap();
                adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
            } else {
                adapter.set_watch_set(from_ref(&watched)).await.unwrap_err();
            }
            if is_initial {
                assert!(
                    adapter.build_tx(&request()).await.is_err(),
                    "failed admission must not publish a watch"
                );
            }
            failure.store(false, Ordering::SeqCst);
            let retried = adapter.set_watch_set(&[watched]).await;
            assert!(retried.is_ok(), "temporary read failure must be retryable: {retried:?}");
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
            adapter.build_tx(&request()).await.unwrap();
        }
    }
}

#[tokio::test]
async fn ambiguous_broadcast_survives_restart_and_retries_identical_bytes() {
    let node = Node::new();
    node.state.lock().has_submission_error = true;
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    drop(adapter);
    let restored = node.adapter().await;
    assert_refused(&restored.build_tx(&request()).await.unwrap_err(), BUSY);
    let events = FakeEventSink::new();
    restored.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    let state = node.state.lock();
    assert_eq!(state.submissions.len(), 2);
    assert_eq!(state.submissions[0], state.submissions[1]);
}

#[tokio::test]
async fn a_settled_send_keeps_its_signed_txid_and_releases_the_reservation() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.position = row["transaction_id"].clone();
        state.seqno = 2;
        state.pages.push_back(json!([row]));
    }
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    let records = events.records();
    let record = &records[0];
    assert_eq!(record.txid, signed.txid);
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!(record.amount.base_units(), 10);
    let saved = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
        .await
        .unwrap()
        .unwrap();
    assert!(saved.with_bytes(|bytes| bytes == br#"{"version":1,"pending":null}"#));
    adapter.build_tx(&request()).await.unwrap();
}

/// A pass reads three pages, so this history of six takes two.
async fn send_before_a_long_walk(node: &Arc<Node>) -> (TonAdapter, SignedTx) {
    replay_usdt(node, TokenId::UsdtJetton);
    {
        let mut state = node.state.lock();
        let page = state.pages.pop_front().expect("the replay queues a page");
        state.pages =
            page.as_array().expect("a page is a list").iter().map(|row| json!([row])).collect();
        // The fake's account data names another key, and an undeployed account has none to check.
        state.account_status = String::from("uninitialized");
    }
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let tx = adapter.build_tx(&request()).await.expect("the wallet can pay");
    let signed = adapter.sign_tx(&tx, &[key_of(USDT_SECRET)]).expect("its key signs");
    adapter.broadcast(&signed).await.expect("the node takes it");
    (adapter, signed)
}

/// Puts the send at the head of its wallet's history, and returns its row.
fn land(node: &Node, signed: &SignedTx) -> Value {
    let mut state = node.state.lock();
    let owner = state.sender.clone();
    let recipient = TonAddress::from_base64_url(RECIPIENT).expect("the recipient parses");
    let unix_secs = node.clock.now_secs().expect("the clock reads");
    let at = (50_000_000_000_001, u32::try_from(unix_secs).expect("the time fits"));
    let inbound = Cell::from_boc(signed.raw.as_bytes()).expect("the send is a BOC").to_arc();
    let paid = outbound(&owner, &recipient, 10, Cell::default().to_arc(), at)
        .expect("the message serializes");
    let landed =
        row(&owner, &inbound, vec![paid], &state.position, at, false).expect("the row serializes");
    state.position = landed["transaction_id"].clone();
    landed
}

#[tokio::test]
async fn a_send_that_never_landed_expires_while_a_long_history_is_still_being_read() {
    let node = Node::new();
    let (adapter, signed) = send_before_a_long_walk(&node).await;
    node.clock.advance(Duration::from_secs(301));
    let events = FakeEventSink::new();
    let progress = adapter.sync(Deadline::NEVER, &events).await.unwrap();
    assert!(!progress.is_history_complete);
    let records = events.records();
    let expired = records.iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!(expired.outcome, TxOutcome::Failed);
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn a_send_that_lands_past_the_head_of_a_long_walk_is_resent_until_then_and_settles() {
    let node = Node::new();
    let (adapter, signed) = send_before_a_long_walk(&node).await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 2);
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    let landed = land(&node, &signed);
    node.state.lock().pages.push_back(json!([landed]));
    let events = FakeEventSink::new();
    let progress = adapter.sync(Deadline::NEVER, &events).await.unwrap();
    assert!(!progress.is_history_complete);
    let records = events.records();
    let landed = records.iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!((landed.outcome, landed.amount.base_units()), (TxOutcome::Success, 10));
    assert_eq!(node.state.lock().submissions.len(), 2);
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn a_send_expires_by_the_nodes_time_and_not_the_local_clock() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.clock.advance(Duration::from_secs(301));
    node.state.lock().is_stale = true;
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(events.records().is_empty());
    node.state.lock().is_stale = false;
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(
        events
            .records()
            .iter()
            .any(|record| record.txid == signed.txid && record.outcome == TxOutcome::Failed)
    );
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn an_expired_send_reports_that_it_was_charged_no_fee() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.clock.advance(Duration::from_secs(301));
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    let expired = events.records().into_iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!(expired.outcome, TxOutcome::Failed);
    // The store keeps the preview's fee when a later record carries none.
    assert_eq!(
        expired.fee,
        Some(Amount::ZERO),
        "expected the expired send to report that no fee was charged, but it reports {:?}, \
         so its history row keeps the estimated fee of {} nanogram",
        expired.fee,
        tx.preview.fee.base_units()
    );
}

#[tokio::test]
async fn a_stored_send_whose_amount_was_changed_is_refused_on_restart() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let saved = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
        .await
        .unwrap()
        .unwrap();
    let mut document: Value = saved.with_bytes(|bytes| serde_json::from_slice(bytes)).unwrap();
    document["pending"]["payment"]["transfer"]["amount_nanogram"] = json!(42);
    node.cursors
        .reserve(
            CursorScope::Address(1),
            ReservationSlot::TonSends,
            CursorBytes::new(serde_json::to_vec(&document).unwrap()),
        )
        .await
        .unwrap();
    let error = node.try_adapter().await.unwrap_err();
    assert!(matches!(error, ChainError::Internal { .. }), "{error:?}");
}

#[tokio::test]
async fn discard_releases_an_unsent_reservation_and_signing_refuses_an_expired_payment() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    let tx = adapter.build_tx(&request()).await.unwrap();
    node.clock.advance(Duration::from_secs(300));
    assert_refused(
        &adapter.sign_tx(&tx, &[key()]).unwrap_err(),
        "This TON payment has expired. Build it again.",
    );
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn unreadable_stored_state_blocks_every_build_broadcast_and_pass_and_is_left_as_it_was() {
    for is_scan in [false, true] {
        for bytes in
            [b"not json".as_slice(), br#"{"version":99,"pending":null}"#, br#"{"version":1}"#]
        {
            let node = Node::new();
            let adapter = node.adapter().await;
            let unsigned = adapter.build_tx(&request()).await.unwrap();
            let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
            adapter.broadcast(&signed).await.unwrap();
            let saved = node
                .cursors
                .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
                .await
                .unwrap();
            if is_scan {
                node.cursors
                    .advance(
                        CursorScope::Address(1),
                        ScanStream::TonTransactions,
                        CursorBytes::copied(bytes),
                    )
                    .await
                    .unwrap();
            } else {
                node.cursors
                    .reserve(
                        CursorScope::Address(1),
                        ReservationSlot::TonSends,
                        CursorBytes::copied(bytes),
                    )
                    .await
                    .unwrap();
            }
            let writes = node.cursors.reserve_count();
            if is_scan {
                adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
                adapter.build_tx(&request()).await.unwrap_err();
                adapter.broadcast(&signed).await.unwrap_err();
            }
            for _ in 0..2 {
                assert!(adapter.set_watch_set(&[watched()]).await.is_err());
                adapter.build_tx(&request()).await.unwrap_err();
                adapter.broadcast(&signed).await.unwrap_err();
                adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
                node.try_adapter().await.unwrap_err();
            }
            let stored = if is_scan {
                assert_eq!(
                    node.cursors
                        .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
                        .await
                        .unwrap(),
                    saved
                );
                node.cursors
                    .load_scan(CursorScope::Address(1), ScanStream::TonTransactions)
                    .await
                    .unwrap()
            } else {
                node.cursors
                    .load_reservation(CursorScope::Address(1), ReservationSlot::TonSends)
                    .await
                    .unwrap()
            };
            assert!(stored.unwrap().with_bytes(|stored| stored == bytes));
            assert_eq!(node.cursors.reserve_count(), writes);
            assert_eq!(node.state.lock().submissions.len(), 1);
        }
    }
}

#[tokio::test]
async fn a_payment_that_already_left_stays_unresolved_when_sending_it_again_fails() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.clock.advance(Duration::from_secs(301));
    let expired = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(expired, ChainError::Unresolved(_)), "{expired:?}");

    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.position = row["transaction_id"].clone();
        state.pages.push_back(json!([row]));
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    let landed = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(landed, ChainError::Unresolved(_)), "{landed:?}");
    assert_eq!(node.state.lock().submissions.len(), 1);
}

#[tokio::test]
async fn bug_a_broadcast_stopped_by_a_failed_write_releases_its_address() {
    let node = Node::new();
    let cursors = Arc::new(RefusingCursorStore::default());
    let adapter = node.adapter_over(Arc::<RefusingCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    cursors.reservation_refusal().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.unwrap_err();
    // The engine discards a payment only after a rejection.
    assert!(!matches!(error, ChainError::Rejected(_)), "{error:?}");
    cursors.reservation_refusal().store(false, Ordering::SeqCst);
    assert!(node.state.lock().submissions.is_empty());
    let rebuilt = adapter.build_tx(&request()).await;
    assert!(rebuilt.is_ok(), "the payment never left, yet it blocks the next one: {rebuilt:?}");
}

#[tokio::test]
async fn bug_a_send_settles_while_an_older_page_of_history_cannot_be_read() {
    let node = Node::new();
    let (adapter, signed) = send_before_a_long_walk(&node).await;
    {
        let mut state = node.state.lock();
        state.oldest_lt = state.position["lt"].as_str().unwrap().parse().unwrap();
        state.pages.truncate(1);
    }
    let _ = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    let landed = land(&node, &signed);
    node.state.lock().pages = vec![json!([landed]); 9].into();
    let events = FakeEventSink::new();
    let outcomes = three_passes(&adapter, &events).await;
    let next = adapter.build_tx(&request()).await;
    assert!(
        next.is_ok() && events.records().iter().any(|record| record.txid == signed.txid),
        "the node serves the send as the newest transaction: {next:?}, {outcomes:?}"
    );
}

#[tokio::test]
async fn bug_a_send_is_never_built_on_a_state_older_than_the_last_send() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    let before_send = {
        let mut state = node.state.lock();
        state.seqno = 2;
        state.pages.push_back(json!([row]));
        replace(&mut state.position, row["transaction_id"].clone())
    };
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    {
        let mut state = node.state.lock();
        state.tip -= 1;
        state.seqno = 1;
        state.position = before_send;
    }
    let next = adapter.build_tx(&request()).await;
    let is_used = next.as_ref().is_ok_and(|next| {
        next.preview.details.iter().any(|row| row.label == "Sequence" && row.value == "1")
    });
    assert!(!is_used, "the wallet contract refuses a sequence number it has used: {next:?}");
}
