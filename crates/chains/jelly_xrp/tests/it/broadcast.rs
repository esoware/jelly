use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    ChainAdapter as _, ChainError, Deadline,
    test_util::{FakeEventSink, MemoryCursorStore},
};

use super::common::{Node, key, request, watched};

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

#[tokio::test]
async fn a_payment_no_endpoint_was_offered_is_dropped_and_never_sent() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    node.state.lock().is_unreachable = true;
    let refused = adapter.broadcast(&signed).await.unwrap_err();
    assert!(matches!(refused, ChainError::EndpointsDown { .. }), "{refused:?}");
    node.state.lock().is_unreachable = false;
    let restarted = node.adapter().await;
    for adapter in [&adapter, &restarted] {
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert!(sink.detected().is_empty());
        adapter.build_tx(&request()).await.unwrap();
    }
    assert!(node.state.lock().submissions.is_empty());
}
