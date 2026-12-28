use jelly_core::{ChainAdapter as _, TokenId, test_util::search_for};
use jelly_evm::Method;

use crate::common::{
    Answer, ETHEREUM, Harness, OWNER, PEER, SECOND, SIGNER, quantity, sheet_index, sheets_on,
};

/// Many addresses only ever received a stablecoin, and one that spent it all has only its nonce.
#[tokio::test]
async fn an_address_with_coins_tokens_or_a_nonce_is_found() {
    let harness = Harness::ethereum();
    let mut sheets = sheets_on(ETHEREUM, 4, 0);
    let entries = sheets.len() / 4;
    sheets[0] = Some(1);
    sheets[entries + sheet_index(ETHEREUM, TokenId::UsdtErc20)] = Some(5_000_000);
    // A contract that can't be read says nothing about its holders.
    sheets[3 * entries + sheet_index(ETHEREUM, TokenId::UsdcErc20)] = None;
    harness.node.quiet(&sheets);
    for nonce in [0, 0, 3, 0] {
        harness.node.on(Method::GetTransactionCount, Answer::ok(&quantity(nonce)));
    }
    let asked = [OWNER, PEER, SECOND, SIGNER];
    let (found, outcome) = search_for(&harness.adapter, ETHEREUM.chain, &asked).await;
    outcome.unwrap();
    assert_eq!(found, asked[..3]);
    assert_eq!(harness.adapter.address_search().unwrap().gap_limit(), 20);
}

#[tokio::test]
async fn a_search_no_node_answers_says_so() {
    let harness = Harness::ethereum();
    harness.node.always(Method::BlockNumber, Answer::Unreachable);
    harness.node.always(Method::Call, Answer::Unreachable);
    harness.node.always(Method::GetBalance, Answer::Unreachable);
    let (found, outcome) = search_for(&harness.adapter, ETHEREUM.chain, &[OWNER]).await;
    outcome.unwrap_err();
    assert!(found.is_empty());
}
