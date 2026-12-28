use std::sync::Arc;

use jelly_core::{
    ChainAdapter as _, Deadline, SendAmount, TxOutcome, TxRequest,
    test_util::{FakeEventSink, assert_refused, record_stored, stored_cases},
};
use jelly_xrp::Method;
use serde_json::json;

use super::common::{BUSY, Node, OWNER, deletion, key, request, transaction};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");

async fn sent(request: &TxRequest) -> Arc<Node> {
    let node = Node::new();
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect("the pass completes");
    let unsigned = adapter.build_tx(request).await.expect("it builds");
    let signed = adapter.sign_tx(&unsigned, &[key()]).expect("it signs");
    adapter.broadcast(&signed).await.expect("it goes out");
    node
}

/// A pass reads three pages of a history.
async fn half_read() -> Arc<Node> {
    let node = Node::new();
    let page = |seq: u32| {
        json!({"account":OWNER,"validated":true,"ledger_index_min":0,
            "ledger_index_max":90_000_000,"transactions":[],
            "marker":{"ledger":80_000_000,"seq":seq}})
    };
    node.state.lock().pages.extend((1..=4).map(page));
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect("the pass completes");
    node
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let sent_max = TxRequest { amount: SendAmount::Max, ..request() };
    let (payment, max) = (sent(&request()).await, sent(&sent_max).await);
    let (deletion, half_read) = (sent(&deletion()).await, half_read().await);
    let cases = [
        ("payment", &*payment.cursors),
        ("max", &max.cursors),
        ("deletion", &deletion.cursors),
        ("half_read", &half_read.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let node = Node::new();
        case.restore(&*node.cursors).await;
        let adapter = node.adapter().await;
        let events = FakeEventSink::new();
        // Both read it without the tags.
        let is_read_again = ["0.4.0", "0.5.0"].contains(&case.release.as_str());
        if case.name == "half_read" {
            adapter.sync(Deadline::NEVER, &events).await.unwrap();
            let read = &node.calls_to(Method::AccountTx)[0];
            assert_eq!(read["marker"]["ledger"] == 80_000_000, !is_read_again, "{case:?}");
            adapter.build_tx(&request()).await.unwrap();
            continue;
        }
        assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let [sent] = events.detected().try_into().expect("the payment");
        assert_eq!(sent.outcome, TxOutcome::Unknown, "{case:?}");
        assert_eq!(!node.calls_to(Method::AccountTx).is_empty(), is_read_again, "{case:?}");

        let validated = transaction(sent.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990);
        node.state.lock().ledger = 90_000_001;
        node.state.lock().tx = Some(validated);
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let ended = events.detected();
        assert!(
            ended
                .iter()
                .any(|record| record.txid == sent.txid && record.outcome == TxOutcome::Success),
            "{case:?}: {ended:?}"
        );
        adapter.build_tx(&request()).await.unwrap();
    }
}
