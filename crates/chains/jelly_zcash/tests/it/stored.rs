use jelly_core::{
    ChainAdapter as _, Deadline, TxDirection, TxOutcome, TxRecord,
    test_util::{FakeEventSink, stored_cases},
};

use super::common::{HEIGHT, Node, request};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
/// A payment built here has to end before NU7, which starts at 3543405.
const BESIDE_NU7: u32 = 3_543_390;

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    let cases = stored_cases(STORED);
    assert_eq!(cases.len(), 6);
    for case in cases {
        let node = Node::new();
        node.state.lock().height = if case.name == "beside_nu7" { BESIDE_NU7 } else { HEIGHT };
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
