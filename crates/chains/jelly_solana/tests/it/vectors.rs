//! Each instruction layout is read back off a transaction this build signed, deserialized
//! by the ecosystem's own reader, and compared with `vectors/instructions.json`.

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
    let units = vector_number(&["setComputeUnitLimit", "units"]);
    let price = vector_number(&["setComputeUnitPrice", "microLamports"]);
    let lamports = vector_number(&["systemTransfer", "lamports"]);
    // A twenty percent margin over the consumed units is the recorded limit.
    let consumed = 37_500;
    assert_eq!(consumed * 6, units * 5);
    harness.node.always(Method::SimulateTransaction, Answer::ok(&simulation(consumed)));
    // Spread over the limit, the priority fee is the recorded price.
    let priority_lamports = 45;
    assert_eq!(priority_lamports * 1_000_000, price * units);
    let transaction =
        signed(&harness, &with_chosen_fee(PEER, common::native(), lamports, priority_lamports))
            .await;

    let rows = instructions(&transaction);
    assert_eq!(rows.len(), 3, "limit, price, transfer");
    assert_eq!(
        rows[0],
        (COMPUTE_BUDGET_PROGRAM.to_owned(), vector(&["setComputeUnitLimit", "data"]))
    );
    assert_eq!(
        rows[1],
        (COMPUTE_BUDGET_PROGRAM.to_owned(), vector(&["setComputeUnitPrice", "data"]))
    );
    assert_eq!(rows[2], (SYSTEM_PROGRAM.to_owned(), vector(&["systemTransfer", "data"])));
    assert_eq!(accounts_of(&transaction, 2), vec![OWNER.to_owned(), PEER.to_owned()]);
}

#[tokio::test]
async fn a_token_transfer_carries_the_pinned_layouts_and_account_order() {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 50_000_000, true);
    let amount = vector_number(&["transferChecked", "amount"]);
    let transaction = signed(&harness, &request(PEER, usdc(), amount)).await;

    let rows = instructions(&transaction);
    assert_eq!(rows.len(), 4, "limit, price, create, transferChecked");
    assert_eq!(
        rows[2],
        (ASSOCIATED_TOKEN_PROGRAM.to_owned(), vector(&["createIdempotent", "data"]))
    );
    let create = hex::decode(&rows[2].1).unwrap();
    assert_eq!(
        u64::from(create[0]),
        vector_number(&["createIdempotent", "tag"]),
        "CreateIdempotent"
    );
    assert_eq!(rows[3], (TOKEN_PROGRAM.to_owned(), vector(&["transferChecked", "data"])));

    let source = token_account_address(OWNER, TokenId::UsdcSpl);
    let destination = token_account_address(PEER, TokenId::UsdcSpl);
    assert_eq!(
        accounts_of(&transaction, 3),
        vec![source, USDC_MINT.to_owned(), destination.clone(), OWNER.to_owned()],
        "source, mint, destination, owner"
    );
    assert_eq!(
        accounts_of(&transaction, 2),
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

/// The checked transfer carries the compiled decimals, so the token program refuses it
/// if the mint's scale differs.
#[tokio::test]
async fn the_checked_transfer_carries_the_compiled_scale() {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 50_000_000, false);
    let transaction = signed(&harness, &request(PEER, usdc(), 1_500_000)).await;
    let rows = instructions(&transaction);
    let bytes = hex::decode(&rows[2].1).unwrap();
    assert_eq!(u64::from(bytes[0]), vector_number(&["transferChecked", "tag"]), "transferChecked");
    assert_eq!(
        u64::from(bytes[bytes.len() - 1]),
        vector_number(&["transferChecked", "decimals"]),
        "usdc has six decimals"
    );
}

/// A chosen priority fee is spread over the measured limit: 84 lamports over 12000 units
/// is 7000 micro-lamports a unit.
#[tokio::test]
async fn a_chosen_priority_fee_reaches_the_message_over_the_measured_limit() {
    let harness = Harness::priced().await;
    harness.node.always(Method::SimulateTransaction, Answer::ok(&simulation(10_000)));
    let transaction = signed(&harness, &with_chosen_fee(PEER, common::native(), 1_000, 84)).await;
    let rows = instructions(&transaction);
    let bytes = hex::decode(&rows[0].1).unwrap();
    assert_eq!(bytes[0], 2, "SetComputeUnitLimit");
    assert_eq!(bytes[1..5], 12_000u32.to_le_bytes());
    let bytes = hex::decode(&rows[1].1).unwrap();
    assert_eq!(bytes[0], 3, "SetComputeUnitPrice");
    assert_eq!(bytes[1..9], 7_000u64.to_le_bytes());
}
