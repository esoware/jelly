use jelly_core::{
    ChainAdapter as _, Deadline, ScriptKind, TokenId, TxRequest,
    test_util::{FakeEventSink, JsonChange, assert_reads_any, json_change},
};
use proptest::prelude::*;
use tokio::runtime::Builder;

use crate::common::{Node, USDT_SECRET, jetton_request, key_of, replay_usdt, request, watched_as};

/// Reads recorded histories, balances, and prices, and follows a payment of its own.
async fn session(is_sent_first: bool, change: JsonChange) {
    let node = Node::new();
    replay_usdt(&node, TokenId::UsdtJetton);
    {
        let mut state = node.state.lock();
        state.is_lenient = true;
        state.jetton(TokenId::UsdtJetton).balance = 5_000_000;
        // The fake's account data names another key, and an undeployed account has none to check.
        state.account_status = String::from("uninitialized");
    }
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    if !is_sent_first {
        node.state.lock().change = Some(change.clone());
    }
    let send = async |request: TxRequest| {
        let _ = adapter.quote_fee(&request).await;
        let Ok(unsigned) = adapter.build_tx(&request).await else { return };
        let Ok(signed) = adapter.sign_tx(&unsigned, &[key_of(USDT_SECRET)]) else { return };
        let _ = adapter.broadcast(&signed).await;
    };
    send(request()).await;
    if is_sent_first {
        node.state.lock().change = Some(change);
    }
    for _ in 0..2 {
        let _ = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
        send(jetton_request(TokenId::UsdtJetton, 1)).await;
    }
}

#[test]
fn no_changed_answer_panics_a_session() {
    assert_reads_any(512, (any::<bool>(), json_change(32)), |(is_sent_first, change)| {
        let runtime = Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(session(is_sent_first, change));
    });
}
