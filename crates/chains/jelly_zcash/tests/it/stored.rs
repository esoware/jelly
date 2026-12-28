use std::sync::Arc;

use jelly_core::{
    ChainAdapter as _, Deadline, SendAmount, TxDirection, TxOutcome, TxRecord, TxRequest,
    test_util::{FakeEventSink, record_stored, stored_cases},
};

use super::common::{Node, key, request};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
/// The coin the payments spend came in below it.
const HEIGHT: u32 = 3_514_158;
/// A payment built here has to end before NU7, which starts at 3543405.
const BESIDE_NU7: u32 = 3_543_390;

fn node_at(height: u32) -> Arc<Node> {
    let node = Node::at(HEIGHT);
    node.state.lock().height = height;
    node
}

async fn sent(height: u32, request: &TxRequest) -> Arc<Node> {
    let node = node_at(height);
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect("the pass completes");
    let unsigned = adapter.build_tx(request).await.expect("it builds");
    let signed = adapter.sign_tx(&unsigned, &[key()]).expect("it signs");
    adapter.broadcast(&signed).await.expect("it goes out");
    node
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let sent_max = TxRequest { amount: SendAmount::Max, ..request() };
    let payment = sent(HEIGHT, &request()).await;
    let max = sent(HEIGHT, &sent_max).await;
    let beside_nu7 = sent(BESIDE_NU7, &request()).await;
    let cases = [
        ("payment", &*payment.cursors),
        ("max", &max.cursors),
        ("beside_nu7", &beside_nu7.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let node = node_at(if case.name == "beside_nu7" { BESIDE_NU7 } else { HEIGHT });
        case.restore(&*node.cursors).await;
        let adapter = node.adapter().await;
        let events = FakeEventSink::new();
        adapter.quote_fee(&request()).await.expect_err("its coin is held");
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let is_sent = |record: &TxRecord| record.direction == TxDirection::Outgoing;
        let first = events.detected();
        let sent = first.iter().find(|record| is_sent(record)).expect("the payment");
        assert_eq!(sent.outcome, TxOutcome::Unknown, "{case:?}");
        assert_eq!(node.state.lock().submissions.len(), 1, "it goes out again: {case:?}");

        node.state.lock().height += 200;
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let second = events.records();
        let ended = second.iter().find(|record| is_sent(record)).expect("its end");
        assert_eq!((&ended.txid, ended.amount), (&sent.txid, sent.amount));
        assert_eq!(ended.outcome, TxOutcome::Failed, "{case:?}");
        adapter.build_tx(&request()).await.unwrap();
    }
}
