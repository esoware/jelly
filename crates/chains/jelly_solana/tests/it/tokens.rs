use std::sync::Arc;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, CustomToken, TokenFacts,
    TokenReader as _,
    test_util::{MemoryCursorStore, assert_refused},
};
use jelly_solana::{ENTRY, Method, SolanaConfig, test_util::TokenState};

use crate::common::{
    self, ACCOUNTS_PER_OWNER, Answer, Harness, OWNER, PEER, SYSTEM_PROGRAM, TOKEN_PROGRAM,
    TX_USDC_TRANSFER, USDC_MINT, associated_address, detail, held_account, missing_account, pubkey,
    recorded_mint, request, system_account,
};

const BONK: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
const BONK_METAPLEX: &str = "FDZZbyY9XGpL3CNKUZxLk3wFTTQYL3TkDiDzqxrizcPN";

fn bonk() -> CustomToken {
    CustomToken::new(ChainId::Solana, BONK, 5).expect("a spelled mint")
}

fn bonk_asset() -> AssetId {
    AssetId::Token(bonk().into())
}

fn bonk_account(owner: &str) -> String {
    associated_address(owner, BONK, pubkey(TOKEN_PROGRAM))
}

/// Quiet but for the owner's BONK.
fn carrying(cursors: &Arc<MemoryCursorStore>, amount: u64) -> Harness {
    let harness = Harness::carrying(&[bonk()], SolanaConfig::default(), Arc::clone(cursors));
    harness.node.priced();
    harness.node.at(Method::GetAccountInfo, BONK, Answer::ok(&recorded_mint("bonk")));
    let held = held_account(OWNER, BONK, pubkey(TOKEN_PROGRAM), amount, TokenState::default());
    harness.node.at(Method::GetAccountInfo, &bonk_account(OWNER), Answer::ok(&held));
    harness.node.at(Method::GetAccountInfo, &bonk_account(PEER), Answer::ok(&missing_account()));
    harness
}

#[tokio::test]
async fn a_mint_answers_its_scale_and_labels() {
    let harness = Harness::new();
    harness.node.at(Method::GetAccountInfo, BONK, Answer::ok(&recorded_mint("bonk")));
    let metaplex = recorded_mint("bonkMetaplex");
    harness.node.at(Method::GetAccountInfo, BONK_METAPLEX, Answer::ok(&metaplex));
    let facts = harness.adapter.token_facts(BONK).await.unwrap();
    assert_eq!(facts, Some(TokenFacts::new(5, Some("Bonk"), Some("Bonk"))));
}

#[tokio::test]
async fn an_address_that_is_no_mint_is_no_token() {
    for account in [missing_account(), system_account(), common::token_program_account()] {
        let harness = Harness::new();
        harness.node.always(Method::GetAccountInfo, Answer::ok(&account));
        assert_eq!(harness.adapter.token_facts(BONK).await.unwrap(), None);
    }
}

#[tokio::test]
async fn an_added_token_reports_its_balance_and_walks_its_own_account() {
    let cursors = Arc::new(MemoryCursorStore::new());
    let harness = carrying(&cursors, 7_500_000);
    harness.watch_owner().await.unwrap();
    assert!(harness.sync().await.unwrap().is_history_complete);
    assert!(harness.balances().contains(&(7, bonk_asset(), Amount::from_base_units(7_500_000))));
    let walked = harness.node.calls_to(Method::GetSignaturesForAddress);
    assert!(walked.iter().any(|call| call.first() == bonk_account(OWNER)), "{walked:?}");

    harness.node.forget_calls();
    harness.sync().await.unwrap();
    let mint_reads = harness.node.calls_to(Method::GetAccountInfo);
    assert!(mint_reads.iter().all(|call| call.first() != BONK), "a mint is read once");
}

#[tokio::test]
async fn adding_a_token_leaves_the_history_already_read_alone() {
    let cursors = Arc::new(MemoryCursorStore::new());
    let before = Harness::over(SolanaConfig::default(), Arc::clone(&cursors));
    before.node.quiet();
    before.watch_owner().await.unwrap();
    assert!(before.sync().await.unwrap().is_history_complete);

    let after = carrying(&cursors, 1);
    after.watch_owner().await.unwrap();
    assert!(after.sync().await.unwrap().is_history_complete);
    let walked: Vec<String> = after
        .node
        .calls_to(Method::GetSignaturesForAddress)
        .iter()
        .map(common::Call::first)
        .collect();
    assert_eq!(walked, [OWNER.to_owned(), bonk_account(OWNER)], "only the new account is unread");
}

#[tokio::test]
async fn removing_a_token_records_the_sol_its_transfers_cost_until_it_is_added_again() {
    const SENDER: &str = "BMcXtczHQof5XLLHvvToHtjDdJidEAm9BUZmDJbWHVzZ";
    let transaction = TX_USDC_TRANSFER.replace(USDC_MINT, BONK);
    let cursors = Arc::new(MemoryCursorStore::new());
    for (tokens, asset) in
        [(&[bonk()][..], bonk_asset()), (&[], common::native()), (&[bonk()], bonk_asset())]
    {
        let harness = Harness::carrying(tokens, SolanaConfig::default(), Arc::clone(&cursors));
        harness.node.quiet();
        harness.node.always(Method::GetAccountInfo, Answer::ok(&missing_account()));
        harness.node.at(Method::GetAccountInfo, BONK, Answer::ok(&recorded_mint("bonk")));
        for account in [SENDER, &bonk_account(SENDER)] {
            harness.node.seed_signatures(account, 1);
        }
        harness.node.always(Method::GetTransaction, Answer::raw(&transaction));
        harness.watch(&[common::watched(7, SENDER)]).await.unwrap();
        assert!(harness.sync().await.unwrap().is_history_complete);
        let recorded: Vec<AssetId> = harness.records().iter().map(|record| record.asset).collect();
        assert_eq!(recorded, [asset], "{tokens:?}");
    }
}

#[tokio::test]
async fn a_change_of_tokens_undone_after_a_pass_cut_short_records_everything_again() {
    const SENDER: &str = "BMcXtczHQof5XLLHvvToHtjDdJidEAm9BUZmDJbWHVzZ";
    let transaction = TX_USDC_TRANSFER.replace(USDC_MINT, BONK);
    for (kept, tried) in [(&[][..], &[bonk()][..]), (&[bonk()], &[])] {
        let cursors = Arc::new(MemoryCursorStore::new());
        let mut recorded = Vec::new();
        for (tokens, is_cut_short) in [(kept, false), (tried, true), (kept, false)] {
            let harness = Harness::carrying(tokens, SolanaConfig::default(), Arc::clone(&cursors));
            harness.node.quiet();
            harness.node.always(Method::GetAccountInfo, Answer::ok(&missing_account()));
            harness.node.at(Method::GetAccountInfo, BONK, Answer::ok(&recorded_mint("bonk")));
            for account in [SENDER, &bonk_account(SENDER)] {
                harness.node.seed_signatures(account, 2);
            }
            harness.node.always(Method::GetTransaction, Answer::raw(&transaction));
            if is_cut_short {
                harness.node.at(Method::GetTransaction, "sig00001", Answer::Unreachable);
            }
            harness.watch(&[common::watched(7, SENDER)]).await.unwrap();
            assert_eq!(harness.sync().await.is_err(), is_cut_short);
            recorded.push(harness.records());
        }
        let [before, partial, after] = recorded.try_into().unwrap();
        assert_eq!((before.len(), partial.len()), (2, 1));
        assert_eq!(after, before, "{tried:?} in place of {kept:?}");
    }
}

#[test]
fn a_mint_that_stands_for_the_native_coin_is_not_a_token() {
    assert_eq!(ENTRY.token_contract(BONK).as_deref(), Ok(BONK));
    for coin in [
        SYSTEM_PROGRAM,
        "So11111111111111111111111111111111111111112",
        "9pan9bMn5HatX4EJdBwg9VgCa7Uz5HL8N1m5D3NdXejP",
    ] {
        ENTRY.token_contract(coin).unwrap_err();
    }
}

#[tokio::test]
async fn a_mint_that_is_gone_leaves_every_other_token_syncing() {
    let harness = carrying(&Arc::new(MemoryCursorStore::new()), 1);
    harness.node.at(Method::GetAccountInfo, BONK, Answer::ok(&missing_account()));
    harness.watch_owner().await.unwrap();
    assert!(harness.sync().await.unwrap().is_history_complete);
    let balances = harness.balances();
    assert_eq!(balances.len(), ACCOUNTS_PER_OWNER);
    assert!(balances.iter().all(|(_, asset, _)| *asset != bonk_asset()));
}

#[tokio::test]
async fn an_owner_with_more_tokens_than_a_batch_holds_still_reads_every_balance() {
    let config = SolanaConfig { max_batch: 5, ..SolanaConfig::default() };
    let harness = Harness::with(config);
    harness.node.quiet();
    common::stock_usdc(&harness.node, 42, false);
    harness.watch(&[common::watched(7, OWNER), common::watched(8, PEER)]).await.unwrap();
    harness.sync().await.unwrap();
    let balances = harness.balances();
    assert_eq!(balances.len(), 2 * ACCOUNTS_PER_OWNER);
    assert!(balances.contains(&(7, common::usdc(), Amount::from_base_units(42))));
    assert!(balances.contains(&(8, common::usdc(), Amount::ZERO)));
    let accounts = 2 * ACCOUNTS_PER_OWNER;
    let reads = &harness.node.documents()[1..=accounts.div_ceil(5)];
    assert!(reads.iter().all(|calls| *calls <= 5), "{reads:?}");
    assert_eq!(reads.iter().sum::<usize>(), accounts);
}

#[tokio::test]
async fn a_send_before_the_first_pass_reads_the_mint_and_never_repeats_its_ticker() {
    let harness = carrying(&Arc::new(MemoryCursorStore::new()), 7_500_000);
    harness.watch_owner().await.unwrap();
    let preview =
        harness.adapter.build_tx(&request(PEER, bonk_asset(), 250_000)).await.unwrap().preview;
    assert_eq!(preview.asset, bonk_asset());
    let row = |label: &str| detail(&preview.details, label).expect("a detail row");
    assert_eq!(row("Mint"), BONK);
    assert_eq!(row("Token decimals"), "5");
    assert_eq!(row("Token program"), TOKEN_PROGRAM);
    assert_eq!(row("Amount"), "2.5 tokens");

    let frozen = TokenState { is_frozen: true, ..TokenState::default() };
    let held = held_account(OWNER, BONK, pubkey(TOKEN_PROGRAM), 7_500_000, frozen);
    harness.node.at(Method::GetAccountInfo, &bonk_account(OWNER), Answer::ok(&held));
    assert_refused(
        &harness.adapter.build_tx(&request(PEER, bonk_asset(), 1)).await.expect_err("frozen"),
        "Your token account is frozen, so it cannot send. Only the token's issuer can unfreeze it.",
    );
}

#[tokio::test]
async fn a_token_the_wallet_does_not_carry_is_never_sent() {
    let harness = Harness::priced().await;
    let error = harness.adapter.build_tx(&request(PEER, bonk_asset(), 1)).await.expect_err("bonk");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}
