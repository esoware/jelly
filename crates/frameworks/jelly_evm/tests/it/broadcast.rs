use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, Clock as _, CursorStore, ErrorCode, RawTx, RetryPolicy,
    SignedTx, TxId, TxOutcome, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore},
};
use jelly_evm::{Answered, EvmAdapter, EvmError, EvmNode, Method, PooledNode, RpcCall};
use jelly_net::test_util::LoopbackHttp;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::{
    Answer, ETH, ETHEREUM, FakeNode, GWEI, Harness, PEER, SIGNER, Setup, TEST_KEY, TIP, detail,
    fixture, http_pool, key_material, payment, pinned, quantity, receipt_for, sheet, watched,
};

#[tokio::test]
async fn a_send_whose_sent_set_write_failed_never_leaves_and_frees_its_nonce() {
    let store = Arc::new(MemoryCursorStore::new());
    let node = FakeNode::new();
    let clock = Arc::new(FakeClock::default());
    let cursors = Arc::<MemoryCursorStore>::clone(&store);
    let (adapter, signed) =
        signed_payment(&node, Arc::<FakeNode>::clone(&node), cursors, &clock).await;
    let request = pinned(PEER, ETHEREUM.native(), ETH, 30 * GWEI, GWEI, 21_000);

    store.reservation_refusal().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.expect_err("the write before sending failed");
    assert_eq!(error.code(), ErrorCode::Storage, "{error:?}");
    assert!(node.calls_to(Method::SendRawTransaction).is_empty(), "so the bytes never left");

    store.reservation_refusal().store(false, Ordering::SeqCst);
    let next = adapter.build_tx(&request).await.unwrap();
    assert_eq!(
        detail(&next.preview.details, "Nonce"),
        "7",
        "a transaction no node was ever sent cannot confirm, so its nonce is free"
    );
}

#[derive(Debug)]
struct StoreFailsOnSend {
    inner: Arc<FakeNode>,
    store: Arc<MemoryCursorStore>,
}

#[async_trait]
impl EvmNode for StoreFailsOnSend {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.inner.call(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        self.inner.batch(calls).await
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.store.reservation_refusal().store(true, Ordering::SeqCst);
        self.inner.broadcast(call).await
    }
}

async fn signed_over_a_store_that_fails_on_send() -> (Arc<FakeNode>, EvmAdapter, SignedTx) {
    let node = FakeNode::new();
    let store = Arc::new(MemoryCursorStore::new());
    let failing = StoreFailsOnSend { inner: Arc::clone(&node), store: Arc::clone(&store) };
    let clock = Arc::new(FakeClock::default());
    let (adapter, signed) = signed_payment(&node, Arc::new(failing), store, &clock).await;
    (node, adapter, signed)
}

#[tokio::test]
async fn a_refused_send_the_store_cannot_forget_stays_unresolved_and_followed() {
    let (node, adapter, signed) = signed_over_a_store_that_fails_on_send().await;
    node.on(Method::SendRawTransaction, Answer::refused("transaction underpriced"));
    let refused = adapter.broadcast(&signed).await;
    assert!(matches!(refused, Err(ChainError::Unresolved(_))), "{refused:?}");
    assert_eq!(adapter.in_flight(), 1);
}

async fn signed() -> (Harness, SignedTx) {
    let harness = Harness::signer(Setup::default(), 7).await;
    let unsigned = harness.adapter.build_tx(&payment(PEER, 7)).await.expect("the payment builds");
    let signed =
        harness.adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).expect("the payment signs");
    (harness, signed)
}

#[tokio::test]
async fn delayed_signed_bytes_keep_their_nonce_through_later_quotes_and_builds() {
    let harness = Harness::signer(Setup::default(), 7).await;
    let request = pinned(PEER, ETHEREUM.native(), ETH, 30 * GWEI, GWEI, 21_000);
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();

    harness.clock.advance(Duration::from_secs(2));
    harness.adapter.quote_fee(&request).await.unwrap();
    let next = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(detail(&next.preview.details, "Nonce"), "8");

    harness
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    harness.adapter.broadcast(&signed).await.unwrap();
    let stored = harness.stored_sent_set().await;
    assert!(stored.is_some(), "the delayed send is durably tracked before broadcast");
}

#[tokio::test]
async fn discarded_signed_bytes_cannot_be_sent_after_the_nonce_is_reused() {
    let harness = Harness::signer(Setup::default(), 7).await;
    let request = pinned(PEER, ETHEREUM.native(), ETH, 30 * GWEI, GWEI, 21_000);
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    let next = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(detail(&next.preview.details, "Nonce"), "7");

    let error = harness.adapter.broadcast(&signed).await.expect_err("the reservation was released");
    assert!(matches!(error, ChainError::InvalidInput { .. }), "{error}");
    assert!(harness.node.calls_to(Method::SendRawTransaction).is_empty());
}

#[tokio::test]
async fn an_endpoint_that_echoes_another_hash_does_not_get_to_name_the_transaction() {
    let (harness, signed) = signed().await;
    assert_eq!(harness.stored_sent_set().await, None, "an unsent build is not persisted");
    let invented = format!("0x{}", "ab".repeat(32));
    assert_ne!(invented, signed.txid.value());
    harness.node.on(Method::SendRawTransaction, Answer::ok(&format!("\"{invented}\"")));

    harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "the send is still followed under its own id");

    let stored = harness.stored_sent_set().await.expect("a stored set");
    let text = stored.with_bytes(|bytes| String::from_utf8(bytes.to_vec())).unwrap();
    assert!(text.contains(&signed.txid.value().to_ascii_lowercase()), "{text}");
    assert!(!text.contains(&invented), "{text}");
    assert!(text.contains("\"nonce\":7"), "{text}");
}

#[tokio::test]
async fn a_transaction_the_network_already_has_is_a_send_that_landed() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::refused("already known"));

    harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(
        harness.adapter.in_flight(),
        1,
        "a landed transaction keeps its slot and is watched"
    );
}

/// An account another wallet delegated takes one pending transaction at a time.
#[tokio::test]
async fn bug_a_second_send_from_a_delegated_account_is_refused_and_not_sent_later() {
    for message in [
        "in-flight transaction limit reached for delegated accounts",
        "gapped-nonce tx from delegated accounts",
    ] {
        let (harness, signed) = signed().await;
        harness.node.on(Method::SendRawTransaction, Answer::refused(message));
        let error = harness.adapter.broadcast(&signed).await.expect_err("a refusal");
        assert!(
            matches!(error, ChainError::Rejected(ref rejection)
                if rejection.retry == RetryPolicy::DidNotLand),
            "a user told that it may still go through pays again: {error:?}"
        );
        assert_eq!(harness.adapter.in_flight(), 0, "{message}");
    }
}

#[tokio::test]
async fn a_refusal_the_node_is_sure_of_releases_the_nonce_slot() {
    for message in [
        "insufficient funds for gas * price + value",
        "intrinsic gas too low",
        "transaction underpriced",
    ] {
        let (harness, signed) = signed().await;
        harness.node.on(Method::SendRawTransaction, Answer::refused(message));

        let error = harness.adapter.broadcast(&signed).await.expect_err("a refusal");
        let ChainError::Rejected(ref rejection) = error else {
            panic!("unexpected {error:?}");
        };
        assert_eq!(rejection.retry, RetryPolicy::FinalEverywhere, "{message}");
        assert_eq!(rejection.detail, message, "the node's own wording survives");
        assert_eq!(
            harness.adapter.in_flight(),
            0,
            "{message}: a transaction that can never confirm holds nothing"
        );
    }
}

/// A gateway can send a node's refusal under an HTTP status of its own.
#[tokio::test]
async fn a_refusal_sent_under_an_http_error_status_still_decides_the_payment() {
    for (message, is_released) in
        [("insufficient funds for transfer", true), (NONCE_TOO_LOW, false)]
    {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "error": { "code": -32_000, "message": message },
        });
        let service = LoopbackHttp::start(move |_| ("500 Internal Server Error", body.to_string()))
            .await
            .expect("a loopback service");
        let pool = http_pool(ChainId::Ethereum, &[service.url()]);
        let clock = Arc::new(FakeClock::default());
        let sending = PooledNode::new(ETHEREUM, pool, Arc::<FakeClock>::clone(&clock))
            .expect("a node over the service");
        let node = FakeNode::new();
        let asked = Arc::new(BroadcastsElsewhere { inner: Arc::clone(&node), sending });
        let cursors = Arc::new(MemoryCursorStore::new());
        let (adapter, signed) = signed_payment(&node, asked, cursors, &clock).await;

        let refused = adapter.broadcast(&signed).await;
        assert_eq!(
            matches!(refused, Err(ChainError::Rejected(_))),
            is_released,
            "{message}: {refused:?}"
        );
        assert_eq!(adapter.in_flight(), usize::from(!is_released), "{message}");
    }
}

#[derive(Debug)]
struct BroadcastsElsewhere {
    inner: Arc<FakeNode>,
    sending: PooledNode,
}

#[async_trait]
impl EvmNode for BroadcastsElsewhere {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.inner.call(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        self.inner.batch(calls).await
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.sending.broadcast(call).await
    }
}

const NONCE_TOO_LOW: &str = "nonce too low: next nonce 8, tx nonce 7";

/// A gateway can deliver the bytes twice and pass on the refusal of the second copy.
#[tokio::test]
async fn bug_a_payment_whose_own_nonce_is_refused_as_used_is_sent_when_a_node_has_it_mined() {
    for has_receipt in [true, false] {
        let (harness, signed) = signed().await;
        let receipt = receipt_for(signed.txid.value(), TIP);
        harness.node.on(Method::SendRawTransaction, Answer::refused(NONCE_TOO_LOW));
        harness.node.on(
            Method::GetTransactionReceipt,
            Answer::ok(if has_receipt { &receipt } else { "null" }),
        );
        let mined = format!(r#"{{"hash":"{}","blockNumber":"{TIP:#x}"}}"#, signed.txid.value());
        harness.node.on(Method::GetTransactionByHash, Answer::ok(&mined));

        let sent = harness.adapter.broadcast(&signed).await;
        sent.expect("the payment took the nonce itself");
        assert_eq!(harness.adapter.in_flight(), 1, "its receipt is still to come");
    }
}

#[tokio::test]
async fn bug_a_payment_whose_nonce_is_refused_as_used_is_kept_when_no_node_has_it_yet() {
    let pending = Answer::ok(r#"{"blockNumber":null}"#);
    for known in [Answer::ok("null"), pending, Answer::Unreachable] {
        let (harness, signed) = signed().await;
        harness.node.on(Method::SendRawTransaction, Answer::refused(NONCE_TOO_LOW));
        harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.on(Method::GetTransactionByHash, known);

        let refused = harness.adapter.broadcast(&signed).await;
        assert!(
            matches!(refused, Err(ChainError::Unresolved(_))),
            "the node asked can trail the one that has it, and a user told that it failed pays \
             again: {refused:?}"
        );
        assert_eq!(harness.stored_txids().await, [signed.txid.value()]);

        let mut next = payment(PEER, 7);
        next.nonce = None;
        let next = harness.adapter.build_tx(&next).await.unwrap();
        assert_eq!(
            detail(&next.preview.details, "Nonce"),
            "8",
            "the node still counts seven, and one of its refusals says seven is spent"
        );
    }
}

#[tokio::test]
async fn a_rebuild_after_a_nonce_gap_refusal_does_not_skip_ahead() {
    let harness = Harness::signer(Setup::default(), 7).await;
    let request = pinned(PEER, ETHEREUM.native(), ETH, 30 * GWEI, GWEI, 21_000);
    harness.send(&request).await;

    let second = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(detail(&second.preview.details, "Nonce"), "8", "the first send holds 7");
    let second = harness.adapter.sign_tx(&second, &[key_material(TEST_KEY)]).unwrap();
    harness.node.on(Method::SendRawTransaction, Answer::refused("nonce too high"));
    let refused = harness.adapter.broadcast(&second).await;
    assert!(matches!(refused, Err(ChainError::Rejected(_))), "{refused:?}");

    let rebuilt = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(
        detail(&rebuilt.preview.details, "Nonce"),
        "8",
        "the refused nonce is free again, so the rebuild takes it"
    );
}

#[tokio::test]
async fn an_ambiguous_failure_keeps_the_slot_because_the_outcome_is_unknown() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::Lost);

    let error = harness.adapter.broadcast(&signed).await.expect_err("nothing answered");
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    assert_eq!(harness.adapter.in_flight(), 1, "a transport failure is not a refusal");
}

#[tokio::test]
async fn bug_a_payment_no_endpoint_was_offered_frees_its_nonce_and_is_never_sent() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::Unreachable);
    let error = harness.adapter.broadcast(&signed).await.expect_err("no endpoint is up");
    assert!(matches!(error, ChainError::EndpointsDown { .. }), "{error:?}");
    assert_eq!(harness.adapter.in_flight(), 0);
    let next = harness.adapter.build_tx(&payment(PEER, 7)).await.unwrap();
    assert_eq!(detail(&next.preview.details, "Nonce"), "7");

    let stored = harness.stored_sent_set().await.expect("the released set was written");
    let restored = Harness::new(Setup::default());
    restored.seed_sent_set(stored).await;
    restored.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    assert_eq!(restored.adapter.in_flight(), 0, "no later session sends it");
}

#[tokio::test]
async fn an_ambiguous_send_remains_retryable_after_its_reservation_is_restored() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::Lost);
    harness.adapter.broadcast(&signed).await.expect_err("the outcome is unknown");
    harness
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    harness.adapter.broadcast(&signed).await.unwrap();

    let stored =
        harness.stored_sent_set().await.expect("the reservation survived the ambiguous send");
    let restored = Harness::new(Setup::default());
    restored.seed_sent_set(stored).await;
    restored.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    restored
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    restored.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(restored.adapter.in_flight(), 1);
}

/// The first attempt timed out after the node took the bytes and was mined before the
/// retry. Geth checks only its pool for a known hash, so it answers the resend with nonce
/// too low.
#[tokio::test]
async fn a_retried_send_refused_as_nonce_too_low_is_followed_to_its_receipt() {
    let harness = Harness::signer(Setup::default().one_window(), 7).await;
    let unsigned = harness.adapter.build_tx(&payment(PEER, 7)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    harness.node.on(Method::SendRawTransaction, Answer::Lost);
    harness.adapter.broadcast(&signed).await.expect_err("the outcome is unknown");

    harness.node.on(Method::SendRawTransaction, Answer::refused(NONCE_TOO_LOW));
    harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.on(Method::GetTransactionByHash, Answer::ok("null"));
    let retried = harness.adapter.broadcast(&signed).await;
    assert!(
        matches!(retried, Err(ChainError::Unresolved(_))),
        "a refused resend says nothing about the first attempt: {retried:?}"
    );

    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(8)));
    harness.node.always(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(signed.txid.value(), TIP - 1)),
    );
    harness.sync().await.unwrap();

    let records = harness.records();
    assert!(
        records
            .iter()
            .any(|record| record.txid == signed.txid && record.outcome == TxOutcome::Success),
        "the mined payment should still be followed to its receipt, but the retry answered \
         {retried:?}, {} sends are followed, and the pass recorded {records:?}",
        harness.adapter.in_flight()
    );
}

#[tokio::test]
async fn wording_no_table_row_matches_reaches_the_caller_and_keeps_the_slot() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::refused("some brand new client wording"));

    let error = harness.adapter.broadcast(&signed).await.expect_err("unclassified");
    let ChainError::Unresolved(source) = error else {
        panic!("unexpected {error:?}");
    };
    let ChainError::Rpc(text) = *source else {
        panic!("unexpected {source:?}");
    };
    assert!(text.to_string().contains("some brand new client wording"), "{text}");
    assert!(text.to_string().contains("eth_sendRawTransaction"), "{text}");
    assert_eq!(harness.adapter.in_flight(), 1, "another endpoint might still take it");
}

#[tokio::test]
async fn a_signed_transaction_for_another_chain_never_reaches_the_network() {
    let harness = Harness::signer(Setup::default(), 7).await;
    let foreign = SignedTx {
        raw: RawTx::from_bytes(vec![0x02]),
        txid: TxId::new(ChainId::Bsc, format!("0x{}", "11".repeat(32))),
    };
    let error = harness.adapter.broadcast(&foreign).await.expect_err("the wrong chain");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
    assert!(harness.node.calls_to(Method::SendRawTransaction).is_empty(), "nothing was sent");
}

#[tokio::test]
async fn a_transaction_id_that_is_not_thirty_two_bytes_is_refused() {
    let harness = Harness::signer(Setup::default(), 7).await;
    let malformed =
        SignedTx { raw: RawTx::from_bytes(vec![0x02]), txid: TxId::new(ChainId::Ethereum, "0xab") };
    let error = harness.adapter.broadcast(&malformed).await.expect_err("not an id");
    assert!(matches!(error, ChainError::InvalidInput { .. }), "{error:?}");
}

async fn signed_payment(
    node: &FakeNode,
    asked: Arc<dyn EvmNode>,
    cursors: Arc<dyn CursorStore>,
    clock: &Arc<FakeClock>,
) -> (EvmAdapter, SignedTx) {
    node.quiet(&sheet(5 * ETH));
    node.always(Method::GetTransactionCount, Answer::ok(&quantity(7)));
    node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    node.always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")));
    node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    node.always(Method::GetTransactionByHash, Answer::ok("null"));
    let adapter =
        EvmAdapter::builder(ETHEREUM, asked, cursors, Arc::<FakeClock>::clone(clock)).build();
    adapter
        .set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)])
        .await
        .expect("the address is watched");
    let unsigned = adapter.build_tx(&payment(PEER, 7)).await.expect("the payment builds");
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).expect("the owner signs");
    node.always(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    (adapter, signed)
}

#[derive(Debug, Default)]
struct SlowFirstSend {
    inner: Arc<FakeNode>,
    has_asked: AtomicBool,
    asked: Notify,
    released: Notify,
}

#[async_trait]
impl EvmNode for SlowFirstSend {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.inner.call(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        self.inner.batch(calls).await
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        if !self.has_asked.swap(true, Ordering::SeqCst) {
            self.asked.notify_one();
            self.released.notified().await;
            if !self.inner.calls_to(Method::SendRawTransaction).is_empty() {
                self.inner.on(Method::SendRawTransaction, Answer::refused(NONCE_TOO_LOW));
            }
        }
        self.inner.broadcast(call).await
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_send_a_pass_resent_during_its_broadcast_is_still_followed() {
    let node = FakeNode::new();
    let slow = Arc::new(SlowFirstSend { inner: Arc::clone(&node), ..SlowFirstSend::default() });
    let clock = Arc::new(FakeClock::default());
    let cursors = Arc::new(MemoryCursorStore::new());
    let (adapter, signed) =
        signed_payment(&node, Arc::<SlowFirstSend>::clone(&slow), cursors, &clock).await;

    let pass = async {
        slow.asked.notified().await;
        let events = FakeEventSink::new();
        let budget = Duration::from_secs(60);
        let _ = timeout(budget, adapter.sync(clock.deadline_in(budget), &events)).await;
        slow.released.notify_one();
    };
    let (sent, ()) = tokio::join!(adapter.broadcast(&signed), pass);
    assert_eq!(
        node.calls_to(Method::SendRawTransaction).len(),
        2,
        "the pass resent it before the first attempt was answered"
    );
    assert!(
        !matches!(sent, Err(ChainError::Rejected(_))),
        "the bytes are in a block, so the user must not be told to send again: {sent:?}"
    );
    assert_eq!(adapter.in_flight(), 1, "the send is followed to its receipt");
}

#[tokio::test(start_paused = true)]
async fn bug_a_pass_never_sends_a_payment_whose_reservation_is_not_stored_yet() {
    let node = FakeNode::new();
    let store = Arc::new(MemoryCursorStore::new());
    let clock = Arc::new(FakeClock::default());
    let cursors = Arc::<MemoryCursorStore>::clone(&store);
    let (adapter, signed) =
        signed_payment(&node, Arc::<FakeNode>::clone(&node), cursors, &clock).await;
    store.reservation_pause().store(true, Ordering::SeqCst);

    let pass = async {
        store.entered().notified().await;
        let events = FakeEventSink::new();
        let budget = Duration::from_secs(60);
        let _ = timeout(budget, adapter.sync(clock.deadline_in(budget), &events)).await;
        let sent = node.calls_to(Method::SendRawTransaction).len();
        store.resume().notify_one();
        sent
    };
    let (broadcast, sent_unstored) = tokio::join!(adapter.broadcast(&signed), pass);
    broadcast.unwrap();
    assert_eq!(
        sent_unstored, 0,
        "the sent set is saved before the bytes go out, since a crash or a failed write here \
         frees the nonce of a payment that is already on its way"
    );
}

/// Refuses the payment while a pass waits for its receipts.
#[derive(Debug, Default)]
struct RefusesDuringPass {
    inner: Arc<FakeNode>,
    offered: Notify,
    looked: Notify,
    refused: Notify,
    has_looked: AtomicBool,
}

impl RefusesDuringPass {
    async fn look(&self, calls: &[RpcCall]) {
        let is_lookup = calls.iter().any(|call| call.method() == Method::GetTransactionReceipt);
        if is_lookup && !self.has_looked.swap(true, Ordering::SeqCst) {
            self.looked.notify_one();
            self.refused.notified().await;
        }
    }
}

#[async_trait]
impl EvmNode for RefusesDuringPass {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.look(std::slice::from_ref(call)).await;
        self.inner.call(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        self.look(calls).await;
        self.inner.batch(calls).await
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.offered.notify_one();
        self.looked.notified().await;
        self.inner.broadcast(call).await
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_payment_refused_during_a_pass_leaves_no_pending_row() {
    let node = FakeNode::new();
    let slow =
        Arc::new(RefusesDuringPass { inner: Arc::clone(&node), ..RefusesDuringPass::default() });
    let clock = Arc::new(FakeClock::default());
    let cursors = Arc::new(MemoryCursorStore::new());
    let (adapter, signed) =
        signed_payment(&node, Arc::<RefusesDuringPass>::clone(&slow), cursors, &clock).await;
    node.on(
        Method::SendRawTransaction,
        Answer::refused("insufficient funds for gas * price + value"),
    );

    let events = FakeEventSink::new();
    let budget = Duration::from_secs(60);
    let pass = async {
        slow.offered.notified().await;
        adapter.sync(clock.deadline_in(budget), &events).await
    };
    let broadcast = async {
        let sent = adapter.broadcast(&signed).await;
        slow.refused.notify_one();
        sent
    };
    let (sent, synced) = tokio::join!(broadcast, pass);
    synced.expect("the pass syncs");
    assert!(matches!(sent, Err(ChainError::Rejected(_))), "the user is told it failed: {sent:?}");
    assert_eq!(adapter.in_flight(), 0, "and nothing follows it");
    for _ in 0..5 {
        clock.advance(Duration::from_hours(1));
        adapter.sync(clock.deadline_in(budget), &events).await.expect("a later pass syncs");
    }
    let mut about = events.drain();
    about.retain(
        |event| matches!(event, WalletEvent::TxDetected(record) if record.txid == signed.txid),
    );
    assert!(about.is_empty(), "a row nothing ever ends: {about:#?}");
}
