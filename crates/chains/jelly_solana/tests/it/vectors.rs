use jelly_core::TokenId;
use jelly_solana::Method;

use crate::common::{
    self, ASSOCIATED_TOKEN_PROGRAM, Answer, COMPUTE_BUDGET_PROGRAM, Harness, OWNER, PEER,
    SYSTEM_PROGRAM, TOKEN_PROGRAM, USDC_MINT, accounts_of, instructions, request, signed,
    simulation, stock_usdc, token_account_address, usdc, vector, vector_number, with_chosen_fee,
};

/// The simulation and the chosen priority fee are picked so the build reproduces the
/// recorded limit and price.
#[tokio::test]
async fn a_native_transfer_carries_the_pinned_layouts() {
    let harness = Harness::priced().await;
    let lamports = vector_number(&["systemTransfer", "lamports"]);
    let consumed = 37_500;
    harness.node.always(Method::SimulateTransaction, Answer::ok(&simulation(consumed)));
    let priority_lamports = 45;
    let transaction =
        signed(&harness, &with_chosen_fee(PEER, common::native(), lamports, priority_lamports))
            .await;

    let rows = instructions(&transaction);
    assert_eq!(rows.len(), 4, "limit, price, data limit, transfer");
    assert_eq!(
        rows[0],
        (COMPUTE_BUDGET_PROGRAM.to_owned(), vector(&["setComputeUnitLimit", "data"]))
    );
    assert_eq!(
        rows[1],
        (COMPUTE_BUDGET_PROGRAM.to_owned(), vector(&["setComputeUnitPrice", "data"]))
    );
    // SetLoadedAccountsDataSizeLimit is instruction 4, with a little-endian u32 of 8 MiB.
    assert_eq!(rows[2], (COMPUTE_BUDGET_PROGRAM.to_owned(), "0400008000".to_owned()));
    assert_eq!(rows[3], (SYSTEM_PROGRAM.to_owned(), vector(&["systemTransfer", "data"])));
    assert_eq!(accounts_of(&transaction, 3), vec![OWNER.to_owned(), PEER.to_owned()]);
}

#[tokio::test]
async fn a_token_transfer_carries_the_pinned_layouts_and_account_order() {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 50_000_000, true);
    let amount = vector_number(&["transferChecked", "amount"]);
    let transaction = signed(&harness, &request(PEER, usdc(), amount)).await;

    let rows = instructions(&transaction);
    assert_eq!(rows.len(), 5, "limit, price, data limit, create, transferChecked");
    assert_eq!(
        rows[3],
        (ASSOCIATED_TOKEN_PROGRAM.to_owned(), vector(&["createIdempotent", "data"]))
    );
    assert_eq!(rows[4], (TOKEN_PROGRAM.to_owned(), vector(&["transferChecked", "data"])));

    let source = token_account_address(OWNER, TokenId::UsdcSpl);
    let destination = token_account_address(PEER, TokenId::UsdcSpl);
    assert_eq!(
        accounts_of(&transaction, 4),
        vec![source, USDC_MINT.to_owned(), destination.clone(), OWNER.to_owned()],
        "source, mint, destination, owner"
    );
    assert_eq!(
        accounts_of(&transaction, 3),
        vec![
            OWNER.to_owned(),
            destination,
            PEER.to_owned(),
            USDC_MINT.to_owned(),
            SYSTEM_PROGRAM.to_owned(),
            TOKEN_PROGRAM.to_owned(),
        ]
    );
}
