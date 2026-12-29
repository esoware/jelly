use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, Clock as _, RejectionKind, RetryPolicy, SignedTx, TxId,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, detected, endpoint},
};
use jelly_tron::{
    Answered, Request, Route, TronAdapter, TronConfig, TronError, TronNode,
    test_util::{OWNER, OWNER_KEY, RECIPIENT},
};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::{
    Answer, FakeNode, Harness, TRX, body_of, clock_at_head, funded, key_material, pass, ready,
    request, sender, watched,
};

async fn signed(harness: &Harness) -> SignedTx {
    let unsigned =
        harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.expect("a build");
    harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).expect("a signature")
}

fn body(text: &str) -> Value {
    serde_json::from_str(text).expect("a broadcast body is json")
}

#[tokio::test]
async fn an_accepted_transaction_reports_the_id_that_was_signed() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    let txid = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(txid, signed.txid, "the id is sha256(raw_data), which this build already knew");
    assert_eq!(txid.chain(), ChainId::Tron);
    assert_eq!(harness.fake.count(Route::BroadcastHex), 1);
}

#[tokio::test]
async fn the_hex_route_carries_exactly_the_bytes_that_were_signed() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    harness.adapter.broadcast(&signed).await.unwrap();

    let sent = harness.fake.last_body(Route::BroadcastHex).expect("a body");
    assert_eq!(
        body(&sent).get("transaction").and_then(Value::as_str),
        Some(hex::encode(signed.raw.as_bytes()).as_str())
    );
}

#[tokio::test]
async fn a_duplicate_is_a_send_that_already_landed() {
    let fake = funded(100_000_000).on(
        Route::BroadcastHex,
        Answer::body(
            r#"{"result":false,"code":"DUP_TRANSACTION_ERROR","message":"6475706c6963617465"}"#,
        ),
    );
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    let txid = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(txid, signed.txid);
    assert_eq!(harness.adapter.in_flight(), 1, "a landed send is still followed until it settles");
}

#[tokio::test]
async fn a_rejection_the_network_is_sure_of_is_reported_and_stops_the_follow_up() {
    let fake = funded(100_000_000).on(
        Route::BroadcastHex,
        Answer::body(
            r#"{"result":false,"code":"CONTRACT_VALIDATE_ERROR",
                "message":"62616c616e6365206973206e6f742073756666696369656e74"}"#,
        ),
    );
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    let error = harness.adapter.broadcast(&signed).await.expect_err("a rejection");
    let ChainError::Rejected(rejection) = error else {
        panic!("a refusal travels as a rejection, not as an endpoint failure");
    };
    assert_eq!(rejection.retry, RetryPolicy::FinalEverywhere);
    assert!(rejection.detail.contains("balance is not sufficient"), "{}", rejection.detail);
    assert_eq!(
        harness.adapter.in_flight(),
        0,
        "bytes the network will always refuse are not worth following"
    );
    assert_eq!(harness.fake.count(Route::BroadcastHex), 1, "one endpoint, one attempt");
}

#[tokio::test]
async fn a_stale_reference_stops_the_follow_up_too_because_those_bytes_can_never_land() {
    let fake = funded(100_000_000)
        .on(Route::BroadcastHex, Answer::body(r#"{"result":false,"code":"TAPOS_ERROR"}"#));
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    let error = harness.adapter.broadcast(&signed).await.expect_err("a stale reference");
    let ChainError::Rejected(rejection) = error else { panic!("a refusal is a rejection") };
    assert_eq!(rejection.retry, RetryPolicy::DidNotLand);
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn bug_a_send_that_reached_no_endpoint_is_over_and_never_sent_later() {
    let fake = sender().always(Route::BroadcastHex, Answer::Transport);
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    let error = harness.adapter.broadcast(&signed).await.expect_err("nothing is up");
    assert!(!matches!(error, ChainError::Unresolved(_)), "{error:?}");
    assert_eq!(harness.adapter.in_flight(), 0);

    fake.always(Route::BroadcastHex, Answer::body(r#"{"result":true}"#)).forget_calls();
    let cursors = Arc::clone(&harness.cursors);
    let restarted = Harness::carrying(&[], &fake, TronConfig::default(), cursors);
    restarted.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    for harness in [&harness, &restarted] {
        let sink = FakeEventSink::new();
        pass(harness, &sink).await;
        assert_eq!(detected(&sink.drain()), []);
        assert_eq!(fake.count(Route::BroadcastHex), 0);
    }
}

#[tokio::test]
async fn bug_a_balance_that_fell_short_is_what_the_refusal_says() {
    let low = hex::encode("Validate TransferContract error, balance is not sufficient.");
    let other = hex::encode("Validate TransferContract error, no OwnerAccount.");
    for (code, message, kind) in [
        ("BANDWITH_ERROR", "", RejectionKind::InsufficientFunds),
        ("CONTRACT_VALIDATE_ERROR", low.as_str(), RejectionKind::InsufficientFunds),
        ("CONTRACT_VALIDATE_ERROR", other.as_str(), RejectionKind::Unclassified),
    ] {
        let refusal = format!(r#"{{"result":false,"code":"{code}","message":"{message}"}}"#);
        let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(&refusal));
        let harness = ready(&fake).await;
        let signed = signed(&harness).await;
        let error = harness.adapter.broadcast(&signed).await.expect_err("a refusal");
        let ChainError::Rejected(rejection) = error else { panic!("{error:?}") };
        assert_eq!((rejection.kind, rejection.retry), (kind, RetryPolicy::FinalEverywhere));
    }
}

#[tokio::test]
async fn a_refusal_after_an_attempt_nobody_answered_leaves_the_send_being_followed() {
    let fake = funded(100_000_000)
        .on(Route::BroadcastHex, Answer::Status(502))
        .on(Route::BroadcastHex, Answer::body(r#"{"result":false,"code":"TAPOS_ERROR"}"#));
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    for _ in 0..2u8 {
        let error = harness.adapter.broadcast(&signed).await.expect_err("not accepted");
        assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
        assert_eq!(harness.adapter.in_flight(), 1, "the first attempt may have been taken");
    }
}

#[tokio::test]
async fn an_answer_that_explains_nothing_leaves_the_send_being_followed() {
    for refusal in [
        r#"{"result":false,"code":"SERVER_BUSY"}"#,
        r#"{"result":false,"code":"OTHER_ERROR","message":"Error: null"}"#,
        r#"{"result":false,"code":"SOMETHING_NEW"}"#,
        "{}",
        "<html>",
        r#"{"Error":"internal server error"}"#,
        "null",
        "[]",
        r#""ok""#,
        r#"{"result":"true"}"#,
        r#"{"result":1}"#,
        r#"{"result":false}"#,
        r#"{"txid":"abc"}"#,
        r#"{"message":{},"code":42}"#,
    ] {
        let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(refusal));
        let harness = ready(&fake).await;
        let signed = signed(&harness).await;
        let error = harness.adapter.broadcast(&signed).await.expect_err("not accepted");
        assert!(matches!(error, ChainError::Unresolved(_)), "{refusal}: {error:?}");
        assert_eq!(harness.adapter.in_flight(), 1, "{refusal}");
    }
}

#[tokio::test]
async fn a_send_already_out_stays_unresolved_when_another_attempt_cannot_start() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let store = Arc::new(MemoryCursorStore::default());
    let adapter = TronAdapter::new(
        fake,
        Arc::<MemoryCursorStore>::clone(&store),
        Arc::new(FakeClock::default()),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    adapter.broadcast(&signed).await.unwrap();

    store.reservation_refusal().store(true, Ordering::SeqCst);
    let unwritten = adapter.broadcast(&signed).await;
    assert!(matches!(unwritten, Err(ChainError::Unresolved(_))), "{unwritten:?}");

    adapter.set_watch_set(&[]).await.unwrap();
    let untracked = adapter.broadcast(&signed).await;
    assert!(matches!(untracked, Err(ChainError::Unresolved(_))), "{untracked:?}");
}

#[tokio::test]
async fn a_node_without_the_hex_route_takes_the_json_form_in_the_same_attempt() {
    let fake = funded(100_000_000)
        .on(Route::BroadcastHex, Answer::Status(404))
        .on(Route::BroadcastTransaction, Answer::body(r#"{"result":true}"#));
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    let txid = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(txid, signed.txid);
    assert_eq!(harness.fake.count(Route::BroadcastTransaction), 1);

    let sent = body(&harness.fake.last_body(Route::BroadcastTransaction).expect("a body"));
    assert_eq!(sent.get("txID").and_then(Value::as_str), Some(signed.txid.value()));
    let raw_data = sent.get("raw_data").expect("the decoded raw_data object");
    let contract = raw_data
        .get("contract")
        .and_then(Value::as_array)
        .and_then(|entries| entries.first())
        .expect("one contract");
    assert_eq!(contract.get("type").and_then(Value::as_str), Some("TransferContract"));
    assert_eq!(
        contract
            .get("parameter")
            .and_then(|parameter| parameter.get("type_url"))
            .and_then(Value::as_str),
        Some("type.googleapis.com/protocol.TransferContract")
    );
    let signature = sent.pointer("/signature/0").and_then(Value::as_str).expect("one signature");
    assert_eq!(signature.len(), 130, "a tron signature is sixty-five bytes");
    assert!(
        hex::encode(signed.raw.as_bytes()).ends_with(signature),
        "the signed bytes end with the signature"
    );

    let value = sent.pointer("/raw_data/contract/0/parameter/value").unwrap();
    let owner = hex::encode(body_of(OWNER));
    let recipient = hex::encode(body_of(RECIPIENT));
    assert!(value.is_object(), "java-tron merges parameter.value as an object, got {value}");
    assert_eq!(value.get("owner_address").and_then(Value::as_str), Some(owner.as_str()));
    assert_eq!(value.get("to_address").and_then(Value::as_str), Some(recipient.as_str()));
    assert_eq!(value.get("amount").and_then(Value::as_i64), Some(1_000_000));
    assert!(raw_data.get("fee_limit").is_none(), "a native transfer has no fee limit to state");
}

#[tokio::test]
async fn a_signed_transaction_from_another_chain_is_refused() {
    let harness = ready(&funded(100_000_000)).await;
    let signed = signed(&harness).await;
    let foreign = SignedTx {
        raw: signed.raw.clone(),
        txid: TxId::new(ChainId::Ethereum, signed.txid.value()),
    };
    let error = harness.adapter.broadcast(&foreign).await.expect_err("not a tron transaction");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}

#[tokio::test]
async fn a_signed_transaction_this_adapter_is_not_following_never_goes_out() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let signer = ready(&fake).await;
    let signed = signed(&signer).await;
    let stranger = ready(&fake).await;
    let error = stranger.adapter.broadcast(&signed).await.expect_err("no record of this send");
    assert!(matches!(error, ChainError::Expired), "{error:?}");
    assert_eq!(fake.count(Route::BroadcastHex), 0, "bytes with no record never leave");
}

#[tokio::test]
async fn a_send_is_written_out_at_broadcast_and_not_at_signing() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let harness = ready(&fake).await;
    let signed = signed(&harness).await;
    assert_eq!(
        harness.cursors.len(),
        0,
        "a build that was signed and not sent is not a transaction"
    );
    harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(
        harness.cursors.len(),
        1,
        "the send is written before the bytes leave, so a crash still leaves a record"
    );
}

#[tokio::test]
async fn a_build_that_is_abandoned_is_forgotten() {
    let harness = ready(&funded(100_000_000)).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let _ = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    assert_eq!(harness.adapter.in_flight(), 1);

    let tracker = harness.adapter.pending_tracker().expect("tron tracks its sends");
    tracker.discard(&unsigned).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);
    assert_eq!(harness.cursors.len(), 0, "an abandoned build was never written out");
}

#[tokio::test]
async fn a_discard_after_the_bytes_have_left_does_not_stop_the_follow_up() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let harness = ready(&fake).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1);

    let tracker = harness.adapter.pending_tracker().expect("tron tracks its sends");
    tracker.discard(&unsigned).await.unwrap();
    assert_eq!(
        harness.adapter.in_flight(),
        1,
        "a transaction that reached an endpoint is followed whatever the interface asks"
    );
}

#[tokio::test]
async fn bug_a_second_identical_payment_is_never_taken_for_the_first() {
    let fake = funded(100_000_000).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#));
    let harness = ready(&fake).await;
    let first = signed(&harness).await;
    harness.adapter.broadcast(&first).await.unwrap();

    harness.clock.advance(Duration::from_secs(30));
    let second = signed(&harness).await;
    assert_ne!(
        second.txid, first.txid,
        "a second payment built on the same head has an id of its own, since the network answers \
         one under the first's id as a duplicate and never makes it"
    );
}

#[derive(Debug)]
struct SlowRefusal {
    inner: Arc<FakeNode>,
    is_armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl TronNode for SlowRefusal {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        self.inner.call(request).await
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        if self.is_armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
            let refusal = String::from(r#"{"result":false,"code":"TAPOS_ERROR"}"#);
            return Ok(Answered::new(endpoint(), preferred.route(), refusal));
        }
        self.inner.broadcast(preferred, fallback).await
    }
}

#[tokio::test]
async fn a_refused_send_whose_record_cannot_be_removed_is_still_followed() {
    let held = Arc::new(SlowRefusal {
        inner: sender(),
        is_armed: AtomicBool::new(true),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let store = Arc::new(MemoryCursorStore::default());
    let adapter = TronAdapter::new(
        Arc::<SlowRefusal>::clone(&held),
        Arc::<MemoryCursorStore>::clone(&store),
        Arc::new(FakeClock::default()),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    let break_store = async {
        held.entered.notified().await;
        store.reservation_refusal().store(true, Ordering::SeqCst);
        held.release.notify_one();
    };
    let (sent, ()) = tokio::join!(adapter.broadcast(&signed), break_store);
    assert!(matches!(sent, Err(ChainError::Unresolved(_))), "{sent:?}");
    assert_eq!(adapter.in_flight(), 1);
}

#[tokio::test]
async fn bug_a_pass_leaves_a_send_alone_while_its_first_attempt_is_out() {
    let fake = sender()
        .on(Route::TransactionInfoById, Answer::body("{}"))
        .on(Route::TransactionById, Answer::body("{}"));
    let held = Arc::new(SlowRefusal {
        inner: Arc::clone(&fake),
        is_armed: AtomicBool::new(true),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let clock = Arc::new(FakeClock::default());
    let adapter = TronAdapter::new(
        Arc::<SlowRefusal>::clone(&held),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();

    let events = FakeEventSink::new();
    let deadline = clock.deadline_in(Duration::from_secs(30));
    let overlapping = async {
        held.entered.notified().await;
        let progress = adapter.sync(deadline, &events).await;
        held.release.notify_one();
        progress
    };
    let (sent, progress) = tokio::join!(adapter.broadcast(&signed), overlapping);
    progress.unwrap();

    assert_eq!(fake.count(Route::BroadcastHex), 0, "a node could take what the pass resends");
    assert!(matches!(sent, Err(ChainError::Rejected(_))), "no node has it: {sent:?}");
    assert_eq!(adapter.in_flight(), 0);
}

/// Keeps the first history read waiting until it is let go.
#[derive(Debug)]
struct HeldHistory {
    inner: Arc<FakeNode>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl TronNode for HeldHistory {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        if request.route() == Route::NativeHistory {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.call(request).await
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        self.inner.broadcast(preferred, fallback).await
    }
}

#[tokio::test]
async fn a_payment_leaves_while_a_pass_waits_on_a_request() {
    let fake = sender();
    let held = Arc::new(HeldHistory {
        inner: Arc::clone(&fake),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let clock = Arc::new(clock_at_head());
    let adapter = TronAdapter::new(
        Arc::<HeldHistory>::clone(&held),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let paying = async {
        held.entered.notified().await;
        let sent = timeout(Duration::from_secs(5), async {
            let payment = request(TRX, RECIPIENT, 1_000_000);
            let discarded = adapter.build_tx(&payment).await.unwrap();
            adapter.pending_tracker().unwrap().discard(&discarded).await.unwrap();
            let unsigned = adapter.build_tx(&payment).await.unwrap();
            let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
            adapter.broadcast(&signed).await.unwrap();
        })
        .await;
        held.release.notify_one();
        sent
    };
    let events = FakeEventSink::new();
    let deadline = clock.deadline_in(Duration::from_secs(30));
    let (progress, sent) = tokio::join!(adapter.sync(deadline, &events), paying);
    sent.expect("the pass holds nothing a payment needs");
    progress.unwrap();
    assert_eq!(fake.count(Route::BroadcastHex), 1);
    assert_eq!(adapter.in_flight(), 1);
}
