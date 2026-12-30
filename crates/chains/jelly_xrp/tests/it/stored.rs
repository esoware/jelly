use jelly_core::{
    ChainAdapter as _, Deadline, TxOutcome,
    test_util::{FakeEventSink, assert_refused, stored_cases},
};
use jelly_xrp::Method;

use super::common::{BUSY, Node, request, transaction};

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    let cases = stored_cases(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored"));
    assert_eq!(cases.len(), 8);
    for case in cases {
        let node = Node::new();
        case.restore(&*node.cursors).await;
        let adapter = node.adapter().await;
        let events = FakeEventSink::new();
        if case.name != "half_read" {
            assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
        }
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        // These releases read a history without its tags, so it is read again from its start.
        let read = &node.calls_to(Method::AccountTx)[0];
        assert_eq!((&read["ledger_index_min"], read.get("marker")), (&32_570.into(), None));
        if case.name != "half_read" {
            let [sent] = events.detected().try_into().expect("the payment");
            assert_eq!(sent.outcome, TxOutcome::Unknown, "{case:?}");
            node.state.lock().ledger = 90_000_001;
            node.state.lock().tx =
                Some(transaction(sent.txid.value(), "tesSUCCESS", 10_000_000, 7_999_990));
            adapter.sync(Deadline::NEVER, &events).await.unwrap();
            let [ended] = events.records().try_into().expect("its end");
            assert_eq!((ended.txid, ended.outcome), (sent.txid, TxOutcome::Success), "{case:?}");
        }
        adapter.build_tx(&request()).await.unwrap();
    }
}
