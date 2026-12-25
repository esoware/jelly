use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, CursorBytes, CursorScope, CursorStore as _, Deadline,
    ReservationSlot, ScanStream, SignedTx, TxOutcome, WalletEvent,
    test_util::{ControlledCursorStore, FakeEventSink, assert_refused},
};
use jelly_xrp::XrpAdapter;
use serde_json::{Value, json};

use super::common::{BUSY, Node, OWNER, key, request, transaction, watched};

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_does_not_restore_a_settled_send() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let saved = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
        .await
        .unwrap()
        .unwrap();
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_021;
        state.has_searched_all = true;
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.cursors.reserve(CursorScope::Address(1), ReservationSlot::XrpSends, saved).await.unwrap();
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
async fn ambiguous_submission_survives_restart_and_retries_identical_bytes() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().has_submission_error = true;
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    drop(adapter);
    let restored = node.adapter().await;
    assert_refused(&restored.build_tx(&request()).await.unwrap_err(), BUSY);
    restored.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(node.state.lock().submissions, vec![hex::encode_upper(signed.raw.as_bytes()); 2]);
}

#[tokio::test]
async fn expiry_needs_a_complete_history_proof() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.state.lock().ledger = 90_000_021;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    assert!(sink.drain().iter().all(|event| !matches!(event, WalletEvent::TxDetected(_))));
    node.state.lock().has_searched_all = true;
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(sink.drain().iter().any(|event| matches!(event, WalletEvent::TxDetected(record) if record.txid == signed.txid && record.outcome == TxOutcome::Failed)));
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn a_tec_result_settles_as_failed_with_its_fee_only_once_validated() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().engine_result = String::from("tecDST_TAG_NEEDED");
    adapter.broadcast(&signed).await.unwrap();
    let mut tx = transaction(signed.txid.value(), "tecDST_TAG_NEEDED", 10_000_000, 9_999_990);
    tx["validated"] = false.into();
    node.state.lock().tx = Some(tx.clone());
    node.state.lock().ledger = 90_000_001;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    tx["validated"] = true.into();
    node.state.lock().tx = Some(tx);
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(sink.drain().iter().any(|event| matches!(event, WalletEvent::TxDetected(record) if record.outcome == TxOutcome::Failed && record.amount.is_zero() && record.fee.unwrap().base_units() == 10)));
    let stored = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.with_bytes(|bytes| bytes == br#"{"version":1,"pending":null}"#));
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn a_validated_success_is_recorded_and_releases_the_sequence() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.state.lock().ledger = 90_000_001;
    node.state.lock().tx =
        Some(transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990));
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(sink.drain().iter().any(|event| matches!(event, WalletEvent::TxDetected(record) if record.outcome == TxOutcome::Success && record.amount.base_units() == 2_000_000 && record.confirmations == 1)));
    adapter.build_tx(&request()).await.unwrap();
}

async fn send(adapter: &XrpAdapter) -> SignedTx {
    let unsigned = adapter.build_tx(&request()).await.expect("the payment builds");
    let signed = adapter.sign_tx(&unsigned, &[key()]).expect("the payment signs");
    adapter.broadcast(&signed).await.expect("the server accepts the payment");
    signed
}

#[tokio::test]
async fn bug_a_send_validated_after_the_pass_read_its_tip_does_not_fail_the_pass() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    let mut landed = transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990);
    {
        let mut state = node.state.lock();
        landed["ledger_index"] = (state.ledger + 1).into();
        state.tx = Some(landed);
    }
    let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    assert!(
        progress.is_ok(),
        "expected a payment validated one ledger after the pass read its tip to leave the pass \
         working, got {progress:?}"
    );
}

#[tokio::test]
async fn bug_an_expired_send_the_server_still_holds_unvalidated_is_settled() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    {
        let mut state = node.state.lock();
        // rippled's `tx` answers from its transaction cache first, with no `searched_all`, and
        // each lookup keeps the entry cached.
        state.tx = Some(json!({"Account":OWNER,"TransactionType":"Payment",
            "hash":signed.txid.value(),"validated":false,"status":"success"}));
        state.ledger = 90_001_000;
    }
    for _ in 0..3 {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    }
    let next = adapter.build_tx(&request()).await;
    assert!(
        next.is_ok(),
        "expected a payment that expired 980 ledgers ago, is in no validated ledger, and left \
         its sequence unused to stop blocking the account, got {next:?}"
    );
}

#[tokio::test]
async fn bug_a_send_the_history_lists_as_validated_stops_blocking_the_account() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    {
        // A server that pruned the send's ledgers answers `tx`, and one with the full history
        // answers `account_tx`.
        let mut state = node.state.lock();
        state.ledger = 90_100_000;
        state.sender.sequence = 8;
        state.pages.push_back(json!({"account":OWNER,"validated":true,"ledger_index_min":32_570,
            "ledger_index_max":90_100_000,"transactions":[
                transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990)]}));
    }
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let landed = sink.records().into_iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!(landed.outcome, TxOutcome::Success);
    let next = adapter.build_tx(&request()).await;
    assert!(
        next.is_ok(),
        "expected a payment the validated history lists to be finished, got {next:?}"
    );
}

#[tokio::test]
async fn bug_a_server_behind_the_last_payment_does_not_give_its_sequence_to_the_next() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_001;
        state.sender.sequence = 8;
        state.tx = Some(transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990));
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_000;
        state.sender.sequence = 7;
    }
    let next = adapter.build_tx(&request()).await;
    let has_reused_sequence = next.as_ref().is_ok_and(|unsigned| {
        unsigned.preview.details.iter().any(|row| row.label == "Sequence" && row.value == "7")
    });
    assert!(
        !has_reused_sequence,
        "expected a server one ledger behind the payment that used sequence 7 not to have the \
         next payment built on that sequence again, got {next:?}"
    );
}

#[tokio::test]
async fn a_send_the_history_lists_keeps_its_sequence_from_a_server_a_ledger_behind() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_001;
        state.sender.sequence = 8;
        state.pages.push_back(json!({"account":OWNER,"validated":true,"ledger_index_min":32_570,
            "ledger_index_max":90_000_001,"transactions":[
                transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990)]}));
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    adapter.quote_fee(&request()).await.expect("the payment is settled");
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_000;
        state.sender.sequence = 7;
    }
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "The XRP node is not up to date. Try again shortly.",
    );
}

#[tokio::test]
async fn bug_a_server_a_ledger_behind_the_last_read_still_syncs_and_prices_a_payment() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    node.state.lock().ledger -= 1;
    let quote = adapter.quote_fee(&request()).await;
    assert!(quote.is_ok(), "the ledger it answers from is seconds old, got {quote:?}");
    adapter.sync(Deadline::NEVER, &sink).await.expect("nor does a pass fail for it");
    node.state.lock().ledger -= 2;
    assert_refused(
        &adapter.quote_fee(&request()).await.unwrap_err(),
        "The XRP node is not up to date. Try again shortly.",
    );
}

#[tokio::test]
async fn a_send_validated_above_the_tip_keeps_its_sequence_from_a_server_still_there() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    node.state.lock().tx =
        Some(transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990));
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "The XRP node is not up to date. Try again shortly.",
    );
}

#[tokio::test]
async fn an_expired_send_is_never_called_failed_while_the_ledgers_list_it_or_are_half_read() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    let window = |rows: Value, marker: Option<u32>| {
        json!({"account":OWNER,"validated":true,"ledger_index_min":90_000_001,
            "ledger_index_max":90_000_020,"transactions":rows,"marker":marker})
    };
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_021;
        state.has_searched_all = true;
        state.pages.push_back(window(json!([]), Some(1)));
    }
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap_err();
    assert!(sink.records().is_empty(), "a list cut short proves nothing");
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);

    let landed = transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990);
    node.state.lock().pages.push_back(window(json!([landed]), None));
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let outcomes: Vec<TxOutcome> = sink.records().iter().map(|record| record.outcome).collect();
    assert_eq!(outcomes, [TxOutcome::Success]);
}

#[tokio::test]
async fn an_expired_send_reports_that_it_was_charged_no_fee() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.state.lock().ledger = 90_000_021;
    node.state.lock().has_searched_all = true;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let expired = sink.records().into_iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!(expired.outcome, TxOutcome::Failed);
    // The store keeps the preview's fee when a later record carries none.
    assert_eq!(
        expired.fee,
        Some(Amount::ZERO),
        "expected the expired payment to report that no fee was charged, but it reports {:?}, \
         so its history row keeps the estimated fee of {} drops",
        expired.fee,
        unsigned.preview.fee.base_units()
    );
}

#[tokio::test]
async fn unreadable_stored_state_blocks_every_build_broadcast_and_pass_and_is_left_as_it_was() {
    for is_scan in [false, true] {
        let malformed: &[u8] =
            if is_scan { br#"{"version":1,"next_ledger":"invalid"}"# } else { br#"{"version":1}"# };
        for bytes in [b"not json".as_slice(), br#"{"version":99,"pending":null}"#, malformed] {
            let node = Node::new();
            let adapter = node.adapter().await;
            let unsigned = adapter.build_tx(&request()).await.unwrap();
            let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
            adapter.broadcast(&signed).await.unwrap();
            let saved = node
                .cursors
                .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
                .await
                .unwrap();
            if is_scan {
                node.cursors
                    .advance(
                        CursorScope::Address(1),
                        ScanStream::XrpTransactions,
                        CursorBytes::copied(bytes),
                    )
                    .await
                    .unwrap();
            } else {
                node.cursors
                    .reserve(
                        CursorScope::Address(1),
                        ReservationSlot::XrpSends,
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
                        .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
                        .await
                        .unwrap(),
                    saved
                );
                node.cursors
                    .load_scan(CursorScope::Address(1), ScanStream::XrpTransactions)
                    .await
                    .unwrap()
            } else {
                node.cursors
                    .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
                    .await
                    .unwrap()
            };
            assert!(stored.unwrap().with_bytes(|stored| stored == bytes));
            assert_eq!(node.cursors.reserve_count(), writes);
            assert_eq!(node.state.lock().submissions.len(), 1);
        }
    }
}
