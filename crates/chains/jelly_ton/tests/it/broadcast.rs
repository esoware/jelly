use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, Deadline, ScriptKind,
    test_util::{ControlledCursorStore, FakeClock, FakeEventSink, assert_refused},
};
use jelly_net::PublicLink;
use jelly_ton::{Method, TonAdapter, TonError, TonNode};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::common::{Node, USDT_OWNER, USDT_SECRET, key, request, watched, watched_as};

/// Keeps the reads of one account waiting until they are let go.
#[derive(Debug)]
struct HeldAccount {
    node: Arc<Node>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl TonNode for HeldAccount {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError> {
        if params["address"] == USDT_OWNER {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.node.call(method, params).await
    }

    async fn broadcast(&self, boc: &str) -> Result<(), TonError> {
        self.node.state.lock().submissions.push(boc.to_owned());
        Ok(())
    }

    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError> {
        self.node.metadata(link).await
    }
}

#[tokio::test]
async fn bug_a_payment_leaves_while_a_pass_waits_on_a_request() {
    let node = Node::new();
    let held = Arc::new(HeldAccount {
        node: Arc::clone(&node),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = TonAdapter::new(
        Arc::<HeldAccount>::clone(&held),
        Arc::<ControlledCursorStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&node.clock),
        Vec::new(),
    );
    let mut other = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    other.id = 2;
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    let paying = async {
        held.entered.notified().await;
        let scan_reads = cursors.scan_read_count();
        let sent = timeout(Duration::from_secs(5), async {
            let discarded = adapter.build_tx(&request()).await.unwrap();
            adapter.pending_tracker().unwrap().discard(&discarded).await.unwrap();
            let unsigned = adapter.build_tx(&request()).await.unwrap();
            let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
            adapter.broadcast(&signed).await
        })
        .await;
        held.release.notify_one();
        // The engine takes a read of the cursor as the start of a pass, and counts lost rows since.
        assert_eq!(cursors.scan_read_count(), scan_reads, "only a pass reads the cursor");
        sent
    };
    let events = FakeEventSink::new();
    let (progress, sent) = tokio::join!(adapter.sync(Deadline::NEVER, &events), paying);
    sent.expect("the pass holds nothing a payment needs").unwrap();
    progress.unwrap();
    {
        // The pass came to the address after the payment left, and sent it again.
        let submissions = &node.state.lock().submissions;
        assert!(submissions.iter().all(|boc| *boc == submissions[0]), "{submissions:?}");
    }
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "Wait for the pending TON payment to finish before sending again.",
    );
}
