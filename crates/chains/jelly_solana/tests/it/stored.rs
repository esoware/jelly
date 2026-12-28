use jelly_core::{
    TokenId, TxOutcome, TxRequest,
    test_util::{detected, record_stored, records, stored_cases},
};
use jelly_solana::{Method, SolanaConfig};

use crate::common::{
    Answer, EXPIRY_HEIGHT, Harness, OWNER, PEER, TX_USDC_TRANSFER, native, request, send_max, sent,
    stock_usdc, token_account_address, usdc,
};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");

fn small_pages() -> SolanaConfig {
    SolanaConfig { signature_page_size: 2, page_budget: 1, ..SolanaConfig::default() }
}

async fn stored(request: &TxRequest) -> Harness {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 5_000_000, false);
    harness.node.always(Method::GetSignaturesForAddress, Answer::raw("[]"));
    harness.sync().await.expect("the pass completes");
    sent(&harness, request).await;
    harness
}

fn serve_history(harness: &Harness) {
    harness.node.priced();
    stock_usdc(&harness.node, 5_000_000, false);
    harness.node.seed_signatures(&token_account_address(OWNER, TokenId::UsdcSpl), 6);
    harness.node.always(Method::GetTransaction, Answer::raw(TX_USDC_TRANSFER));
}

/// The older pages of its USDC transfers are left for the next pass.
async fn half_read() -> Harness {
    let harness = Harness::with(small_pages());
    serve_history(&harness);
    harness.watch_owner().await.expect("the address is watched");
    harness.sync().await.expect("the pass completes");
    harness
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let payment = stored(&request(PEER, native(), 1_000)).await;
    let max = stored(&send_max(PEER, native())).await;
    let token = stored(&request(PEER, usdc(), 1_000_000)).await;
    let half_read = half_read().await;
    let cases = [
        ("payment", &*payment.cursors),
        ("max", &max.cursors),
        ("token", &token.cursors),
        ("half_read", &half_read.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        if case.name == "half_read" {
            let harness = Harness::with(small_pages());
            case.restore(&*harness.cursors).await;
            serve_history(&harness);
            harness.watch_owner().await.unwrap();
            harness.sync().await.unwrap();
            let calls = harness.node.calls_to(Method::GetSignaturesForAddress);
            let is_resumed = calls.iter().any(|call| call.contains(r#""before":"sig00001""#));
            assert!(is_resumed, "{case:?}: {calls:?}");
            continue;
        }
        let harness = Harness::new();
        case.restore(&*harness.cursors).await;
        harness.node.priced();
        stock_usdc(&harness.node, 5_000_000, false);
        harness.node.always(Method::SendTransaction, Answer::Unreachable);
        harness.watch_owner().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "{case:?}");
        harness.sync().await.unwrap();
        let [sent] = detected(&harness.drain()).try_into().expect("the payment");
        assert_eq!(sent.outcome, TxOutcome::Unknown, "{case:?}");
        assert_eq!(harness.node.count(Method::SendTransaction), 1, "it goes out again: {case:?}");

        harness.node.set_block_height(EXPIRY_HEIGHT + 1);
        harness.sync().await.unwrap();
        let [ended] = records(&harness.drain()).try_into().expect("its end");
        assert_eq!((ended.txid, ended.asset, ended.amount), (sent.txid, sent.asset, sent.amount));
        assert_eq!(ended.outcome, TxOutcome::Failed, "{case:?}");
        assert_eq!(harness.adapter.in_flight(), 0, "{case:?}");
    }
}
