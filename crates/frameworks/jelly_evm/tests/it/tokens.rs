use std::time::Duration;

use alloy::primitives::U256;
use alloy::sol_types::SolValue as _;
use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, CursorBytes, CursorScope, CursorStore as _,
    CustomToken, ScanStream, TokenFacts, TokenReader as _, TxDetection, TxDirection, WalletEvent,
    test_util::records,
};
use jelly_evm::{Method, test_util::FakeHistory};

use crate::common::{
    ARBITRUM, Answer, BASE, ENTRIES, ETH, ETHEREUM, GWEI, Harness, NETWORKS, OPTIMISM, OWNER, PEER,
    POLYGON, Setup, TIP_HEX, USDT, added_token, aggregate_rows, detail, fixture, pinned, quantity,
    sheet, sheets_on, word,
};
use jelly_core::test_util::assert_refused;

const APE: &str = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";

const RESCALED: &str = "This token's contract answers with other decimals than when you added it. \
     Remove the token and add it again, or try another endpoint.";

fn ape() -> CustomToken {
    CustomToken::new(ChainId::Ethereum, APE, 18).expect("a spelled contract")
}

fn answered(value: u64) -> (bool, Vec<u8>) {
    (true, U256::from(value).to_be_bytes::<32>().to_vec())
}

fn text(label: &str) -> (bool, Vec<u8>) {
    (true, label.to_owned().abi_encode())
}

async fn facts_of(rows: &[(bool, Vec<u8>)]) -> Option<TokenFacts> {
    let harness = Harness::ethereum();
    harness.node.on(Method::Call, Answer::ok(&aggregate_rows(rows)));
    harness.adapter.token_facts(APE).await.expect("the contract is read")
}

#[tokio::test]
async fn a_contract_answers_its_decimals_and_labels_in_one_call() {
    let facts = facts_of(&[answered(18), answered(0), text("ApeCoin"), text("APE")]).await;
    assert_eq!(facts, Some(TokenFacts::new(18, Some("ApeCoin"), Some("APE"))));

    let mute = [answered(6), answered(0), (false, Vec::new()), (true, Vec::new())];
    let facts = facts_of(&mute).await;
    assert_eq!(facts, Some(TokenFacts::new(6, None, None)), "labels are optional");
}

#[tokio::test]
async fn an_address_without_decimals_or_balances_is_no_token() {
    let silent = || (true, Vec::new());
    for rows in [
        [silent(), silent(), silent(), silent()],
        [(false, Vec::new()), answered(1), text("Bored Ape"), text("BAYC")],
        [answered(18), (false, Vec::new()), text("ApeCoin"), text("APE")],
        [answered(300), answered(0), text("ApeCoin"), text("APE")],
    ] {
        assert_eq!(facts_of(&rows).await, None);
    }
}

#[tokio::test]
async fn an_endpoint_that_fails_is_not_mistaken_for_a_missing_token() {
    let harness = Harness::ethereum();
    harness.node.on(Method::Call, Answer::Unreachable);
    let error = harness.adapter.token_facts(APE).await.expect_err("nothing answered");
    assert!(matches!(error, ChainError::EndpointsDown { .. }), "{error:?}");
}

#[test]
fn a_contract_has_one_spelling_and_the_native_coin_is_not_a_token() {
    for (params, entry) in NETWORKS.into_iter().zip(ENTRIES) {
        assert_eq!(entry.token_contract(&APE.to_ascii_lowercase()).as_deref(), Ok(APE));
        entry.token_contract("0x0000000000000000000000000000000000000000").unwrap_err();
        let bor_coin = entry.token_contract("0x0000000000000000000000000000000000001010");
        assert_eq!(bor_coin.is_err(), params.chain == POLYGON.chain, "{}", params.chain);
        let legacy_eth = entry.token_contract("0xDeadDeAddeAddEAddeadDEaDDEAdDeaDDeAD0000");
        assert_eq!(legacy_eth.is_err(), params.has_l1_data_fee, "{}", params.chain);
    }
}

fn balances_with(ape_balance: u128) -> Vec<Option<u128>> {
    let mut balances = sheet(5 * ETH).to_vec();
    balances.push(Some(ape_balance));
    balances
}

fn transfer_rows() -> String {
    format!(
        r#"{{"status":"1","message":"OK","result":[
            {{"blockNumber":"17000000","timeStamp":"1680000000",
              "hash":"0x1111111111111111111111111111111111111111111111111111111111111111",
              "from":"{PEER}","to":"{OWNER}","contractAddress":"{APE}","value":"7000",
              "gasUsed":"60000","gasPrice":"10"}},
            {{"blockNumber":"17000001","timeStamp":"1680000012",
              "hash":"0x2222222222222222222222222222222222222222222222222222222222222222",
              "from":"{PEER}","to":"{OWNER}","contractAddress":"{USDT}","value":"9",
              "gasUsed":"60000","gasPrice":"10"}}]}}"#
    )
}

/// Over a history service that lists `token_rows` and nothing else.
fn served(token_rows: &str) -> Harness {
    let history = FakeHistory::new();
    history.serve(&fixture("etherscan.json", "empty"), token_rows);
    Harness::new(Setup::with_history(history))
}

async fn assert_each_adapter_read_everything_once(harness: &Harness) {
    harness.clock.advance(Duration::from_secs(600));
    harness.sync().await.expect("the pass completes");
    let starts: Vec<u64> = harness
        .history
        .as_ref()
        .expect("a history service")
        .reads()
        .iter()
        .map(|(_, start)| *start)
        .collect();
    assert_eq!(starts[..4], [0; 4], "both adapters read the whole history");
    assert!(starts[4..].iter().all(|start| *start > 0), "and only once: {starts:?}");
}

#[tokio::test]
async fn adding_a_token_reads_the_transfers_an_earlier_pass_passed_over() {
    let harness = served(&transfer_rows());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(5 * ETH));
    harness.sync().await.unwrap();
    assert_eq!(harness.records().len(), 1, "a transfer of an unknown token is left out");

    let harness = harness.rebuilt_with(&[ape()]).await;
    harness.node.quiet(&balances_with(7_000));
    assert!(harness.sync().await.unwrap().is_history_complete);
    let events = harness.drain();
    let asset = AssetId::Token(ape().into());
    let received = records(&events)
        .into_iter()
        .find(|record| record.asset == asset)
        .expect("the older transfer is recorded now");
    assert_eq!((received.direction, received.amount.base_units()), (TxDirection::Incoming, 7_000));
    assert!(events.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(update)
        if update.asset == asset && update.balance.base_units() == 7_000)));

    assert_each_adapter_read_everything_once(&harness).await;
}

/// Version 0.5.0 listed no WBTC on Arbitrum and OP Mainnet, and its cursors don't say so.
#[tokio::test]
async fn a_cursor_of_0_5_0_reads_the_logs_again_once_where_a_token_was_listed_since() {
    for (network, is_read_again) in [(ARBITRUM, true), (OPTIMISM, true), (BASE, false)] {
        let read = Harness::new(Setup::on(network).one_window());
        read.watch_owner().await.unwrap();
        read.node.quiet(&sheets_on(network, 1, 5 * ETH));
        read.sync().await.unwrap();
        let mut cursor = read.stored_cursor().await;
        cursor.as_object_mut().expect("a cursor").remove("customTokens");

        let harness = Harness::new(Setup::on(network).one_window());
        let stored = CursorBytes::new(cursor.to_string().into_bytes());
        let scope = CursorScope::Address(7);
        harness.cursors.advance(scope, ScanStream::EvmLogScan, stored).await.unwrap();
        harness.watch_owner().await.unwrap();
        harness.node.quiet(&sheets_on(network, 1, 5 * ETH));
        for is_first in [true, false] {
            harness.node.forget_calls();
            harness.sync().await.unwrap();
            let is_asked = !harness.node.calls_to(Method::GetLogs).is_empty();
            assert_eq!(is_asked, is_first && is_read_again, "{}: {is_first}", network.chain);
        }
    }
}

#[tokio::test]
async fn removing_a_token_reads_the_whole_history_again_for_the_calls_to_it() {
    let harness = served(&transfer_rows()).rebuilt_with(&[ape()]).await;
    harness.node.quiet(&balances_with(7_000));
    harness.sync().await.unwrap();

    let harness = harness.rebuilt_with(&[]).await;
    harness.node.quiet(&sheet(5 * ETH));
    assert!(harness.sync().await.unwrap().is_history_complete);
    assert_each_adapter_read_everything_once(&harness).await;
}

/// The block the next pass reads the history service from.
async fn read_start(harness: &Harness, ape_balance: Option<u128>) -> u64 {
    let balances = ape_balance.map_or_else(|| sheet(5 * ETH).to_vec(), balances_with);
    harness.node.quiet(&balances);
    let service = harness.history.as_ref().expect("a history service");
    let before = service.reads().len();
    harness.sync().await.expect("the pass completes");
    service.reads()[before].1
}

#[tokio::test]
async fn a_token_added_again_at_another_scale_before_any_pass_reads_the_whole_history_again() {
    let harness = served(&transfer_rows()).rebuilt_with(&[ape()]).await;
    read_start(&harness, Some(7_000)).await;
    let harness = harness.rebuilt_with(&[ape()]).await;
    assert!(read_start(&harness, Some(7_000)).await > 0);

    let rescaled = CustomToken::new(ChainId::Ethereum, APE, 6).unwrap();
    let harness = harness.rebuilt_with(&[]).await.rebuilt_with(&[rescaled]).await;
    assert_eq!(read_start(&harness, Some(7_000)).await, 0);
}

#[tokio::test]
async fn a_change_of_tokens_undone_after_a_pass_cut_short_reads_the_whole_history_again() {
    for (kept, tried) in [(&[][..], &[ape()][..]), (&[ape()], &[])] {
        let harness = served(&transfer_rows()).rebuilt_with(kept).await;
        let ape_balance = (!kept.is_empty()).then_some(7_000);
        read_start(&harness, ape_balance).await;

        let harness = harness.rebuilt_with(tried).await;
        for method in [Method::Call, Method::GetBalance] {
            harness.node.always(method, Answer::Unreachable);
        }
        harness.sync().await.expect_err("no balance was read");
        let harness = harness.rebuilt_with(kept).await;
        let start = read_start(&harness, ape_balance).await;
        assert_eq!(start, 0, "{tried:?} in place of {kept:?}");
    }
}

#[tokio::test]
async fn an_added_token_that_grows_every_pass_neither_floods_the_service_nor_hides_coin() {
    let harness = served(&fixture("etherscan.json", "empty")).rebuilt_with(&[ape()]).await;
    harness.node.quiet(&balances_with(7_000));
    harness.sync().await.unwrap();
    let service = harness.history.as_ref().unwrap();
    let mut read_at = Vec::new();
    for secs in (30..=630).step_by(30) {
        let mut balances = sheet(6 * ETH).to_vec();
        balances.push(Some(7_000 + secs));
        harness.node.quiet(&balances);
        harness.clock.advance(Duration::from_secs(30));
        let before = service.reads().len();
        harness.sync().await.unwrap();
        if service.reads().len() > before {
            read_at.push(secs);
        }
        if secs < 630 {
            assert!(harness.records().is_empty(), "the service may still list the payment");
        }
    }
    assert_eq!(read_at, [30, 60, 90, 120, 180, 300, 540, 630], "one window, then the rereads");
    let [delta] = harness.records().try_into().expect("the coin no row explains");
    assert_eq!((delta.asset, delta.detection), (ETHEREUM.native(), TxDetection::BalanceDelta));
}

#[tokio::test]
async fn an_added_token_is_news_again_once_a_transfer_explains_its_change() {
    let empty = fixture("etherscan.json", "empty");
    let harness = served(&empty).rebuilt_with(&[ape()]).await;
    harness.node.quiet(&balances_with(0));
    harness.sync().await.unwrap();
    let service = harness.history.as_ref().unwrap();
    service.serve(&empty, &transfer_rows());
    harness.node.quiet(&balances_with(7_000));
    harness.sync().await.unwrap();

    harness.clock.advance(Duration::from_secs(130));
    harness.sync().await.unwrap();
    let before = service.reads().len();
    harness.sync().await.unwrap();
    assert_eq!(service.reads().len(), before, "the window has closed");
    harness.node.quiet(&balances_with(9_000));
    harness.sync().await.unwrap();
    assert_eq!(service.reads().len(), before + 2);
}

#[tokio::test]
async fn a_send_of_an_added_token_calls_its_contract_and_never_repeats_its_ticker() {
    let harness = Harness::ethereum().rebuilt_with(&[ape()]).await;
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    harness.node.always(Method::Call, added_token(3 * ETH, 18));
    let asset = AssetId::Token(ape().into());
    let request = pinned(PEER, asset, ETH, 40 * GWEI, 2 * GWEI, 65_000);
    let preview = harness.adapter.build_tx(&request).await.unwrap().preview;

    assert_eq!(preview.asset, asset);
    assert_eq!(detail(&preview.details, "Transaction to"), APE);
    assert_eq!(detail(&preview.details, "Token contract"), APE);
    assert_eq!(detail(&preview.details, "Token decimals"), "18");
    assert_eq!(detail(&preview.details, "Asset"), "ERC-20 token you added");
    assert_eq!(detail(&preview.details, "Amount"), "1 tokens");

    let foreign = AssetId::Token(CustomToken::new(ChainId::Ethereum, APE, 6).unwrap().into());
    let refused = pinned(PEER, foreign, ETH, 40 * GWEI, 2 * GWEI, 65_000);
    let error = harness.adapter.build_tx(&refused).await.expect_err("another scale");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}

#[tokio::test]
async fn an_added_token_is_sent_only_while_its_contract_answers_the_same_decimals() {
    for (params, operator_fee) in [(ETHEREUM, &[][..]), (BASE, &[answered(0), answered(0)])] {
        let ape = CustomToken::new(params.chain, APE, 18).unwrap();
        let harness = Harness::new(Setup::on(params)).carrying(&[ape]);
        harness.watch_owner().await.unwrap();
        harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
        let request = pinned(PEER, AssetId::Token(ape.into()), ETH, 40 * GWEI, 2 * GWEI, 65_000);
        let held = (true, U256::from(3 * ETH).to_be_bytes::<32>().to_vec());
        for decimals in [answered(6), answered(256 + 18), (false, Vec::new())] {
            let rows = [&[held.clone(), decimals], operator_fee].concat();
            harness.node.on(Method::Call, Answer::ok(&aggregate_rows(&rows)));
            let error = harness.adapter.build_tx(&request).await.expect_err("another scale");
            assert_refused(&error, RESCALED);
        }
        let rows = [&[held, answered(18)], operator_fee].concat();
        harness.node.on(Method::Call, Answer::ok(&aggregate_rows(&rows)));
        harness.node.always(Method::Call, Answer::ok(&word(0)));
        harness.adapter.build_tx(&request).await.expect("the scale it was added with");
    }
}
