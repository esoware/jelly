use std::mem::replace;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, Clock as _, CursorBytes, CursorScope,
    CursorStore as _, Deadline, ErrorCode, ReservationSlot, ScanStream, ScriptKind, SendAmount,
    SignedTx, Token, TokenId, TxDirection, TxOutcome, TxRequest,
    test_util::{ControlledCursorStore, FakeEventSink, MemoryCursorStore, assert_refused},
};
use jelly_ton::TonAdapter;
use serde_json::{Value, json};
use tonlib_core::cell::Cell;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;

use super::common::{
    BUSY, Ending, Gate, Node, RECIPIENT, SECRET, USDT_SECRET, key, key_of, outbound, replay_usdt,
    request, row, three_passes, watched, watched_as,
};

const USDT: AssetId = AssetId::Token(Token::Listed(TokenId::UsdtJetton));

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
async fn bug_refreshing_an_unchanged_watch_set_reads_nothing() {
    let node = Node::new();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    cursors.reservation_failure().store(true, Ordering::SeqCst);
    cursors.scan_failure().store(true, Ordering::SeqCst);
    adapter.set_watch_set(&[watched()]).await.expect("nothing is read");
    let mut other = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    other.id = 2;
    adapter.set_watch_set(&[watched(), other]).await.expect_err("a new address has to be");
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
        assert_eq!(adapter.set_watch_set(&[watched()]).await.is_ok(), is_watched);
        cursors.reservation_failure().store(false, Ordering::SeqCst);
        assert_eq!(adapter.quote_fee(&request()).await.is_ok(), is_watched);
        adapter.set_watch_set(&[watched()]).await.unwrap();
    }
    let adapter = node.adapter_over(Arc::<ControlledCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    cursors.scan_failure().store(true, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
    adapter.quote_fee(&request()).await.expect_err("the last block seen is not known");
    cursors.scan_failure().store(false, Ordering::SeqCst);
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    cursors.scan_failure().store(true, Ordering::SeqCst);
    adapter.build_tx(&request()).await.expect("a pass has read it");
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
    land_at(node, signed, 50_000_000_000_001)
}

fn land_at(node: &Node, signed: &SignedTx, lt: u64) -> Value {
    let mut state = node.state.lock();
    let owner = state.sender.clone();
    let recipient = TonAddress::from_base64_url(RECIPIENT).expect("the recipient parses");
    let unix_secs = node.clock.now_secs().expect("the clock reads");
    let at = (lt, u32::try_from(unix_secs).expect("the time fits"));
    let inbound = Cell::from_boc(signed.raw.as_bytes()).expect("the send is a BOC").to_arc();
    let paid = outbound(&owner, &recipient, 10, Cell::default().to_arc(), at)
        .expect("the message serializes");
    let landed = row(&owner, &inbound, vec![paid], &state.position, at, Ending::Done)
        .expect("the row serializes");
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

/// What another app with the same key signs for the next payment of the wallet.
async fn foreign_send() -> SignedTx {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(77) };
    let tx = adapter.build_tx(&request).await.expect("the wallet can pay");
    adapter.sign_tx(&tx, &[key()]).expect("its key signs")
}

#[tokio::test]
async fn bug_a_send_whose_sequence_number_another_app_used_fails_on_the_next_pass() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let foreign = foreign_send().await;
    assert_ne!(foreign.txid, signed.txid);
    let row = land(&node, &foreign);
    {
        let mut state = node.state.lock();
        state.seqno += 1;
        state.pages.push_back(json!([row]));
    }
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let records = events.records();
    let outcome_of = |signed: &SignedTx| {
        let record = records.iter().find(|record| record.txid == signed.txid).unwrap();
        (record.outcome, record.fee.map(Amount::base_units))
    };
    assert_eq!(outcome_of(&signed), (TxOutcome::Failed, Some(0)));
    assert_eq!(outcome_of(&foreign).0, TxOutcome::Success);
    assert_eq!(node.state.lock().submissions.len(), 1, "it is not sent again");
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn a_higher_sequence_number_proves_nothing_until_the_history_shows_what_used_it() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Doubt {
        NoNewRow,
        UnreadRow,
        LongHistory,
        OwnRow,
        OtherWallet,
    }
    for doubt in
        [Doubt::NoNewRow, Doubt::UnreadRow, Doubt::LongHistory, Doubt::OwnRow, Doubt::OtherWallet]
    {
        let node = Node::new();
        let adapter = node.adapter().await;
        let tx = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        let foreign = foreign_send().await;
        node.state.lock().seqno += 1;
        match doubt {
            Doubt::NoNewRow => {}
            Doubt::UnreadRow => {
                land(&node, &foreign);
                node.state.lock().pages.extend([json!([]), json!([])]);
            }
            Doubt::LongHistory => {
                // A pass reads three pages for the history and three for the payment.
                let mut rows: Vec<Value> = (50_000_000_000_001..=50_000_000_000_004)
                    .map(|lt| json!([land_at(&node, &foreign, lt)]))
                    .collect();
                rows.reverse();
                let mut state = node.state.lock();
                state.pages.extend(rows[..3].iter().cloned());
                state.pages.extend(rows[..3].iter().cloned());
            }
            Doubt::OwnRow => {
                let row = land(&node, &signed);
                node.state.lock().pages.push_back(json!([row]));
            }
            Doubt::OtherWallet => {
                let row = land(&node, &foreign);
                let mut state = node.state.lock();
                state.pages.push_back(json!([row]));
                state.version = ScriptKind::TonV4r2;
            }
        }
        let events = FakeEventSink::new();
        let _ = adapter.sync(Deadline::NEVER, &events).await;
        let records = events.records();
        let outcomes: Vec<TxOutcome> = records
            .iter()
            .filter(|record| record.txid == signed.txid)
            .map(|record| record.outcome)
            .collect();
        if doubt == Doubt::OwnRow {
            assert_eq!(outcomes, [TxOutcome::Success]);
        } else {
            assert!(outcomes.is_empty(), "{doubt:?}: {outcomes:?}");
            assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
        }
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
    node.state.lock().lag_secs = 1_000;
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(events.records().is_empty());
    node.state.lock().lag_secs = 0;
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
async fn bug_a_stored_token_send_with_another_attachment_is_followed_to_its_end() {
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("../vectors/signing.json")).unwrap();
    let vector =
        vectors.iter().find(|vector| vector["name"] == "ton_v5r1_jetton_long_comment").unwrap();
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    let valid_until = vector["valid_until"].as_i64().unwrap();
    let node = Node::new();
    node.clock.set_unix_millis(u64::try_from(valid_until - 60).unwrap() * 1_000);
    let wallet = TonAddress::from_base64_url(vector["to"].as_str().unwrap()).unwrap();
    let pubkey = hex::decode(vector["pubkey"].as_str().unwrap()).unwrap();
    let transfer = json!({"kind":"jetton","token":"usdt_jetton","wallet":wallet.to_hex(),
        "amount":vector["jetton"]["amount"],"query_id":vector["jetton"]["query_id"],
        "attached_nanogram":vector["amount_nanogram"],"comment":vector["comment"]});
    let payment = json!({"from":vector["from"],"to":vector["jetton"]["destination"],
        "pubkey":pubkey,"version":"v5r1","fee_nanogram":481_012,"seqno":vector["seqno"],
        "before_lt":0,"valid_until":valid_until,"is_deploy":false,"is_max":false,
        "transfer":transfer});
    let sends = json!({"version":1,"pending":{"payment":payment,
        "hash":vector["normalized_hash"],"boc":vector["expected_boc"]}});
    let bytes = CursorBytes::new(serde_json::to_vec(&sends).unwrap());
    node.cursors.reserve(CursorScope::Address(1), ReservationSlot::TonSends, bytes).await.unwrap();
    // The fake's account data names another key, and an undeployed account has none to check.
    node.state.lock().account_status = String::from("uninitialized");
    let adapter = node.adapter_watching(watched).await;
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    assert_eq!(node.state.lock().submissions, [vector["expected_boc"].as_str().unwrap()]);

    node.clock.advance(Duration::from_secs(61));
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let [failed] = events.records().try_into().unwrap();
    assert_eq!(failed.txid.value(), vector["normalized_hash"]);
    assert_eq!((failed.asset, failed.outcome), (USDT, TxOutcome::Failed));
    adapter.build_tx(&request()).await.unwrap();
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
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn a_link_that_expires_during_the_review_sends_nothing_and_says_so_at_the_next() {
    for is_signed_in_time in [false, true] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let expiry_unix_secs = node.clock.now_secs().unwrap() + 60;
        let to = format!("ton://transfer/{RECIPIENT}?exp={expiry_unix_secs}");
        let linked = TxRequest { to, ..request() };
        let tx = adapter.build_tx(&linked).await.unwrap();
        // Well within the review and the usual five minutes.
        node.clock.advance(Duration::from_secs(59));
        let signed = is_signed_in_time.then(|| adapter.sign_tx(&tx, &[key()]).unwrap());
        node.clock.advance(Duration::from_secs(1));
        let refused = match signed {
            Some(signed) => adapter.broadcast(&signed).await,
            None => adapter.sign_tx(&tx, &[key()]).map(|_| ()),
        };
        assert!(matches!(refused, Err(ChainError::Expired)), "{refused:?}");
        assert!(node.state.lock().submissions.is_empty());
        assert_refused(
            &adapter.build_tx(&linked).await.unwrap_err(),
            "This payment link has expired. Ask the recipient for a new one.",
        );
        // Nothing is left that would block another payment.
        adapter.build_tx(&request()).await.unwrap();
    }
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
    assert_eq!(error.code(), ErrorCode::Storage, "{error:?}");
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
        node.clock.advance(Duration::from_secs(301));
        let failures = async |adapter: &TonAdapter| {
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
