use jelly_core::{
    TokenId, TxOutcome,
    test_util::{detected, records, stored_cases},
};
use jelly_solana::{Method, SolanaConfig};

use crate::common::{
    Answer, EXPIRY_HEIGHT, Harness, OWNER, SLOT, TX_USDC_TRANSFER, stock_usdc,
    token_account_address,
};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED) {
        if case.name == "half_read" {
            let harness = Harness::with(SolanaConfig {
                signature_page_size: 2,
                page_budget: 1,
                ..SolanaConfig::default()
            });
            case.restore(&*harness.cursors).await;
            harness.node.priced();
            stock_usdc(&harness.node, 5_000_000, false);
            harness.node.seed_signatures(&token_account_address(OWNER, TokenId::UsdcSpl), 6);
            harness.node.always(Method::GetTransaction, Answer::raw(TX_USDC_TRANSFER));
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

        harness.node.set_tip(SLOT, EXPIRY_HEIGHT + 1);
        harness.sync().await.unwrap();
        let [ended] = records(&harness.drain()).try_into().expect("its end");
        assert_eq!((ended.txid, ended.asset, ended.amount), (sent.txid, sent.asset, sent.amount));
        assert_eq!(ended.outcome, TxOutcome::Failed, "{case:?}");
        assert_eq!(harness.adapter.in_flight(), 0, "{case:?}");
    }
}
