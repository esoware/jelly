use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, Deadline,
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
