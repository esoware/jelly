use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, CursorBytes, CursorScope, CursorStore as _, Deadline,
    ReservationSlot, ScanStream, SendAmount, TxDirection, TxOutcome, TxRequest, WalletEvent,
    test_util::{ControlledCursorStore, FakeEventSink, MemoryCursorStore},
};
use jelly_zcash::ENTRY;
use serde_json::json;
use zcash_primitives::transaction::{Authorized, Transaction, TransactionData, TxVersion};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId, MAIN_NETWORK, NetworkUpgrade, Parameters as _},
    value::Zatoshis,
};
use zcash_script::script::Code;
use zcash_transparent::{
    address::Script,
    bundle::{self, Bundle, OutPoint, TxIn, TxOut},
};

use super::common::{Node, OWNER, RECIPIENT, TEX, document, key, request, watched};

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
        state.height += 51;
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
    assert_eq!(cursors.scan_read_count(), 0);
    adapter.set_watch_set(&watched).await.unwrap();
    cursors.reservation_failure().store(true, Ordering::SeqCst);
    adapter.set_watch_set(&watched).await.expect("nothing is read");
    cursors.reservation_failure().store(false, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(
        cursors.scan_read_count(),
        1,
        "unchanged watches must not duplicate the sync scan read"
    );
    let (first, second) =
        tokio::join!(adapter.set_watch_set(&watched), adapter.set_watch_set(&watched));
    first.unwrap();
    second.unwrap();
    assert_eq!(cursors.scan_read_count(), 1);
}

#[tokio::test]
async fn a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing() {
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = Node::new().adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    cursors.reservation_failure().store(true, Ordering::SeqCst);
    adapter.set_watch_set(&[watched()]).await.expect_err("the watch set reads the failing state");
    adapter.build_tx(&request()).await.expect_err("failed admission must not publish a watch");
    cursors.reservation_failure().store(false, Ordering::SeqCst);
    adapter.set_watch_set(&[watched()]).await.expect("temporary read failure must be retryable");
    cursors.scan_failure().store(true, Ordering::SeqCst);
    let failed = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    failed.expect_err("a pass reads the scan");
    cursors.scan_failure().store(false, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect("a pass");
    adapter.build_tx(&request()).await.expect("a payment builds");
}

#[tokio::test]
async fn a_discarded_build_releases_its_coins() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    adapter.sign_tx(&unsigned, &[key()]).unwrap();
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
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    // Nine blocks past the last one that can hold it, which a reorganization can still replace.
    node.state.lock().height += 50;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
    {
        let mut state = node.state.lock();
        state.height += 1;
    }
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let is_failed_send = |event: &WalletEvent| {
        matches!(event, WalletEvent::TxDetected(record)
            if record.txid == signed.txid
                && record.outcome == TxOutcome::Failed
                && record.amount == Amount::from_base_units(500_000)
                && record.fee == Some(Amount::ZERO))
    };
    assert!(sink.drain().iter().any(is_failed_send));
    adapter.build_tx(&request()).await.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 2, "a pass offers it again until it expires");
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
async fn bug_a_send_an_older_release_stored_around_nu7_stops_no_later_pass() {
    // Written by v0.1.0, which knew no height for NU7: one payment built just before its start at
    // 3543405, and one built at it on a server that never upgraded.
    let stored = include_str!("../vectors/v0.1.0-sends.json");
    let stored: Vec<serde_json::Value> = serde_json::from_str(stored).unwrap();
    assert_eq!(stored.len(), 2);
    for sends in stored {
        let send = &sends["pending"][0];
        let expiry_height = send["payment"]["expiry_height"].as_u64().unwrap();
        let node = Node::new();
        node.state.lock().height = u32::try_from(expiry_height).unwrap();
        let payload = CursorBytes::new(serde_json::to_vec(&sends).unwrap());
        node.cursors
            .reserve(CursorScope::Address(1), ReservationSlot::ZcashSends, payload)
            .await
            .unwrap();
        let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
        let restored = adapter.set_watch_set(&[watched()]).await;
        assert!(
            restored.is_ok(),
            "expected the send built for height {} to be read back, got {restored:?}",
            send["payment"]["target_height"]
        );
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert_held(&adapter.quote_fee(&request()).await.unwrap_err());
        node.state.lock().height += 10;
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        let outcomes: Vec<TxOutcome> = sink
            .detected()
            .into_iter()
            .filter(|record| record.txid.value() == send["txid"])
            .map(|record| record.outcome)
            .collect();
        assert_eq!(outcomes, [TxOutcome::Unknown, TxOutcome::Failed]);
        adapter.build_tx(&request()).await.unwrap();
    }
}

/// As a release that knows other upgrades and fees than this one stored it.
fn stored_send(node: &Node, branch: BranchId, target_height: u32, fee_zat: u64) -> CursorBytes {
    let expiry_height = target_height + 120;
    let point = OutPoint::new(*node.funding.txid().as_ref(), 0);
    let amount_zat = 1_000_000 - fee_zat;
    let script = ENTRY.script_pubkey(RECIPIENT).expect("the recipient has a script");
    let paid = Zatoshis::from_u64(amount_zat).expect("the amount is within the supply");
    let tx = TransactionData::<Authorized>::from_parts(
        TxVersion::V5,
        branch,
        0,
        BlockHeight::from_u32(expiry_height),
        Some(Bundle::from_legacy_parts(
            vec![TxIn::from_parts(point, Script(Code(vec![0, 0])), u32::MAX)],
            vec![TxOut::new(paid, Script(Code(script)))],
            bundle::Authorized,
        )),
        None,
        None,
        None,
    )
    .expect("a transparent transaction has no shielded balance")
    .freeze()
    .expect("the transaction is valid");
    let mut raw = Vec::new();
    tx.write(&mut raw).expect("a transaction writes to a vector");
    let payment = json!({"sources":[{"address_id":1,"address":OWNER}],"to":RECIPIENT,
        "target_height":target_height,"expiry_height":expiry_height,
        "inputs":[{"txid":node.funding.txid().to_string(),"index":0,"value_zat":1_000_000,
            "address":OWNER}],
        "amount_zat":amount_zat,"change_zat":0,"fee_zat":fee_zat,"dropped_change_zat":0});
    let send = json!({"payment":payment,"txid":tx.txid().to_string(),"raw_hex":hex::encode(raw)});
    let sends = json!({"version":1,"pending":[send]});
    CursorBytes::new(serde_json::to_vec(&sends).expect("the sends serialize"))
}

#[tokio::test]
async fn bug_a_stored_send_built_under_other_rules_is_followed_to_its_end() {
    // One built just before NU8 by a release that didn't know its height, and one that paid more
    // than ten times the fee.
    for (target_height, fee_zat) in [(3_684_950, 2_000), (3_600_000, 40_000)] {
        let node = Node::new();
        node.state.lock().height = target_height + 60;
        let stored = stored_send(&node, BranchId::Nu7, target_height, fee_zat);
        node.cursors
            .reserve(CursorScope::Address(1), ReservationSlot::ZcashSends, stored)
            .await
            .unwrap();
        let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
        let restored = adapter.set_watch_set(&[watched()]).await;
        assert!(restored.is_ok(), "expected the send to be read back, got {restored:?}");
        assert_held(&adapter.quote_fee(&request()).await.unwrap_err());
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        node.state.lock().height = target_height + 130;
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        let outcomes: Vec<TxOutcome> = sink
            .detected()
            .into_iter()
            .filter(|record| record.txid.value() != node.funding.txid().to_string())
            .map(|record| record.outcome)
            .collect();
        assert_eq!(outcomes, [TxOutcome::Unknown, TxOutcome::Failed]);
        adapter.build_tx(&request()).await.unwrap();
    }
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
    let sent = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    assert_eq!(u32::from(sent.expiry_height()), activation - 1);
    node.state.lock().height = activation;
    let refused = adapter.broadcast(&signed).await;
    assert!(matches!(refused, Err(ChainError::Expired)), "{refused:?}");
    assert!(node.state.lock().submissions.is_empty());
}

#[tokio::test]
async fn unreadable_stored_sends_block_every_build_broadcast_and_pass_and_are_left_as_they_were() {
    let unreadable: [&[u8]; 3] =
        [b"not json", br#"{"version":99,"pending":[]}"#, br#"{"version":1}"#];
    for bytes in unreadable {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        let (scope, slot) = (CursorScope::Address(1), ReservationSlot::ZcashSends);
        node.cursors.reserve(scope, slot, CursorBytes::copied(bytes)).await.unwrap();
        let writes = node.cursors.reserve_count();
        let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
        for _ in 0..2 {
            adapter.set_watch_set(&[watched()]).await.unwrap_err();
            adapter.build_tx(&request()).await.unwrap_err();
            adapter.broadcast(&signed).await.unwrap_err();
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
        }
        let stored = node.cursors.load_reservation(scope, slot).await.unwrap().unwrap();
        assert!(stored.with_bytes(|stored| stored == bytes));
        assert_eq!(node.cursors.reserve_count(), writes);
        assert_eq!(node.state.lock().submissions.len(), 1);
    }
}

#[tokio::test]
async fn bug_an_unreadable_history_is_read_again_and_stops_no_send() {
    let node = Node::new();
    let unreadable = CursorBytes::copied(br#"{"version":99}"#);
    let scope = CursorScope::Address(1);
    node.cursors.advance(scope, ScanStream::ZcashTransactions, unreadable).await.unwrap();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    assert_eq!(sink.records().len(), 1);
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn bug_a_payment_stored_by_a_write_that_reported_a_failure_is_never_sent() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.cursors.lost_answer().store(true, Ordering::SeqCst);
    adapter.broadcast(&signed).await.unwrap_err();
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert!(node.state.lock().submissions.is_empty());
}

#[tokio::test]
async fn bug_a_payment_whose_end_was_lost_is_reported_again() {
    for has_restarted in [false, true] {
        let node = Node::new();
        let mut adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        node.state.lock().height += 51;
        node.cursors.reservation_refusal().store(true, Ordering::SeqCst);
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
        node.cursors.reservation_refusal().store(false, Ordering::SeqCst);
        if has_restarted {
            adapter = node.adapter().await;
        }
        for row_count in [1, 0] {
            let sink = FakeEventSink::new();
            adapter.sync(Deadline::NEVER, &sink).await.unwrap();
            let mut rows = sink.detected();
            rows.retain(|record| record.txid == signed.txid);
            assert_eq!(rows.len(), row_count, "restarted: {has_restarted}, {rows:?}");
            assert!(rows.iter().all(|record| record.outcome == TxOutcome::Failed), "{rows:?}");
        }
    }
}

#[tokio::test]
async fn a_payment_that_was_never_recorded_is_listed_after_a_restart() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let mut rows = sink.detected();
    rows.retain(|record| record.txid == signed.txid);
    let [row] = rows.as_slice() else { panic!("one record, not {rows:?}") };
    assert_eq!(
        (row.outcome, row.direction, row.timestamp),
        (TxOutcome::Unknown, TxDirection::Outgoing, None)
    );
    let preview = unsigned.preview;
    assert_eq!(
        (row.amount, row.fee, &row.counterparty),
        (preview.amount, Some(preview.fee), &Some(preview.to)),
        "the row states what the review showed"
    );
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
    node.state.lock().is_rate_limited = false;
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert!(node.state.lock().submissions.is_empty(), "no later pass sends it");
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn bug_a_payment_to_a_tex_address_shows_it_in_the_review() {
    let adapter = Node::new().adapter().await;
    let request = TxRequest { to: TEX.to_owned(), ..request() };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.to, TEX);
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let tx = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let paid = &tx.transparent_bundle().unwrap().vout()[0];
    assert_eq!(paid.script_pubkey().0.0, ENTRY.script_pubkey(RECIPIENT).unwrap());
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
    assert_eq!(
        outcomes.last(),
        Some(&TxOutcome::Failed),
        "expected a send whose block was orphaned and that then expired to be reported as failed, \
         got {outcomes:?}"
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
    node.cursors.reservation_refusal().store(true, Ordering::SeqCst);
    assert_unresolved("not stored").await;
    node.cursors.reservation_refusal().store(false, Ordering::SeqCst);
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
