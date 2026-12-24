use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, CursorBytes, CursorScope, CursorStore as _, Deadline,
    ReservationSlot, ScanStream, SendAmount, TxOutcome, WalletEvent,
    test_util::{
        ControlledCursorStore, FakeEventSink, MemoryCursorStore, RefusingCursorStore,
        assert_refused,
    },
};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::{BranchId, MAIN_NETWORK, NetworkUpgrade, Parameters as _};

use super::common::{Node, document, key, request, watched};

fn assert_held(error: &ChainError) {
    assert!(
        matches!(error, ChainError::InsufficientFunds { .. }),
        "expected the inputs to be held, got {error:?}"
    );
}

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_does_not_restore_a_settled_send() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let saved = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::ZcashSends)
        .await
        .unwrap()
        .unwrap();
    {
        let mut state = node.state.lock();
        state.height += 42;
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.cursors
        .reserve(CursorScope::Address(1), ReservationSlot::ZcashSends, saved)
        .await
        .unwrap();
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
async fn a_discarded_build_releases_its_coins() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn ambiguous_broadcasts_survive_discard_and_restart_until_expiry() {
    let node = Node::new();
    node.state.lock().has_submission_error = true;
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
    drop(adapter);
    let adapter = node.adapter().await;
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
    {
        let mut state = node.state.lock();
        state.height += 42;
    }
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let is_failed_send = |event: &WalletEvent| {
        matches!(event, WalletEvent::TxDetected(record)
            if record.txid == signed.txid && record.outcome == TxOutcome::Failed)
    };
    assert!(sink.drain().iter().any(is_failed_send));
    adapter.build_tx(&request()).await.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 1);
}

#[tokio::test]
async fn an_expired_send_reports_no_amount_or_fee() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    assert!(!unsigned.preview.fee.is_zero());
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    {
        let mut state = node.state.lock();
        state.height += 42;
    }
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let failed = events
        .drain()
        .into_iter()
        .find_map(|event| {
            if let WalletEvent::TxDetected(record) = event
                && record.txid == signed.txid
                && record.outcome == TxOutcome::Failed
            {
                Some(record)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(failed.amount, Amount::ZERO);
    assert_eq!(failed.fee, Some(Amount::ZERO));
}

#[tokio::test]
async fn a_broadcast_answered_with_another_txid_stays_reserved_after_restart() {
    let node = Node::new();
    node.state.lock().has_wrong_txid = true;
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    let adapter = node.adapter().await;
    assert_held(&adapter.quote_fee(&request()).await.unwrap_err());
}

#[tokio::test]
async fn a_stored_send_whose_txid_was_changed_is_refused_on_restart() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.adapter().await;
    let scope = CursorScope::Address(1);
    let saved =
        node.cursors.load_reservation(scope, ReservationSlot::ZcashSends).await.unwrap().unwrap();
    let mut sends: serde_json::Value =
        saved.with_bytes(|bytes| serde_json::from_slice(bytes)).unwrap();
    sends["pending"][0]["txid"] = "00".repeat(32).into();
    let tampered = CursorBytes::new(serde_json::to_vec(&sends).unwrap());
    node.cursors.reserve(scope, ReservationSlot::ZcashSends, tampered).await.unwrap();
    node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors))
        .set_watch_set(&[watched()])
        .await
        .unwrap_err();
}

#[tokio::test]
async fn a_broadcast_refused_before_submission_releases_its_coins() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().block_age_secs = 3_601;
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(node.state.lock().submissions.is_empty());
    let is_released_by_the_engine =
        matches!(&error, ChainError::Rejected(rejection) if rejection.retry.proves_absent());
    if is_released_by_the_engine {
        adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    }
    node.state.lock().block_age_secs = 0;
    let rebuilt = adapter.build_tx(&request()).await;
    assert!(
        rebuilt.is_ok(),
        "expected the coin of a payment that was never submitted to be spendable again after \
         the refusal {error:?}, but building the payment again failed with {rebuilt:?}"
    );
}

#[tokio::test]
async fn expiry_is_capped_at_network_upgrades_and_rechecked_before_broadcast() {
    let activation = u32::from(MAIN_NETWORK.activation_height(NetworkUpgrade::Nu6_3).unwrap());
    let node = Node::new();
    node.state.lock().height = activation - 3;
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    let unsigned = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let payload: serde_json::Value = serde_json::from_slice(unsigned.payload.as_bytes()).unwrap();
    assert_eq!(payload["expiry_height"], activation - 1);
    node.state.lock().height = activation;
    assert_refused(
        &adapter.broadcast(&signed).await.unwrap_err(),
        "This Zcash payment has expired. Build it again.",
    );
    assert!(node.state.lock().submissions.is_empty());
}

#[tokio::test]
async fn unreadable_stored_state_blocks_every_build_broadcast_and_pass_and_is_left_as_it_was() {
    for is_scan in [false, true] {
        for bytes in [b"not json".as_slice(), br#"{"version":99,"pending":[]}"#] {
            let node = Node::new();
            let adapter = node.adapter().await;
            let unsigned = adapter.build_tx(&request()).await.unwrap();
            let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
            adapter.broadcast(&signed).await.unwrap();
            let saved = node
                .cursors
                .load_reservation(CursorScope::Address(1), ReservationSlot::ZcashSends)
                .await
                .unwrap();
            if is_scan {
                node.cursors
                    .advance(
                        CursorScope::Address(1),
                        ScanStream::ZcashTransactions,
                        CursorBytes::copied(bytes),
                    )
                    .await
                    .unwrap();
            } else {
                node.cursors
                    .reserve(
                        CursorScope::Address(1),
                        ReservationSlot::ZcashSends,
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
                node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors))
                    .set_watch_set(&[watched()])
                    .await
                    .unwrap_err();
            }
            let stored = if is_scan {
                assert_eq!(
                    node.cursors
                        .load_reservation(CursorScope::Address(1), ReservationSlot::ZcashSends)
                        .await
                        .unwrap(),
                    saved
                );
                node.cursors
                    .load_scan(CursorScope::Address(1), ScanStream::ZcashTransactions)
                    .await
                    .unwrap()
            } else {
                node.cursors
                    .load_reservation(CursorScope::Address(1), ReservationSlot::ZcashSends)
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
async fn bug_a_broadcast_no_endpoint_read_fails_outright_and_releases_its_coins() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().is_rate_limited = true;
    let error = adapter.broadcast(&signed).await.unwrap_err();
    let rebuilt = adapter.build_tx(&request()).await;
    assert!(
        !matches!(error, ChainError::Unresolved(_)) && rebuilt.is_ok(),
        "expected a payment no endpoint read to fail outright and free its coins, got {error:?}, \
         and building it again gave {rebuilt:?}"
    );
}

#[tokio::test]
async fn bug_a_send_a_reorg_removes_after_one_confirmation_is_failed_once_it_expires() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let txid = signed.txid.value().to_owned();
    let sink = FakeEventSink::new();
    {
        let mut state = node.state.lock();
        let tx = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        state.height += 1;
        let mined = document(&tx, Some(state.height));
        state.transactions.insert(txid.clone(), mined);
        state.history.insert(0, txid);
    }
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    {
        let mut state = node.state.lock();
        state.hash = "cd".repeat(32);
        state.history.remove(0);
    }
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    node.state.lock().height += 60;
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let outcomes: Vec<TxOutcome> = sink
        .records()
        .into_iter()
        .filter(|record| record.txid == signed.txid)
        .map(|record| record.outcome)
        .collect();
    // `ChainSpec::can_track_sends` promises that passes follow a send until they report its end.
    assert_eq!(
        outcomes.last(),
        Some(&TxOutcome::Failed),
        "expected a send whose block was orphaned and that then expired to be reported as failed, \
         got {outcomes:?}"
    );
}

#[tokio::test]
async fn bug_a_broadcast_stopped_by_a_failed_write_releases_its_coins() {
    let node = Node::new();
    let cursors = Arc::new(RefusingCursorStore::default());
    let adapter = node.adapter_over(Arc::<RefusingCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    cursors.reservation_refusal().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.unwrap_err();
    // The engine discards a payment only after a rejection.
    assert!(!matches!(error, ChainError::Rejected(_)), "{error:?}");
    cursors.reservation_refusal().store(false, Ordering::SeqCst);
    let rebuilt = adapter.build_tx(&request()).await;
    assert!(
        rebuilt.is_ok(),
        "expected the coins of a payment that was never submitted to be spendable again after \
         {error:?}, but building it again failed with {rebuilt:?}"
    );
}

#[tokio::test]
async fn a_payment_an_endpoint_may_have_read_stays_unresolved_however_a_later_attempt_fails() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let assert_unresolved = async |attempt: &str| {
        let error = adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(error, ChainError::Unresolved(_)), "{attempt}: {error:?}");
    };
    node.state.lock().has_submission_error = true;
    assert_unresolved("no clear answer").await;
    node.state.lock().is_rate_limited = true;
    assert_unresolved("turned away unread").await;
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
    node.state.lock().block_age_secs = 3_601;
    assert_unresolved("refused before submission").await;
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    {
        let mut state = node.state.lock();
        state.block_age_secs = 0;
        let tx = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        let txid = signed.txid.value().to_owned();
        state.height += 20;
        let mined = document(&tx, Some(state.height - 19));
        state.transactions.insert(txid.clone(), mined);
        state.history.insert(0, txid);
    }
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_unresolved("already mined and settled").await;
}
