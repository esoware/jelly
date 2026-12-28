use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, Deadline, ErrorCode,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, assert_refused},
};
use jelly_xrp::{Method, XrpAdapter, XrpError, XrpNode};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::common::{BUSY, Node, key, request, watched};

/// Keeps the first history read waiting until it is let go.
#[derive(Debug)]
struct HeldHistory {
    node: Arc<Node>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl XrpNode for HeldHistory {
    async fn call(&self, method: Method, params: Value) -> Result<Value, XrpError> {
        if method == Method::AccountTx {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.node.call(method, params).await
    }

    async fn broadcast(&self, blob: &str, should_fail_hard: bool) -> Result<Value, XrpError> {
        self.node.broadcast(blob, should_fail_hard).await
    }
}

#[tokio::test]
async fn bug_a_payment_leaves_while_a_pass_waits_on_a_request() {
    let node = Node::new();
    let held = Arc::new(HeldHistory {
        node: Arc::clone(&node),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let adapter = XrpAdapter::new(
        Arc::<HeldHistory>::clone(&held),
        Arc::<MemoryCursorStore>::clone(&node.cursors),
        Arc::<FakeClock>::clone(&node.clock),
    );
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let paying = async {
        held.entered.notified().await;
        let sent = timeout(Duration::from_secs(5), async {
            let discarded = adapter.build_tx(&request()).await.unwrap();
            adapter.pending_tracker().unwrap().discard(&discarded).await.unwrap();
            let unsigned = adapter.build_tx(&request()).await.unwrap();
            let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
            adapter.broadcast(&signed).await.unwrap();
        })
        .await;
        held.release.notify_one();
        sent
    };
    let events = FakeEventSink::new();
    let (progress, sent) = tokio::join!(adapter.sync(Deadline::NEVER, &events), paying);
    sent.expect("the pass holds nothing a payment needs");
    progress.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 1);
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
}

#[tokio::test]
async fn a_send_whose_record_could_not_be_written_is_never_sent_later() {
    let node = Node::new();
    let cursors = Arc::new(MemoryCursorStore::default());
    let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    cursors.reservation_refusal().store(true, Ordering::SeqCst);
    let refusal = adapter.broadcast(&signed).await.unwrap_err();
    assert_eq!(refusal.code(), ErrorCode::Storage, "{refusal:?}");
    cursors.reservation_refusal().store(false, Ordering::SeqCst);
    assert!(node.state.lock().submissions.is_empty());
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    let submissions = node.state.lock().submissions.len();
    assert_eq!(
        submissions, 0,
        "expected a payment whose broadcast failed with {refusal:?} before reaching the network \
         to stay unsent, but the next sync submitted it {submissions} time(s)"
    );
}

#[tokio::test]
async fn bug_a_send_stored_by_a_write_that_reported_a_failure_never_goes_out() {
    let node = Node::new();
    let cursors = Arc::new(MemoryCursorStore::default());
    let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    cursors.lost_answer().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::Storage, "{error:?}");

    let restarted = node.adapter_over(cursors);
    restarted.set_watch_set(&[watched()]).await.unwrap();
    restarted.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert!(node.state.lock().submissions.is_empty(), "the user was told that nothing was sent");
}

#[tokio::test]
async fn bug_a_broadcast_stopped_by_a_failed_write_stops_blocking_the_account() {
    let node = Node::new();
    let cursors = Arc::new(MemoryCursorStore::default());
    let adapter = node.adapter_over(Arc::<MemoryCursorStore>::clone(&cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    cursors.reservation_refusal().store(true, Ordering::SeqCst);
    let error = adapter.broadcast(&signed).await.unwrap_err();
    assert!(!matches!(error, ChainError::Unresolved(_)), "{error:?}");
    cursors.reservation_refusal().store(false, Ordering::SeqCst);
    let next = adapter.build_tx(&request()).await;
    assert!(
        next.is_ok(),
        "expected a payment that was never submitted to stop blocking the account after \
         {error:?}, but building it again failed with {next:?}"
    );
}
