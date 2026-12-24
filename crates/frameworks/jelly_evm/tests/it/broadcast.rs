use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, Clock, CoreError, CursorBytes, CursorScope,
    CursorStore, HeldReservation, RawTx, RejectionKind, ReservationSlot, RetryPolicy, ScanAdvance,
    ScanStream, SignedTx, TxId, TxOutcome,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, RefusingCursorStore},
};
use jelly_evm::{Answered, EvmAdapter, EvmError, EvmNode, Method, RpcCall};
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::{
    Answer, ETH, ETHEREUM, FakeNode, GWEI, Harness, PEER, SIGNER, Setup, TEST_KEY, TIP, detail,
    fixture, key_material, payment, pinned, quantity, receipt_for, sheet, watched,
};

#[tokio::test]
async fn a_send_whose_sent_set_write_failed_never_leaves_and_frees_its_nonce() {
    let store = Arc::new(RefusingCursorStore::default());
    let node = FakeNode::new();
    let as_store: Arc<dyn CursorStore> = Arc::<RefusingCursorStore>::clone(&store);
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    let adapter =
        EvmAdapter::builder(ETHEREUM, Arc::<FakeNode>::clone(&node), as_store, clock).build();
    adapter.set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    node.always(Method::GetTransactionCount, Answer::ok(&quantity(12)));
    node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    node.always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")));
    let request = pinned(PEER, ETHEREUM.native(), ETH, 30 * GWEI, GWEI, 21_000);

    let unsigned = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    store.reservation_refusal().store(true, Ordering::SeqCst);
    assert!(adapter.broadcast(&signed).await.is_err(), "the write before sending failed");
    assert!(node.calls_to(Method::SendRawTransaction).is_empty(), "so the bytes never left");

    store.reservation_refusal().store(false, Ordering::SeqCst);
    let next = adapter.build_tx(&request).await.unwrap();
    assert_eq!(
        detail(&next.preview.details, "Nonce"),
        "12",
        "a transaction no node was ever sent cannot confirm, so its nonce is free"
    );
}

/// Stores nothing more once it has been asked to broadcast.
#[derive(Debug)]
struct StoreFailsOnSend {
    inner: Arc<FakeNode>,
    store: Arc<RefusingCursorStore>,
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
    let store = Arc::new(RefusingCursorStore::default());
    let failing = StoreFailsOnSend { inner: Arc::clone(&node), store: Arc::clone(&store) };
    let clock = Arc::new(FakeClock::default());
    let adapter = EvmAdapter::builder(ETHEREUM, Arc::new(failing), store, clock).build();
    adapter
        .set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)])
        .await
        .expect("the signer is watched");
    node.always(Method::GetTransactionCount, Answer::ok(&quantity(7)));
    node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    node.always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")));
    let unsigned = adapter.build_tx(&payment(PEER, 7)).await.expect("the payment builds");
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).expect("the payment signs");
    (node, adapter, signed)
}

/// The stored set still names it, so a pass after a restart would send it again.
#[tokio::test]
async fn a_refused_send_the_store_cannot_forget_stays_unresolved_and_followed() {
    let (node, adapter, signed) = signed_over_a_store_that_fails_on_send().await;
    node.on(Method::SendRawTransaction, Answer::refused("transaction underpriced"));
    let refused = adapter.broadcast(&signed).await;
    assert!(matches!(refused, Err(ChainError::Unresolved(_))), "{refused:?}");
    assert_eq!(adapter.in_flight(), 1);
}

#[tokio::test]
async fn a_retry_that_cannot_be_stored_leaves_the_earlier_attempt_unresolved() {
    let (node, adapter, signed) = signed_over_a_store_that_fails_on_send().await;
    node.on(Method::SendRawTransaction, Answer::Unreachable);
    adapter.broadcast(&signed).await.expect_err("the outcome is unknown");
    let retried = adapter.broadcast(&signed).await;
    assert!(matches!(retried, Err(ChainError::Unresolved(_))), "{retried:?}");
    assert_eq!(node.calls_to(Method::SendRawTransaction).len(), 1);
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
    let mut setup = Setup::default();
    setup.config.reservation_ttl = Duration::from_secs(1);
    let harness = Harness::signer(setup, 7).await;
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
    assert_eq!(harness.adapter.broadcast(&signed).await.unwrap(), signed.txid);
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
async fn a_send_the_network_accepts_answers_with_the_id_of_the_bytes_that_were_signed() {
    let (harness, signed) = signed().await;
    harness
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));

    let id = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(id.value(), signed.txid.value());
    assert_eq!(id.chain(), ChainId::Ethereum);
    assert_eq!(harness.node.calls_to(Method::SendRawTransaction).len(), 1, "exactly one attempt");
}

#[tokio::test]
async fn an_endpoint_that_echoes_another_hash_does_not_get_to_name_the_transaction() {
    let (harness, signed) = signed().await;
    let invented = format!("0x{}", "ab".repeat(32));
    assert_ne!(invented, signed.txid.value());
    harness.node.on(Method::SendRawTransaction, Answer::ok(&format!("\"{invented}\"")));

    let id = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(id.value(), signed.txid.value(), "the id is the one this build computed");
    assert_eq!(harness.adapter.in_flight(), 1, "the send is still followed under its own id");

    let stored = harness.stored_sent_set().await.expect("a stored set");
    let text = stored.with_bytes(|bytes| String::from_utf8(bytes.to_vec())).unwrap();
    assert!(text.contains(&signed.txid.value().to_ascii_lowercase()), "{text}");
    assert!(!text.contains(&invented), "{text}");
}

#[tokio::test]
async fn the_sent_set_is_written_before_the_bytes_go_out() {
    let (harness, signed) = signed().await;
    assert_eq!(
        harness.stored_sent_set().await,
        None,
        "a build that has not been sent is not persisted"
    );

    harness
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    harness.adapter.broadcast(&signed).await.unwrap();

    let stored = harness.stored_sent_set().await.expect("a stored set");
    let text = stored.with_bytes(|bytes| String::from_utf8(bytes.to_vec())).unwrap();
    assert!(text.contains(&signed.txid.value().to_ascii_lowercase()), "{text}");
    assert!(text.contains("\"nonce\":7"), "{text}");
}

#[tokio::test]
async fn a_transaction_the_network_already_has_is_a_send_that_landed() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::refused("already known"));

    let id = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(id.value(), signed.txid.value(), "the id is derived from the bytes either way");
    assert_eq!(
        harness.adapter.in_flight(),
        1,
        "a landed transaction keeps its slot and is watched"
    );
}

#[tokio::test]
async fn a_refusal_the_node_is_sure_of_releases_the_nonce_slot() {
    for message in [
        "nonce too low: address 0xab, tx: 3 state: 5",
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

#[tokio::test]
async fn a_nonce_gap_refusal_releases_the_nonce_slot() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::refused("nonce too high"));

    let error = harness.adapter.broadcast(&signed).await.expect_err("a gap");
    let ChainError::Rejected(ref rejection) = error else {
        panic!("unexpected {error:?}");
    };
    assert_eq!(rejection.kind, RejectionKind::NonceTooHigh);
    assert_eq!(rejection.retry, RetryPolicy::DidNotLand);
    assert_eq!(
        harness.adapter.in_flight(),
        0,
        "a refusal that says the transaction is in no mempool leaves no slot to hold"
    );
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
    harness.adapter.broadcast(&second).await.expect_err("a gap");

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
    harness.node.on(Method::SendRawTransaction, Answer::Unreachable);

    let error = harness.adapter.broadcast(&signed).await.expect_err("nothing answered");
    assert!(
        matches!(error, ChainError::Unresolved(ref source)
            if matches!(**source, ChainError::EndpointsDown { .. })),
        "{error:?}"
    );
    assert_eq!(harness.adapter.in_flight(), 1, "a transport failure is not a refusal");
}

#[tokio::test]
async fn an_ambiguous_send_remains_retryable_after_its_reservation_is_restored() {
    let (harness, signed) = signed().await;
    harness.node.on(Method::SendRawTransaction, Answer::Unreachable);
    harness.adapter.broadcast(&signed).await.expect_err("the outcome is unknown");
    harness
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    assert_eq!(harness.adapter.broadcast(&signed).await.unwrap(), signed.txid);

    let stored =
        harness.stored_sent_set().await.expect("the reservation survived the ambiguous send");
    let restored = Harness::new(Setup::default());
    restored.seed_sent_set(stored).await;
    restored.watch(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    restored
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    assert_eq!(restored.adapter.broadcast(&signed).await.unwrap(), signed.txid);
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
    harness.node.on(Method::SendRawTransaction, Answer::Unreachable);
    harness.adapter.broadcast(&signed).await.expect_err("the outcome is unknown");

    harness
        .node
        .on(Method::SendRawTransaction, Answer::refused("nonce too low: next nonce 8, tx nonce 7"));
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

/// The first endpoint asked to broadcast answers only once `released`. Any later one takes the
/// bytes at once, and their block lands before the first one looks at them.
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
                let refusal = Answer::refused("nonce too low: next nonce 8, tx nonce 7");
                self.inner.on(Method::SendRawTransaction, refusal);
            }
        }
        self.inner.broadcast(call).await
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_send_a_pass_resent_during_its_broadcast_is_still_followed() {
    let node = FakeNode::new();
    node.quiet(&sheet(5 * ETH));
    node.always(Method::GetTransactionCount, Answer::ok(&quantity(7)));
    node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    node.always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")));
    node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    node.always(Method::GetTransactionByHash, Answer::ok("null"));
    let slow = Arc::new(SlowFirstSend { inner: Arc::clone(&node), ..SlowFirstSend::default() });
    let clock = Arc::new(FakeClock::default());
    let adapter = EvmAdapter::builder(
        ETHEREUM,
        Arc::<SlowFirstSend>::clone(&slow),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
    )
    .build();
    adapter.set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&payment(PEER, 7)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    node.always(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));

    let pass = async {
        slow.asked.notified().await;
        let events = FakeEventSink::new();
        let budget = Duration::from_secs(60);
        let _ = timeout(budget, adapter.sync(clock.deadline_in(budget), &events)).await;
        slow.released.notify_one();
    };
    let (sent, ()) = tokio::join!(adapter.broadcast(&signed), pass);
    assert!(
        !matches!(sent, Err(ChainError::Rejected(_))),
        "the bytes are in a block, so the user must not be told to send again: {sent:?}"
    );
    assert_eq!(adapter.in_flight(), 1, "the send is followed to its receipt");
}

/// The first reservation is stored only once `released`.
#[derive(Debug, Default)]
struct SlowFirstReservation {
    inner: MemoryCursorStore,
    has_asked: AtomicBool,
    asked: Notify,
    released: Notify,
}

#[async_trait]
impl CursorStore for SlowFirstReservation {
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        self.inner.load_scans(scopes, streams).await
    }

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        self.inner.load_reservations(scopes, slots).await
    }

    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        self.inner.advance(scope, stream, cursor).await
    }

    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError> {
        if !self.has_asked.swap(true, Ordering::SeqCst) {
            self.asked.notify_one();
            self.released.notified().await;
        }
        self.inner.reserve(scope, slot, payload).await
    }

    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        self.inner.reserve_all(reservations).await
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_pass_never_sends_a_payment_whose_reservation_is_not_stored_yet() {
    let node = FakeNode::new();
    node.quiet(&sheet(5 * ETH));
    node.always(Method::GetTransactionCount, Answer::ok(&quantity(7)));
    node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    node.always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")));
    node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    node.always(Method::GetTransactionByHash, Answer::ok("null"));
    let store = Arc::new(SlowFirstReservation::default());
    let clock = Arc::new(FakeClock::default());
    let adapter = EvmAdapter::builder(
        ETHEREUM,
        Arc::<FakeNode>::clone(&node),
        Arc::<SlowFirstReservation>::clone(&store),
        Arc::<FakeClock>::clone(&clock),
    )
    .build();
    adapter.set_watch_set(&[watched(7, ChainId::Ethereum, SIGNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&payment(PEER, 7)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(TEST_KEY)]).unwrap();
    node.always(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));

    let pass = async {
        store.asked.notified().await;
        let events = FakeEventSink::new();
        let budget = Duration::from_secs(60);
        let _ = timeout(budget, adapter.sync(clock.deadline_in(budget), &events)).await;
        let sent = node.calls_to(Method::SendRawTransaction).len();
        store.released.notify_one();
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
