use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainAdapter as _, Deadline, ScriptKind, SendAmount, TokenId, TxOutcome, TxRequest,
    test_util::{FakeEventSink, assert_refused, record_stored, stored_cases},
};
use jelly_ton::TonAdapter;

use super::common::{
    BUSY, Node, SECRET, USDT_SECRET, jetton_request, key, replay_usdt, request, watched_as,
};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
const ZERO_ACCOUNT: &str = "UQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAJKZ";

fn deploy_usdt(node: &Node) {
    let mut state = node.state.lock();
    let jetton = state.jetton(TokenId::UsdtJetton);
    jetton.status = String::from("active");
    jetton.balance = 2_500_000;
}

/// The wallet `name` was recorded with.
fn wallet_of(name: &str) -> (&str, ScriptKind) {
    match name {
        "history" => (USDT_SECRET, ScriptKind::TonV5r1),
        "v4r2" => (SECRET, ScriptKind::TonV4r2),
        _ => (SECRET, ScriptKind::TonV5r1),
    }
}

async fn adapter(node: &Arc<Node>, name: &str) -> TonAdapter {
    let (secret, version) = wallet_of(name);
    node.state.lock().version = version;
    node.adapter_watching(watched_as(secret, version)).await
}

async fn sent(name: &str, request: &TxRequest) -> Arc<Node> {
    let node = Node::new();
    deploy_usdt(&node);
    let adapter = adapter(&node, name).await;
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
    let to_zero = TxRequest { to: String::from(ZERO_ACCOUNT), ..request() };
    let history = Node::new();
    replay_usdt(&history, TokenId::UsdtJetton);
    let reader = adapter(&history, "history").await;
    reader.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    let payment = sent("payment", &request()).await;
    let v4r2 = sent("v4r2", &request()).await;
    let max = sent("max", &sent_max).await;
    let zero_account = sent("zero_account", &to_zero).await;
    let jetton = sent("jetton", &jetton_request(TokenId::UsdtJetton, 1_250_000)).await;
    let cases = [
        ("payment", &*payment.cursors),
        ("v4r2", &v4r2.cursors),
        ("max", &max.cursors),
        ("zero_account", &zero_account.cursors),
        ("jetton", &jetton.cursors),
        ("history", &history.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let node = Node::new();
        case.restore(&*node.cursors).await;
        // Both read it without the comments.
        let is_read_again = ["0.4.0", "0.5.0"].contains(&case.release.as_str());
        if case.name == "history" {
            replay_usdt(&node, TokenId::UsdtJetton);
            if !is_read_again {
                // The fake has no page left, so reading one again is a panic.
                let mut state = node.state.lock();
                state.pages.clear();
                state.jetton(TokenId::UsdtJetton).pages.clear();
            }
        } else {
            deploy_usdt(&node);
        }
        let adapter = adapter(&node, &case.name).await;
        let events = FakeEventSink::new();
        if case.name == "history" {
            let progress = adapter.sync(Deadline::NEVER, &events).await.unwrap();
            assert!(progress.is_history_complete, "{case:?}");
            let has_comment = events
                .records()
                .iter()
                .any(|record| record.reference.as_deref() == Some("test comment"));
            assert_eq!(has_comment, is_read_again, "{case:?}");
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
