use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, CursorBytes, CursorScope, CursorStore as _, Deadline,
    ErrorCode, ReservationSlot, ScanStream, SendAmount, TxDirection, TxOutcome, TxRequest,
    WalletEvent,
    test_util::{ControlledCursorStore, FakeEventSink, MemoryCursorStore},
};
use jelly_zcash::{ENTRY, ZcashAdapter};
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

use super::common::{HEIGHT, Node, OWNER, RECIPIENT, TEX, document, key, request, watched};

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
        state.height += 122;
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
async fn bug_refreshing_an_unchanged_watch_set_reads_nothing() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    let watched = [watched()];
    adapter.set_watch_set(&watched).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 0);
    cursors.reservation_failure().store(true, Ordering::SeqCst);
    adapter.set_watch_set(&watched).await.expect("nothing is read");
    cursors.reservation_failure().store(false, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1, "only the pass reads it");
    let (first, second) =
        tokio::join!(adapter.set_watch_set(&watched), adapter.set_watch_set(&watched));
    first.unwrap();
    second.unwrap();
    assert_eq!(cursors.scan_read_count(), 1);
}

#[tokio::test]
async fn a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing() {
    for is_scan in [false, true] {
        for is_initial in [true, false] {
            let cursors = Arc::new(ControlledCursorStore::default());
            let adapter = Node::new().adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
            if !is_initial {
                adapter.set_watch_set(&[watched()]).await.expect("the address is watchable");
                adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect("a pass");
            }
            let failure =
                if is_scan { cursors.scan_failure() } else { cursors.reservation_failure() };
            failure.store(true, Ordering::SeqCst);
            if is_scan {
                adapter.set_watch_set(&[watched()]).await.expect("a watch set reads no scan");
                adapter
                    .sync(Deadline::NEVER, &FakeEventSink::new())
                    .await
                    .expect_err("a pass reads the scan");
            } else {
                let refreshed = adapter.set_watch_set(&[watched()]).await;
                assert_eq!(refreshed.is_err(), is_initial, "only a new address is read");
            }
            if is_initial && !is_scan {
                assert!(
                    adapter.build_tx(&request()).await.is_err(),
                    "failed admission must not publish a watch"
                );
            }
            failure.store(false, Ordering::SeqCst);
            let retried = adapter.set_watch_set(&[watched()]).await;
            assert!(retried.is_ok(), "temporary read failure must be retryable: {retried:?}");
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect("a pass");
            adapter.build_tx(&request()).await.expect("a payment builds");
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
        state.height += 122;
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
    assert_eq!(node.state.lock().submissions.len(), 1);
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
        // The height that release's own fixtures had, so the coin the send spends is the node's.
        let node = Node::at(3_514_158);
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
        node.state.lock().height += 1;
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
        node.state.lock().height = target_height + 121;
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
async fn bug_a_payment_to_a_tex_address_shows_it_in_the_review_and_in_activity() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let request = TxRequest { to: TEX.to_owned(), ..request() };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.to, TEX);
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let tx = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let paid = &tx.transparent_bundle().unwrap().vout()[0];
    assert_eq!(paid.script_pubkey().0.0, ENTRY.script_pubkey(RECIPIENT).unwrap());
    adapter.broadcast(&signed).await.unwrap();

    let sink = FakeEventSink::new();
    let counterparties = |sink: &FakeEventSink| -> Vec<Option<String>> {
        let records = sink.detected().into_iter().filter(|record| record.txid == signed.txid);
        records.map(|record| record.counterparty).collect()
    };
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_eq!(counterparties(&sink), [Some(TEX.to_owned())], "before a server lists it");
    // Listed, then settled, then read again by a pass that finds the chain reorganized.
    for (blocks, hash) in [(1, "ab"), (20, "ab"), (0, "cd")] {
        {
            let mut state = node.state.lock();
            state.height += blocks;
            state.hash = hash.repeat(32);
            let txid = signed.txid.value().to_owned();
            state.transactions.insert(txid.clone(), document(&tx, Some(HEIGHT + 1)));
            state.history.retain(|listed| *listed != txid);
            state.history.insert(0, txid);
        }
        let adapter = node.adapter().await;
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert_eq!(counterparties(&sink), [Some(TEX.to_owned())], "{blocks} blocks later");
    }
}

#[tokio::test]
async fn a_payment_to_the_tex_spelling_of_its_own_address_is_a_transfer_to_oneself() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let own_tex = "tex133h52v2h397w9ek7gyln98vetlsd37gzcddkaa";
    assert_eq!(ENTRY.script_pubkey(own_tex), ENTRY.script_pubkey(OWNER));
    let request = TxRequest { to: own_tex.to_owned(), ..request() };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let sent = sink.detected().into_iter().find(|record| record.txid == signed.txid).unwrap();
    assert_eq!((sent.direction, sent.counterparty), (TxDirection::SelfTransfer, None));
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
    for bytes in [b"not json".as_slice(), br#"{"version":99,"pending":[]}"#] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        let scope = CursorScope::Address(1);
        node.cursors
            .reserve(scope, ReservationSlot::ZcashSends, CursorBytes::copied(bytes))
            .await
            .unwrap();
        let writes = node.cursors.reserve_count();
        let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&node.cursors));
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
        let stored =
            node.cursors.load_reservation(scope, ReservationSlot::ZcashSends).await.unwrap();
        assert!(stored.unwrap().with_bytes(|stored| stored == bytes));
        assert_eq!(node.cursors.reserve_count(), writes);
        assert_eq!(node.state.lock().submissions.len(), 1);
    }
}

#[tokio::test]
async fn bug_an_unreadable_history_is_read_again_and_stops_no_send() {
    for bytes in [b"not json".as_slice(), br#"{"version":99}"#] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        let scope = CursorScope::Address(1);
        node.cursors
            .advance(scope, ScanStream::ZcashTransactions, CursorBytes::copied(bytes))
            .await
            .unwrap();
        for adapter in [adapter, node.adapter().await] {
            assert_held(&adapter.build_tx(&request()).await.unwrap_err());
            let sink = FakeEventSink::new();
            assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
            assert!(!sink.records().is_empty());
        }
        node.state.lock().height += 122;
        let adapter = node.adapter().await;
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        adapter.build_tx(&request()).await.unwrap();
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
async fn only_a_refusal_to_decode_a_payment_ends_it() {
    // Zebra answers -25 for a payment whose parent it hasn't seen yet, and tries it again by itself
    // for five blocks.
    for (code, is_final) in [(-22, true), (-25, false), (-26, false), (-27, false), (0, false)] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        node.state.lock().refusal_code = Some(code);
        let error = adapter.broadcast(&signed).await.unwrap_err();
        assert_eq!(matches!(error, ChainError::Unresolved(_)), !is_final, "{code}: {error:?}");
        let rebuilt = adapter.build_tx(&request()).await;
        assert_eq!(rebuilt.is_ok(), is_final, "{code}: {rebuilt:?}");
    }
}

#[tokio::test]
async fn a_payment_that_can_have_landed_outlives_a_refusal_to_decode_it() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().refusal_code = Some(-25);
    adapter.broadcast(&signed).await.unwrap_err();
    node.state.lock().refusal_code = Some(-22);
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    assert_held(&adapter.build_tx(&request()).await.unwrap_err());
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
    node.state.lock().height += 180;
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

#[tokio::test]
async fn bug_a_payment_the_server_lost_is_offered_again_until_it_expires() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    // The payment went out, or the app stopped just before it did.
    node.state.lock().has_submission_error = true;
    adapter.broadcast(&signed).await.unwrap_err();
    let adapter = node.adapter().await;
    let raw_hex = hex::encode(signed.raw.as_bytes());
    let pass = async || {
        node.state.lock().submissions.clear();
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        node.state.lock().submissions.clone()
    };
    assert_eq!(pass().await, [raw_hex.as_str()], "a refusal ends neither the pass nor the payment");
    node.state.lock().has_submission_error = false;
    assert_eq!(pass().await, [raw_hex.as_str()]);

    let txid = signed.txid.value().to_owned();
    {
        let mut state = node.state.lock();
        let tx = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        state.transactions.insert(txid.clone(), document(&tx, None));
        state.history.insert(0, txid);
    }
    assert!(pass().await.is_empty(), "the server has it");
    node.state.lock().history.remove(0);
    assert_eq!(pass().await, [raw_hex], "and then lost it");

    node.state.lock().height += 122;
    assert!(pass().await.is_empty(), "no block can take it any more");
}

#[tokio::test]
async fn bug_a_send_that_was_reported_as_failed_never_goes_out_after_a_restart() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.cursors.lost_answer().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.expect_err("the write failed");
    assert_eq!(error.code(), ErrorCode::Storage, "{error:?}");

    let reopened = node.adapter().await;
    reopened.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert!(node.state.lock().submissions.is_empty());
}

/// The store refuses to drop a payment whose last row it lost.
#[tokio::test]
async fn bug_a_payment_whose_end_was_lost_is_reported_again() {
    for has_restarted in [false, true] {
        let node = Node::new();
        let mut adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        node.state.lock().height += 122;
        let failures = async |adapter: &ZcashAdapter| {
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
