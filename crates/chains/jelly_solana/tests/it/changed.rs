use jelly_core::{
    ChainAdapter as _, TxRequest,
    test_util::{JsonChange, assert_reads_any, json_change},
};
use jelly_solana::Method;
use proptest::prelude::*;
use serde_json::json;
use tokio::runtime::Builder;

use crate::common::{
    Answer, Harness, OWNER, PEER, RECORDED, SLOT, TX_NATIVE_TRANSFER, TX_SPL_TRANSFER,
    TX_USDC_TRANSFER, TX_V1_USDC_TRANSFER, native, owner_key, request, statuses, stock_usdc, usdc,
    watched,
};

/// Reads recorded transactions, balances, and prices, and follows a payment of its own.
async fn session(is_sent_first: bool, change: JsonChange) {
    let harness = Harness::new();
    let node = &harness.node;
    node.priced();
    stock_usdc(node, 5_000_000, true);
    node.seed_signatures(RECORDED, 4);
    let recorded = [TX_NATIVE_TRANSFER, TX_SPL_TRANSFER, TX_USDC_TRANSFER, TX_V1_USDC_TRANSFER];
    for (index, transaction) in recorded.into_iter().enumerate() {
        node.at(Method::GetTransaction, &format!("sig{index}"), Answer::raw(transaction));
    }
    node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
    harness.watch(&[watched(7, OWNER), watched(8, RECORDED)]).await.expect("both are admitted");
    if !is_sent_first {
        node.change_answer(change.clone());
    }
    let send = async |request: TxRequest| {
        let _ = harness.adapter.quote_fee(&request).await;
        let Ok(unsigned) = harness.adapter.build_tx(&request).await else { return };
        let Ok(signed) = harness.adapter.sign_tx(&unsigned, &[owner_key()]) else { return };
        node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
        let _ = harness.adapter.broadcast(&signed).await;
    };
    send(request(PEER, native(), 1_000)).await;
    if is_sent_first {
        node.change_answer(change);
    }
    for status in [None, Some((SLOT, "finalized", false))] {
        node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[status])));
        let _ = harness.sync().await;
        send(request(PEER, usdc(), 1)).await;
    }
}

#[test]
fn no_changed_answer_panics_a_session() {
    assert_reads_any(512, (any::<bool>(), json_change(48)), |(is_sent_first, change)| {
        let runtime = Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(session(is_sent_first, change));
    });
}
