use std::time::Duration;

use jelly_core::{
    ChainAdapter as _, Deadline, ScriptKind, TokenId, TxOutcome,
    test_util::{FakeEventSink, assert_refused, stored_cases},
};

use super::common::{BUSY, Node, SECRET, USDT_SECRET, replay_usdt, request, watched_as};

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    let cases = stored_cases(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored"));
    assert_eq!(cases.len(), 12);
    for case in cases {
        let node = Node::new();
        case.restore(&*node.cursors).await;
        // The wallet it was recorded with.
        let (secret, version) = match case.name.as_str() {
            "history" => (USDT_SECRET, ScriptKind::TonV5r1),
            "v4r2" => (SECRET, ScriptKind::TonV4r2),
            _ => (SECRET, ScriptKind::TonV5r1),
        };
        node.state.lock().version = version;
        if case.name == "history" {
            replay_usdt(&node, TokenId::UsdtJetton);
        }
        let adapter = node.adapter_watching(watched_as(secret, version)).await;
        let events = FakeEventSink::new();
        if case.name == "history" {
            let progress = adapter.sync(Deadline::NEVER, &events).await.unwrap();
            assert!(progress.is_history_complete, "{case:?}");
            let has_comment = events
                .records()
                .iter()
                .any(|record| record.reference.as_deref() == Some("test comment"));
            assert!(has_comment, "{case:?} was read without the comments, so it is read again");
            continue;
        }
        assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let [sent] = events.detected().try_into().expect("the payment");
        assert_eq!(sent.outcome, TxOutcome::Unknown, "{case:?}");
        assert_eq!(node.state.lock().submissions.len(), 1, "it goes out again: {case:?}");

        node.clock.advance(Duration::from_secs(301));
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let [ended] = events.detected().try_into().expect("its end");
        assert_eq!((ended.txid, ended.asset, ended.amount), (sent.txid, sent.asset, sent.amount));
        assert_eq!(ended.outcome, TxOutcome::Failed, "{case:?}");
        adapter.build_tx(&request()).await.unwrap();
    }
}
