use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, ChainId, CursorBytes, CursorScope, CursorStore as _,
    Deadline, ReservationSlot, SignedTx, TxDirection, TxOutcome, WalletEvent,
    test_util::{
        ControlledCursorStore, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder,
        assert_refused,
    },
};
use jelly_xrp::XrpAdapter;
use serde_json::{Value, json};

use super::common::{
    BUSY, Gate, LSF_DISALLOW_XRP, Node, OWNER, RECIPIENT, key, request, transaction, watched,
};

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
    node.state.lock().ledger = 90_000_021;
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
async fn bug_refreshing_an_unchanged_watch_set_reads_nothing() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    cursors.reservation_failure().store(true, Ordering::SeqCst);
    adapter.set_watch_set(&[watched()]).await.expect("nothing is read");
    let other = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), other]).await.expect_err("a new address has to be");
}

#[tokio::test]
async fn only_a_pass_reads_the_stored_history_cursor() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 0);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1);
}

#[tokio::test]
async fn a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    for is_watched in [false, true] {
        cursors.reservation_failure().store(true, Ordering::SeqCst);
        assert_eq!(adapter.set_watch_set(&[watched()]).await.is_ok(), is_watched);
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
async fn a_sent_payment_is_stored_in_the_format_every_release_wrote() {
    let node = Node::new();
    let signed = send(&node.adapter().await).await;
    let stored = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
        .await
        .unwrap()
        .unwrap();
    let expected = format!(
        r#"{{"version":1,"pending":{{"payment":{{"kind":"payment","from":"{OWNER}","to":"{RECIPIENT}","destination_tag":null,"amount_drops":2000000,"fee_drops":10,"sequence":7,"first_ledger":90000001,"last_ledger":90000020,"reserve_drops":1400000,"base_reserve_drops":1000000,"is_activation":false}},"hash":"{}","blob":"{}"}}}}"#,
        signed.txid.value(),
        hex::encode_upper(signed.raw.as_bytes()),
    );
    assert_eq!(stored.with_bytes(|bytes| String::from_utf8_lossy(bytes).into_owned()), expected);
}

#[tokio::test]
async fn a_payment_to_a_recipient_that_asks_for_no_xrp_is_stored_and_followed_after_a_restart() {
    let node = Node::new();
    node.state.lock().recipient.flags = LSF_DISALLOW_XRP;
    let signed = send(&node.adapter().await).await;
    let stored = node
        .cursors
        .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
        .await
        .unwrap()
        .unwrap();
    let stored = stored.with_bytes(|bytes| String::from_utf8_lossy(bytes).into_owned());
    assert!(stored.contains(r#""is_activation":false,"is_unwanted":true}"#), "{stored}");

    let restarted = node.adapter().await;
    assert_refused(&restarted.build_tx(&request()).await.unwrap_err(), BUSY);
    node.state.lock().ledger = 90_000_021;
    let events = FakeEventSink::new();
    restarted.sync(Deadline::NEVER, &events).await.unwrap();
    let [ended] = events.records().try_into().unwrap();
    assert_eq!((ended.txid, ended.outcome), (signed.txid, TxOutcome::Failed));
}

#[tokio::test]
async fn bug_a_payment_confirmed_after_its_last_ledger_is_built_again_and_never_submitted() {
    for has_synced in [false, true] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        node.state.lock().ledger += 21;
        if has_synced {
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        }
        // The pass already released it.
        let refused = match adapter.sign_tx(&unsigned, &[key()]) {
            Ok(signed) => adapter.broadcast(&signed).await,
            Err(error) => Err(error),
        };
        assert!(matches!(refused, Err(ChainError::Expired)), "synced {has_synced}: {refused:?}");
        assert!(node.state.lock().submissions.is_empty(), "synced {has_synced}");

        let signed = send(&adapter).await;
        let submitted = vec![hex::encode_upper(signed.raw.as_bytes())];
        assert_eq!(node.state.lock().submissions, submitted, "synced {has_synced}");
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
async fn a_payment_that_already_left_stays_unresolved_when_sending_it_again_fails() {
    for is_listed in [false, true] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let signed = send(&adapter).await;
        node.cursors.reservation_refusal().store(true, Ordering::SeqCst);
        let unwritten = adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(unwritten, ChainError::Unresolved(_)), "{unwritten:?}");
        node.cursors.reservation_refusal().store(false, Ordering::SeqCst);

        let row = transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990);
        {
            let mut state = node.state.lock();
            state.ledger = 90_000_001;
            if is_listed {
                state.pages.push_back(json!({"account":OWNER,"validated":true,
                    "ledger_index_min":32_570,"ledger_index_max":90_000_001,
                    "transactions":[row]}));
            } else {
                state.tx = Some(row);
            }
        }
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        let landed = adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(landed, ChainError::Unresolved(_)), "{landed:?}");
    }
}

#[tokio::test]
async fn bug_an_expired_send_that_left_its_sequence_unused_fails_with_the_amount_attempted() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    let sink = FakeEventSink::new();
    node.state.lock().ledger = 90_000_020;
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    assert!(sink.records().is_empty(), "the last ledger it can land in follows this one's state");
    {
        // No server keeps the ledgers it could have landed in.
        let mut state = node.state.lock();
        state.ledger = 90_000_600;
        state.first_ledger = 90_000_088;
    }
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let records = sink.records();
    let [expired] = records.as_slice() else { panic!("expected one record, got {records:?}") };
    assert_eq!((&expired.txid, expired.outcome), (&signed.txid, TxOutcome::Failed));
    assert_eq!(expired.amount, Amount::from_base_units(2_000_000));
    // The store keeps the preview's fee when a later record carries none.
    assert_eq!(expired.fee, Some(Amount::ZERO));
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn an_expired_send_whose_sequence_is_used_ends_as_the_ledgers_say_or_without_a_verdict() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Ledgers {
        ListIt,
        ListOthers,
        AreGone,
        AreOutOfReach,
    }
    for (ledgers, is_deleted) in [
        (Ledgers::ListIt, false),
        (Ledgers::ListOthers, false),
        (Ledgers::ListOthers, true),
        (Ledgers::AreGone, false),
        (Ledgers::AreGone, true),
        (Ledgers::AreOutOfReach, false),
    ] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let signed = send(&adapter).await;
        {
            let mut state = node.state.lock();
            state.ledger = 90_000_600;
            state.sender.sequence = 8;
            state.sender.is_funded = !is_deleted;
            match ledgers {
                Ledgers::ListIt => {
                    let landed =
                        transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990);
                    state.pages.push_back(json!({"account":OWNER,"validated":true,
                        "ledger_index_min":90_000_001,"ledger_index_max":90_000_020,
                        "transactions":[landed]}));
                }
                Ledgers::ListOthers => {}
                Ledgers::AreGone => state.first_ledger = 90_000_088,
                Ledgers::AreOutOfReach => state.has_history_error = true,
            }
        }
        let sink = FakeEventSink::new();
        let _ = adapter.sync(Deadline::NEVER, &sink).await;
        let outcomes: Vec<TxOutcome> = sink.records().iter().map(|record| record.outcome).collect();
        let expected: &[TxOutcome] = match ledgers {
            Ledgers::ListIt => &[TxOutcome::Success],
            Ledgers::ListOthers => &[TxOutcome::Failed],
            Ledgers::AreGone | Ledgers::AreOutOfReach => &[],
        };
        assert_eq!(outcomes, expected, "{ledgers:?}, deleted: {is_deleted}");
        node.state.lock().sender.is_funded = true;
        let next = adapter.build_tx(&request()).await;
        if ledgers == Ledgers::AreOutOfReach {
            assert_refused(&next.unwrap_err(), BUSY);
        } else {
            assert!(next.is_ok(), "{ledgers:?}, deleted: {is_deleted}: {next:?}");
        }
    }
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
async fn bug_an_expired_send_the_server_still_holds_unvalidated_is_settled() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let signed = send(&adapter).await;
    {
        let mut state = node.state.lock();
        // rippled's cached answer has no `searched_all`, and each lookup keeps it cached.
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
        // A pruned server answers `tx` here, and one with the full history `account_tx`.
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
async fn a_send_validated_at_or_above_the_tip_keeps_its_sequence_from_a_server_behind_it() {
    for tip in [90_000_000, 90_000_001] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let signed = send(&adapter).await;
        node.state.lock().ledger = tip;
        node.state.lock().tx =
            Some(transaction(signed.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990));
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        node.state.lock().ledger = 90_000_000;
        assert_refused(
            &adapter.build_tx(&request()).await.unwrap_err(),
            "The XRP node is not up to date. Try again shortly.",
        );
    }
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
        state.sender.sequence = 8;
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
async fn an_unreadable_stored_send_blocks_every_build_broadcast_and_pass_and_is_left_as_it_was() {
    for bytes in [b"not json".as_slice(), br#"{"version":99,"pending":null}"#, br#"{"version":1}"#]
    {
        let node = Node::new();
        let adapter = node.adapter().await;
        let signed = send(&adapter).await;
        node.cursors
            .reserve(CursorScope::Address(1), ReservationSlot::XrpSends, CursorBytes::copied(bytes))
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
        let stored = node
            .cursors
            .load_reservation(CursorScope::Address(1), ReservationSlot::XrpSends)
            .await
            .unwrap()
            .unwrap();
        assert!(stored.with_bytes(|stored| stored == bytes));
        assert_eq!(node.cursors.reserve_count(), writes);
        assert_eq!(node.state.lock().submissions.len(), 1);
    }
}

#[tokio::test]
async fn bug_a_payment_no_endpoint_was_offered_is_dropped_and_never_sent() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().is_unreachable = true;
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::EndpointsDown { .. }), "{error:?}");

    node.state.lock().is_unreachable = false;
    adapter.build_tx(&request()).await.expect("the address is free");
    let restored = node.adapter().await;
    restored.build_tx(&request()).await.expect("and stays free after a restart");
    for adapter in [adapter, restored] {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    }
    assert!(node.state.lock().submissions.is_empty(), "no pass sends it");
}

#[tokio::test]
async fn a_payment_that_may_have_left_stays_followed_once_no_endpoint_is_up() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().has_submission_error = true;
    adapter.broadcast(&signed).await.unwrap_err();
    node.state.lock().is_unreachable = true;
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    adapter.build_tx(&request()).await.expect_err("it can still land");
}

/// An endpoint that takes it from the pass would have a payment the attempt calls unsent.
#[tokio::test]
async fn a_pass_leaves_a_payment_alone_until_its_first_attempt_is_over() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let gate = Arc::new(Gate::default());
    node.state.lock().gate = Some(Arc::clone(&gate));
    let overlapping = async {
        gate.reached.notified().await;
        node.state.lock().gate = None;
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert!(node.state.lock().submissions.is_empty(), "the pass sent it");
        node.state.lock().is_unreachable = true;
        gate.open.notify_one();
    };
    let (sent, ()) = tokio::join!(adapter.broadcast(&signed), overlapping);
    assert!(matches!(sent, Err(ChainError::EndpointsDown { .. })), "{sent:?}");
}

/// The store refuses to drop a payment whose last row it lost.
#[tokio::test]
async fn a_payment_whose_end_was_lost_is_reported_again() {
    for has_restarted in [false, true] {
        let node = Node::new();
        let mut adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        {
            let mut state = node.state.lock();
            state.ledger = 90_000_600;
            state.first_ledger = 90_000_088;
        }
        let failures = async |adapter: &XrpAdapter| {
            let sink = FakeEventSink::new();
            let passed = adapter.sync(Deadline::NEVER, &sink).await;
            let records = sink.records().into_iter();
            let failed = records.filter(|record| record.outcome == TxOutcome::Failed);
            (passed.is_ok(), failed.map(|record| record.txid).collect::<Vec<_>>())
        };
        let txid = signed.txid;
        node.cursors.reservation_refusal().store(true, Ordering::SeqCst);
        assert_eq!(failures(&adapter).await, (false, vec![txid.clone()]));
        node.cursors.reservation_refusal().store(false, Ordering::SeqCst);
        if has_restarted {
            adapter = node.adapter().await;
        }
        assert_eq!(failures(&adapter).await, (true, vec![txid]));
        assert_eq!(failures(&adapter).await, (true, Vec::new()));
    }
}

/// The app can stop between the broadcast and the row the engine writes after it.
#[tokio::test]
async fn bug_a_payment_that_was_never_recorded_is_listed_after_a_restart() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let sink = FakeEventSink::new();
    let restarted = node.adapter().await;
    restarted.sync(Deadline::NEVER, &sink).await.unwrap();
    let records = sink.detected().into_iter();
    let sent: Vec<_> = records.filter(|record| record.txid == signed.txid).collect();
    let [record] = sent.as_slice() else { panic!("expected one record, got {sent:?}") };
    let preview = unsigned.preview;
    assert_eq!((record.outcome, record.direction), (TxOutcome::Unknown, TxDirection::Outgoing));
    assert_eq!((record.asset, record.amount), (preview.asset, preview.amount));
    assert_eq!((record.fee, record.timestamp), (Some(preview.fee), None));
    assert_eq!(record.counterparty, Some(preview.to));
}
