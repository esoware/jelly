use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, Clock as _, CursorScope, CursorStore as _, RawTx,
    RejectionKind, ReservationSlot, RetryPolicy, SignedTx, TxId,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, endpoint},
};
use jelly_net::NetError;
use jelly_solana::{
    Answered, BroadcastReply, Method, RpcCall, SolanaAdapter, SolanaConfig, SolanaNode,
};
use serde_json::json;

use crate::common::{
    self, Answer, FakeNode, Harness, OWNER, PEER, native, owner_key, request, sent, statuses,
    stock_usdc, usdc, watched,
};

const BEHIND: &str = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32002,
    "message":"Transaction simulation failed: Blockhash not found",
    "data":{"err":"BlockhashNotFound","logs":[]}}}"#;

async fn deliver(harness: &Harness) -> Result<SignedTx, ChainError> {
    let unsigned =
        harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).expect("the owner signs");
    let txid = harness.adapter.broadcast(&signed).await?;
    assert_eq!(txid, signed.txid, "an accepted broadcast reports its own signature");
    Ok(signed)
}

const fn rejection(error: &ChainError) -> Option<(RejectionKind, RetryPolicy)> {
    let ChainError::Rejected(ref rejection) = *error else { return None };
    Some((rejection.kind, rejection.retry))
}

#[tokio::test]
async fn an_accepted_transaction_reports_the_signature_of_its_own_bytes() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    harness.node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));

    let txid = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(txid, signed.txid);
    assert_eq!(harness.adapter.in_flight(), 1, "the send is followed up");
}

#[tokio::test]
async fn a_node_that_echoes_another_signature_is_not_believed() {
    let harness = Harness::priced().await;
    harness.node.always(
        Method::SendTransaction,
        Answer::ok(&json!("4vJ9JU1bJJE96FWSJKvHsmmFADCg4gpZQff4P3bkLKi")),
    );
    let error = deliver(&harness).await.expect_err("a foreign signature");
    assert!(
        matches!(error, ChainError::Unresolved(ref source)
            if matches!(**source, ChainError::Rpc(_))),
        "{error}"
    );
    assert_eq!(harness.adapter.in_flight(), 1, "the outcome is unknown, so it is still followed");
}

#[tokio::test]
async fn a_transaction_the_network_already_has_counts_as_sent() {
    let harness = Harness::priced().await;
    harness
        .node
        .always(Method::SendTransaction, Answer::preflight(&json!("AlreadyProcessed"), &[]));
    deliver(&harness).await.expect("a transaction the network has is a success");
    assert_eq!(harness.adapter.in_flight(), 1);
}

#[tokio::test]
async fn bug_a_transaction_the_network_already_has_counts_as_sent_by_the_message_alone() {
    let harness = Harness::priced().await;
    harness.node.always(
        Method::SendTransaction,
        Answer::refused(
            -32002,
            "Transaction simulation failed: This transaction has already been processed",
        ),
    );
    deliver(&harness).await.expect("a refusal that says the payment landed invites no second one");
    assert_eq!(harness.adapter.in_flight(), 1, "the send is followed up");
}

#[tokio::test]
async fn identical_payments_reviewed_side_by_side_are_two_transactions_at_one_fee() {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 50_000_000, true);
    for asset in [native(), usdc()] {
        let payment = request(PEER, asset, 1_000);
        let mut txids = Vec::new();
        for _ in 0..3 {
            let quote = harness.adapter.quote_fee(&payment).await.unwrap();
            let unsigned = harness.adapter.build_tx(&payment).await.unwrap();
            assert_eq!(unsigned.preview.fee, quote.fee, "{asset:?}");
            let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
            let again = harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
            assert_eq!(signed.txid, again.txid, "{asset:?}: one review is one transaction");
            assert!(!txids.contains(&signed.txid), "{asset:?}: {txids:?}");
            txids.push(signed.txid);
        }
    }
}

#[tokio::test]
async fn a_preflight_refusal_keeps_its_log_line_and_is_not_followed() {
    for (failure, expected) in [
        (json!("BlockhashNotFound"), (RejectionKind::StaleReference, RetryPolicy::DidNotLand)),
        (
            json!({ "InstructionError": [2, { "Custom": 1 }] }),
            (RejectionKind::Reverted, RetryPolicy::FinalEverywhere),
        ),
        (
            json!({ "InsufficientFundsForRent": { "account_index": 1 } }),
            (RejectionKind::Dust, RetryPolicy::FinalEverywhere),
        ),
        (
            json!("SomethingTheRuntimeAddedLater"),
            (RejectionKind::Unclassified, RetryPolicy::DidNotLand),
        ),
    ] {
        let harness = Harness::priced().await;
        let refused = Answer::preflight(&failure, &["Program log: Error: insufficient funds"]);
        harness.node.always(Method::SendTransaction, refused);
        let error = deliver(&harness).await.expect_err("a refusal");
        assert_eq!(rejection(&error), Some(expected), "{failure}");
        assert!(error.to_string().contains("insufficient funds"), "{failure}: {error}");
        assert_eq!(harness.adapter.in_flight(), 0, "{failure}");
    }
}

/// As Agave refuses a message version it no longer takes, before it forwards anything.
#[tokio::test]
async fn bug_a_send_refused_as_invalid_params_is_refused_and_not_followed() {
    let harness = Harness::priced().await;
    let message = "invalid transaction: Transaction version is unsupported";
    harness.node.always(Method::SendTransaction, Answer::refused(-32602, message));
    let error = deliver(&harness).await.expect_err("a refusal");
    let expected = (RejectionKind::Unclassified, RetryPolicy::DidNotLand);
    assert_eq!(rejection(&error), Some(expected), "{error}");
    assert_eq!(harness.adapter.in_flight(), 0, "nothing was forwarded");
}

#[tokio::test]
async fn an_endpoint_that_never_answered_leaves_the_outcome_unknown() {
    let harness = Harness::priced().await;
    harness.node.always(Method::SendTransaction, Answer::Lost);
    let error = deliver(&harness).await.expect_err("no answer");
    assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
    assert_eq!(harness.adapter.in_flight(), 1, "unknown is not failed");
    assert_eq!(harness.node.count(Method::SendTransaction), 1, "one attempt, one endpoint");
}

#[tokio::test]
async fn bug_a_payment_no_endpoint_was_offered_is_dropped_and_never_sent() {
    let harness = Harness::priced().await;
    harness.node.always(Method::SendTransaction, Answer::Unreachable);
    let error = deliver(&harness).await.expect_err("no endpoint is up");
    assert!(matches!(error, ChainError::EndpointsDown { .. }), "{error}");
    assert_eq!(harness.adapter.in_flight(), 0);

    harness.node.forget_calls();
    let restarted = Harness::over(SolanaConfig::default(), Arc::clone(&harness.cursors));
    restarted.node.priced();
    restarted.watch_owner().await.unwrap();
    for harness in [&harness, &restarted] {
        harness.sync().await.unwrap();
        assert_eq!(harness.node.count(Method::SendTransaction), 0);
        assert!(harness.records().is_empty());
    }
}

#[tokio::test]
async fn a_node_that_is_behind_is_a_host_failure_rather_than_a_refusal() {
    let harness = Harness::priced().await;
    harness
        .node
        .always(Method::SendTransaction, Answer::refused(-32005, "Node is behind by 500 slots"));
    let error = deliver(&harness).await.expect_err("a host failure");
    assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
    assert_eq!(harness.adapter.in_flight(), 1, "the outcome is unknown");
}

#[tokio::test]
async fn a_signed_transaction_from_another_chain_never_reaches_an_endpoint() {
    let harness = Harness::priced().await;
    let foreign = SignedTx {
        raw: RawTx::from_bytes(vec![1, 2, 3]),
        txid: TxId::new(ChainId::Ethereum, "0xabc"),
    };
    let error = harness.adapter.broadcast(&foreign).await.expect_err("another chain");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error}");
    assert_eq!(harness.node.count(Method::SendTransaction), 0);
}

#[tokio::test]
async fn a_first_attempt_asks_the_node_to_simulate_it() {
    let harness = Harness::priced().await;
    harness.node.always(Method::SendTransaction, Answer::Lost);
    deliver(&harness).await.expect_err("no endpoint answered");
    let call = harness.node.calls_to(Method::SendTransaction).into_iter().next().expect("a send");
    assert!(call.contains(r#""skipPreflight":false"#), "{}", call.params);
    assert!(call.contains(r#""encoding":"base64""#), "{}", call.params);
    assert!(!call.contains("maxRetries"), "the node keeps forwarding: {}", call.params);
}

/// The caller was told the send failed, so a payment the user makes in its place would land
/// beside it.
#[tokio::test]
async fn a_send_whose_record_could_not_be_written_is_never_sent_later() {
    let node = FakeNode::new();
    node.priced();
    let clock = Arc::new(FakeClock::default());
    let store = Arc::new(MemoryCursorStore::default());
    let adapter = SolanaAdapter::new(
        Arc::<FakeNode>::clone(&node),
        Arc::<MemoryCursorStore>::clone(&store),
        Arc::<FakeClock>::clone(&clock),
        Vec::new(),
        None,
        SolanaConfig::default(),
    );
    adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));

    store.reservation_refusal().store(true, Ordering::SeqCst);
    adapter.broadcast(&signed).await.expect_err("the send could not be recorded");
    assert_eq!(node.count(Method::SendTransaction), 0, "the bytes did not leave");

    node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    adapter.sync(clock.deadline_in(Duration::from_secs(60)), &FakeEventSink::new()).await.unwrap();
    assert_eq!(
        node.count(Method::SendTransaction),
        0,
        "a send the caller was told failed was broadcast by a later pass"
    );
}

/// A plain error frees the coins of a send, so it has to mean that no node has it.
mod after_an_earlier_attempt {
    use super::*;

    #[tokio::test]
    async fn a_retry_that_cannot_be_recorded_is_unresolved() {
        let node = FakeNode::new();
        node.priced();
        let store = Arc::new(MemoryCursorStore::default());
        let adapter = SolanaAdapter::new(
            Arc::<FakeNode>::clone(&node),
            Arc::<MemoryCursorStore>::clone(&store),
            Arc::new(FakeClock::default()),
            Vec::new(),
            None,
            SolanaConfig::default(),
        );
        adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
        let unsigned = adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
        node.always(Method::SendTransaction, Answer::Lost);
        adapter.broadcast(&signed).await.unwrap_err();

        store.reservation_refusal().store(true, Ordering::SeqCst);
        let error = adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
    }

    #[tokio::test]
    async fn a_retry_of_a_send_that_has_settled_is_unresolved() {
        let harness = Harness::priced().await;
        let signed = sent(&harness, &request(PEER, native(), 1_000)).await;
        let landed = statuses(&[Some((common::SLOT, "confirmed", false))]);
        harness.node.always(Method::GetSignatureStatuses, Answer::ok(&landed));
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 0);

        let error = harness.adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
    }
}

#[tokio::test]
async fn a_refused_send_that_cannot_be_dropped_from_the_store_is_unresolved_and_followed() {
    let node = Arc::new(FullDisk { inner: FakeNode::new(), store: Arc::default() });
    node.inner.priced();
    let adapter = SolanaAdapter::new(
        Arc::<FullDisk>::clone(&node),
        Arc::<MemoryCursorStore>::clone(&node.store),
        Arc::new(FakeClock::default()),
        Vec::new(),
        None,
        SolanaConfig::default(),
    );
    adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
    let unsigned = adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();

    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
    assert_eq!(adapter.in_flight(), 1, "a pass finds out what became of it");
}

#[derive(Debug)]
struct FullDisk {
    inner: Arc<FakeNode>,
    store: Arc<MemoryCursorStore>,
}

#[async_trait]
impl SolanaNode for FullDisk {
    async fn call(&self, call: &RpcCall) -> Result<Answered, NetError> {
        self.inner.call(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        self.inner.batch(calls).await
    }

    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
        self.inner.archive(calls).await
    }

    async fn broadcast(&self, _call: &RpcCall) -> Result<BroadcastReply, NetError> {
        self.store.reservation_refusal().store(true, Ordering::SeqCst);
        BroadcastReply::read(&endpoint(), BEHIND)
    }
}

mod overlapping_pass {
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;

    /// Holds a send's first attempt until released, then refuses it. Every other call, a resend
    /// included, reaches the scripted node.
    #[derive(Debug)]
    struct SlowRefusal {
        inner: Arc<FakeNode>,
        entered: Notify,
        release: Notify,
    }

    #[async_trait]
    impl SolanaNode for SlowRefusal {
        async fn call(&self, call: &RpcCall) -> Result<Answered, NetError> {
            self.inner.call(call).await
        }

        async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
            self.inner.batch(calls).await
        }

        async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
            self.inner.archive(calls).await
        }

        async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, NetError> {
            let is_first_attempt = call.params().get().contains(r#""skipPreflight":false"#);
            if is_first_attempt {
                self.entered.notify_one();
                self.release.notified().await;
                return BroadcastReply::read(&endpoint(), BEHIND);
            }
            self.inner.broadcast(call).await
        }
    }

    #[tokio::test]
    async fn a_pass_never_resends_a_send_whose_first_attempt_is_still_out() {
        let node = FakeNode::new();
        node.priced();
        let held = Arc::new(SlowRefusal {
            inner: Arc::clone(&node),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let clock = Arc::new(FakeClock::default());
        let adapter = SolanaAdapter::new(
            Arc::<SlowRefusal>::clone(&held),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
            Vec::new(),
            None,
            SolanaConfig::default(),
        );
        adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
        let unsigned = adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
        node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
        node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));

        let events = FakeEventSink::new();
        let deadline = clock.deadline_in(Duration::from_secs(60));
        let overlapping = async {
            held.entered.notified().await;
            let progress = adapter.sync(deadline, &events).await;
            held.release.notify_one();
            progress
        };
        let (sent, progress) = tokio::join!(adapter.broadcast(&signed), overlapping);
        progress.unwrap();

        assert_eq!(node.count(Method::SendTransaction), 0, "the pass resent it");
        let refused = sent.expect_err("the first attempt was refused");
        let expected = (RejectionKind::StaleReference, RetryPolicy::DidNotLand);
        assert_eq!(rejection(&refused), Some(expected), "{refused}");
        assert_eq!(adapter.in_flight(), 0, "no node has it");
    }

    #[derive(Debug)]
    struct HeldHistory {
        inner: Arc<FakeNode>,
        entered: Notify,
        release: Notify,
    }

    #[async_trait]
    impl SolanaNode for HeldHistory {
        async fn call(&self, call: &RpcCall) -> Result<Answered, NetError> {
            self.inner.call(call).await
        }

        async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
            if calls[0].method() == Method::GetSignaturesForAddress {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.batch(calls).await
        }

        async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
            self.inner.archive(calls).await
        }

        async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, NetError> {
            self.inner.broadcast(call).await
        }
    }

    #[tokio::test]
    async fn a_payment_leaves_while_a_pass_waits_on_a_request() {
        let node = FakeNode::new();
        node.priced();
        let held = Arc::new(HeldHistory {
            inner: Arc::clone(&node),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let clock = Arc::new(FakeClock::default());
        let adapter = SolanaAdapter::new(
            Arc::<HeldHistory>::clone(&held),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
            Vec::new(),
            None,
            SolanaConfig::default(),
        );
        adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
        let paying = async {
            held.entered.notified().await;
            let sent = timeout(Duration::from_secs(5), async {
                let payment = request(PEER, native(), 1_000);
                let discarded = adapter.build_tx(&payment).await.unwrap();
                adapter.pending_tracker().unwrap().discard(&discarded).await.unwrap();
                let unsigned = adapter.build_tx(&payment).await.unwrap();
                let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
                node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
                adapter.broadcast(&signed).await.unwrap();
            })
            .await;
            held.release.notify_one();
            sent
        };
        let events = FakeEventSink::new();
        let deadline = clock.deadline_in(Duration::from_secs(60));
        let (progress, sent) = tokio::join!(adapter.sync(deadline, &events), paying);
        sent.expect("the pass holds nothing a payment needs");
        progress.unwrap();
        assert_eq!(node.count(Method::SendTransaction), 1);
        assert_eq!(adapter.in_flight(), 1);
    }
}

#[tokio::test]
async fn a_send_is_persisted_as_sent_even_when_no_endpoint_answers() {
    let harness = Harness::priced().await;
    harness.node.always(Method::SendTransaction, Answer::Lost);
    let before = harness.cursors.reserve_count();
    deliver(&harness).await.expect_err("no endpoint answered");
    assert!(harness.cursors.reserve_count() > before, "the send was reserved");
    let blob = harness
        .cursors
        .load_reservation(CursorScope::Address(7), ReservationSlot::SolanaSends)
        .await
        .unwrap()
        .expect("a stored blob");
    let text = blob.with_bytes(|bytes| String::from_utf8(bytes.to_vec())).unwrap();
    assert!(text.contains(r#""pending":[{"signature""#), "{text}");
}
