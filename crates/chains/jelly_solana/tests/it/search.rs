use jelly_core::{ChainId, TokenId, test_util::search_for};
use jelly_solana::Method;
use serde_json::json;

use crate::common::{
    Answer, Harness, OWNER, PEER, RECORDED, USDC_MINT, contextual, token_account,
    token_account_address,
};

#[tokio::test]
async fn an_address_with_coins_or_only_tokens_is_found() {
    let harness = Harness::new();
    harness.node.quiet();
    for (address, lamports) in [(OWNER, 1), (PEER, 0), (RECORDED, 0)] {
        let balance = Answer::ok(&contextual(&json!(lamports)));
        harness.node.at(Method::GetBalance, address, balance);
    }
    let account = token_account_address(PEER, TokenId::UsdcSpl);
    let empty = Answer::ok(&token_account(PEER, USDC_MINT, 0));
    harness.node.at(Method::GetAccountInfo, &account, empty);
    let asked = [OWNER, PEER, RECORDED];
    let (found, outcome) = search_for(&harness.adapter, ChainId::Solana, &asked).await;
    outcome.unwrap();
    assert_eq!(found, asked[..2], "somebody opened a token account for the second");
}
