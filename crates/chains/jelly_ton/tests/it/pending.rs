use std::future::pending;
use std::mem::replace;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter as _, ChainError, Clock as _, CursorBytes, CursorScope, CursorStore as _,
    Deadline, EventSink, ReservationSlot, ScanStream, ScriptKind, SendAmount, SignedTx, TokenId,
    TxOutcome, WalletEvent,
    test_util::{ControlledCursorStore, FakeEventSink, MemoryCursorStore, assert_refused},
};
use jelly_ton::TonAdapter;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tonlib_core::cell::Cell;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;

use super::common::{
    Node, RECIPIENT, SECRET, USDT_SECRET, key, key_of, outbound, replay_usdt, request, row,
    three_passes, watched, watched_as,
};

const BUSY: &str = "Wait for the pending TON payment to finish before sending again.";

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_does_not_restore_a_settled_send() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let saved = node.saved_sends().await.unwrap();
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
async fn setting_the_watch_set_reads_no_stored_history() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    adapter.set_watch_set(&[watched()]).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1, "only the pass reads it");
}

#[tokio::test]
async fn a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    for is_watched in [false, true] {
        cursors.reservation_failure().store(true, Ordering::SeqCst);
        adapter.set_watch_set(&[watched()]).await.unwrap_err();
        cursors.reservation_failure().store(false, Ordering::SeqCst);
        assert_eq!(adapter.quote_fee(&request()).await.is_ok(), is_watched);
        adapter.set_watch_set(&[watched()]).await.unwrap();
    }
    cursors.scan_failure().store(true, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
    cursors.scan_failure().store(false, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    adapter.build_tx(&request()).await.unwrap();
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
    let saved = node.saved_sends().await.unwrap();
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
    assert_eq!((expired.outcome, expired.amount.base_units()), (TxOutcome::Failed, 10));
    // The store keeps the preview's fee when a later record carries none.
    assert_eq!(expired.fee, Some(Amount::ZERO));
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
async fn bug_a_transaction_one_node_made_up_does_not_end_the_history() {
    let node = Node::new();
    node.state.lock().account_status = String::from("uninitialized");
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let made_up = land(&node, &adapter.sign_tx(&tx, &[key_of(USDT_SECRET)]).unwrap());
    node.state.lock().pages.push_back(json!([made_up]));
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();

    replay_usdt(&node, TokenId::UsdtJetton);
    node.clock.advance(Duration::from_secs(10));
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    assert!(events.records().iter().any(|record| record.amount.base_units() == 220_000_000));
}

#[tokio::test]
async fn bug_a_send_whose_sequence_number_another_app_used_fails_on_the_next_pass() {
    let sign = async |adapter: &TonAdapter, units: u128| {
        let mut request = request();
        request.amount = SendAmount::Exact { value: Amount::from_base_units(units) };
        let tx = adapter.build_tx(&request).await.expect("the wallet can pay");
        adapter.sign_tx(&tx, &[key()]).expect("its key signs")
    };
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = sign(&adapter, 10).await;
    adapter.broadcast(&signed).await.unwrap();
    let landed = land(&node, &sign(&Node::new().adapter().await, 77).await);
    {
        let mut state = node.state.lock();
        state.seqno += 1;
        state.pages.push_back(json!([landed]));
    }
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let records = events.records();
    let failed = records.iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!((failed.outcome, failed.fee), (TxOutcome::Failed, Some(Amount::ZERO)));
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn bug_a_token_send_stored_with_another_attachment_is_followed_to_its_end() {
    // Written by Jelly 0.5.0, which attached more Gram.
    let stored = CursorBytes::copied(include_bytes!("../fixtures/stored_usdt_send.json"));
    let node = Node::new();
    node.cursors.reserve(CursorScope::Address(1), ReservationSlot::TonSends, stored).await.unwrap();
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 1);
    node.clock.advance(Duration::from_secs(301));
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    assert_eq!(events.records()[0].outcome, TxOutcome::Failed);
    adapter.build_tx(&request()).await.unwrap();
}

/// Never finishes with a record.
#[derive(Debug, Default)]
struct StuckSink(Notify);

#[async_trait]
impl EventSink for StuckSink {
    fn try_emit(&self, _event: WalletEvent) {}

    async fn emit(&self, _event: WalletEvent) {
        self.0.notify_one();
        pending::<()>().await;
    }
}

#[tokio::test]
async fn bug_a_payment_leaves_while_a_pass_is_running() {
    let node = Node::new();
    replay_usdt(&node, TokenId::UsdtJetton);
    node.state.lock().account_status = String::from("uninitialized");
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let sink = StuckSink::default();
    let paying = async {
        sink.0.notified().await;
        let tx = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&tx, &[key_of(USDT_SECRET)]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
    };
    tokio::select! {
        passed = adapter.sync(Deadline::NEVER, &sink) => panic!("the sink holds it: {passed:?}"),
        () = paying => {}
    }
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
async fn a_stored_send_whose_amount_was_changed_is_refused_on_restart() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let saved = node.saved_sends().await.unwrap();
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
async fn a_send_to_the_zero_account_an_older_release_stored_still_settles() {
    // Written by Jelly 0.4.0, whose signed message leaves the zero account out.
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/zero_account_sends.json")).unwrap();
    for row in rows {
        let script: ScriptKind = serde_json::from_value(row["script"].clone()).unwrap();
        let watched = watched_as(SECRET, script);
        let node = Node::new();
        let store = async |sends: &Value| {
            let bytes = CursorBytes::new(serde_json::to_vec(sends).unwrap());
            node.cursors
                .reserve(CursorScope::Address(1), ReservationSlot::TonSends, bytes)
                .await
                .unwrap();
        };
        let mut readdressed = row["sends"].clone();
        readdressed["pending"]["payment"]["to"] =
            json!(TonAddress::new(0, [5; 32].into()).to_base64_url_flags(true, false));
        store(&readdressed).await;
        let refusing = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
        let error = refusing.set_watch_set(from_ref(&watched)).await.unwrap_err();
        assert!(matches!(error, ChainError::Internal { .. }), "{error:?}");

        store(&row["sends"]).await;
        let adapter = node.adapter_watching(watched).await;
        assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
        node.clock.advance(Duration::from_secs(301));
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let records = events.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].txid.value(), row["sends"]["pending"]["hash"]);
        assert_eq!((records[0].outcome, records[0].amount.base_units()), (TxOutcome::Failed, 10));
        assert!(node.saved_sends().await.unwrap().with_bytes(|bytes| bytes.ends_with(b":null}")));
    }
}

#[tokio::test]
async fn discard_releases_an_unsent_reservation_and_signing_refuses_an_expired_payment() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    let tx = adapter.build_tx(&request()).await.unwrap();
    node.clock.advance(Duration::from_secs(300));
    let refused = adapter.sign_tx(&tx, &[key()]);
    assert!(matches!(refused, Err(ChainError::Expired)), "{refused:?}");
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn an_unreadable_stored_send_blocks_every_build_broadcast_and_pass_and_is_left_as_it_was() {
    for bytes in [b"not json".as_slice(), br#"{"version":99,"pending":null}"#, br#"{"version":1}"#]
    {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        node.cursors
            .reserve(CursorScope::Address(1), ReservationSlot::TonSends, CursorBytes::copied(bytes))
            .await
            .unwrap();
        let writes = node.cursors.reserve_count();
        let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
        for _ in 0..2 {
            adapter.set_watch_set(&[watched()]).await.unwrap_err();
            adapter.build_tx(&request()).await.unwrap_err();
            adapter.broadcast(&signed).await.unwrap_err();
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
            node.try_adapter().await.unwrap_err();
        }
        assert!(node.saved_sends().await.unwrap().with_bytes(|stored| stored == bytes));
        assert_eq!(node.cursors.reserve_count(), writes);
        assert_eq!(node.state.lock().submissions.len(), 1);
    }
}

#[tokio::test]
async fn an_unreadable_stored_history_is_walked_again_and_leaves_the_sent_payment_pending() {
    for bytes in [b"not json".as_slice(), br#"{"version":99}"#, br#"{"version":2}"#] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        node.cursors
            .advance(
                CursorScope::Address(1),
                ScanStream::TonTransactions,
                CursorBytes::copied(bytes),
            )
            .await
            .unwrap();
        let restored = node.adapter().await;
        for adapter in [&adapter, &restored] {
            assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
        }
        let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
        {
            let mut state = node.state.lock();
            state.position = row["transaction_id"].clone();
            state.pages.push_back(json!([row]));
        }
        let events = FakeEventSink::new();
        for _ in 0..2 {
            let progress = restored.sync(Deadline::NEVER, &events).await.unwrap();
            assert!(progress.is_history_complete);
        }
        let records = events.records();
        assert_eq!(records.len(), 1, "the first pass stored a readable cursor");
        assert_eq!((&records[0].txid, records[0].outcome), (&signed.txid, TxOutcome::Success));
        restored.build_tx(&request()).await.unwrap();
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
    let cursors = Arc::new(MemoryCursorStore::default());
    let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&cursors));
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
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "The TON node is not up to date. Try again shortly.",
    );
}
