use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alloy::hex;
use alloy::primitives::{Address, B256, U256};
use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainId, Clock, CursorBytes, CursorScope, CursorStore as _,
    Deadline, ScanStream, TokenId, TxCall, TxDetection, TxDirection, TxOutcome, WalletEvent,
    WatchedAddress,
    test_util::{ControlledCursorStore, FakeClock, FakeEventSink, MemoryCursorStore, balances},
};
use jelly_evm::{
    EtherscanHistory, EvmAdapter, EvmConfig, EvmError, HistoryApi, HistoryPage, InternalRow,
    Method, NativeRow, TokenRow, test_util::FakeHistory,
};
use jelly_net::test_util::{LoopbackHttp, ServedRequest};
use serde_json::Value;
use tokio::time::timeout;

use crate::common::{
    self, ARBITRUM, AVALANCHE, Answer, BASE, BSC, ETH, ETHEREUM, FakeNode, GWEI, Harness,
    L1_FEE_WEI, OWNER, PEER, SHEET_ENTRIES, SIGNER, Setup, SlowCalls, TIP, TIP_HEX, aggregate,
    fixture, http_pool, quantity, receipt_for, sheet, sheet_index, sheets_on, watched,
};

/// How long the adapter waits for a row before it records an unexplained coin change.
const DELTA_DELAY: Duration = Duration::from_secs(600);

#[test]
fn a_history_service_never_prints_its_key() {
    let pool = http_pool(ChainId::Ethereum, &["https://api.example/v2/api"]);
    let history = EtherscanHistory::new(pool, "a-key", ETHEREUM);
    let rendered = format!("{history:?}");
    assert!(!rendered.contains("a-key"), "the key is never printed: {rendered}");
    assert!(rendered.contains("chain_id: 1"), "{rendered}");
}

async fn indexed() -> Harness {
    let history = FakeHistory::new();
    history.serve(&fixture("etherscan.json", "txlist"), &fixture("etherscan.json", "tokentx"));
    let harness = Harness::new(Setup::with_history(history));
    harness.watch_owner().await.expect("the owner is watched");
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    let mut balances = sheet(5 * ETH);
    balances[sheet_index(ETHEREUM, TokenId::UsdtErc20)] = Some(2_500_000);
    harness.node.always(Method::Call, Answer::ok(&aggregate(&balances)));
    harness
}

#[tokio::test]
async fn an_indexed_pass_records_native_and_token_history_and_asks_for_no_logs() {
    let harness = indexed().await;
    harness.sync().await.unwrap();

    assert!(
        harness.node.calls_to(Method::GetLogs).is_empty(),
        "an indexer covers what a log walk would find, and native transfers besides"
    );
    let records = harness.records();
    assert_eq!(records.len(), 5, "three native rows and the two token rows that are ours");

    let incoming = records
        .iter()
        .find(|record| {
            record.asset == AssetId::Native(ChainId::Ethereum)
                && record.direction == TxDirection::Incoming
        })
        .expect("the incoming coin transfer");
    assert_eq!(incoming.amount.base_units(), ETH);
    assert_eq!(incoming.outcome, TxOutcome::Success);
    assert_eq!(incoming.height.value(), Some(18_000_000));
    assert_eq!(incoming.timestamp, Some(1_692_000_000));
    assert_eq!(incoming.fee, None, "the sender paid, not us");
    assert_eq!(incoming.detection, TxDetection::Full);

    let failed =
        records.iter().find(|record| record.outcome == TxOutcome::Failed).expect("the failed row");
    assert_eq!(failed.amount.base_units(), 0, "a failed transaction moved nothing");
    assert_eq!(
        failed.fee.map(Amount::base_units),
        Some(21_000 * 20_000_000_000),
        "and still paid for its gas"
    );
    assert_eq!(failed.direction, TxDirection::Outgoing);
    assert_eq!(failed.counterparty.as_deref(), Some(PEER));

    let token = records
        .iter()
        .find(|record| record.asset == AssetId::Token(TokenId::UsdtErc20.into()))
        .expect("a token row");
    assert_eq!(token.amount.base_units(), 2_500_000);
}

#[tokio::test]
async fn a_complete_indexed_read_closes_both_frontiers() {
    let harness = indexed().await;
    assert!(harness.sync().await.unwrap().is_history_complete);
    let cursor = harness.stored_cursor().await;
    assert_eq!(
        cursor.get("forwardTo").and_then(Value::as_u64),
        Some(TIP - ETHEREUM.indexer_lag_blocks()),
        "the service may not have indexed the newest blocks yet, so they are not claimed"
    );
    assert_eq!(
        cursor.get("backfillFrom").and_then(Value::as_u64),
        Some(0),
        "an indexer answers the whole history at once, so it is complete"
    );

    let reads = harness.history.as_ref().expect("a history service").reads();
    assert_eq!(reads.len(), 2, "one native read and one token read");
    assert!(
        reads.iter().all(|(_, start)| *start == 0),
        "the first read starts at genesis: {reads:?}"
    );
}

#[tokio::test]
async fn a_truncated_indexed_read_resumes_where_its_shortest_list_stopped() {
    let history = FakeHistory::new();
    history.serve(&fixture("etherscan.json", "txlist"), &fixture("etherscan.json", "tokentx"));
    history.truncate();
    let harness = Harness::new(Setup::with_history(history));
    harness.watch_owner().await.unwrap();
    let past_the_lag = TIP + ETHEREUM.indexer_lag_blocks();
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(past_the_lag))));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(5 * ETH))));

    assert!(!harness.sync().await.unwrap().is_history_complete);
    let cursor = harness.stored_cursor().await;
    // Token rows reach only 18_000_002, and a truncated read stops a block below that.
    assert_eq!(cursor.get("forwardTo").and_then(Value::as_u64), Some(18_000_001));
    assert_eq!(
        cursor.get("backfillFrom").and_then(Value::as_u64),
        Some(0),
        "the read started at genesis, so everything below what it returned is covered"
    );

    harness.drain();
    let before = harness.history.as_ref().expect("a history service").reads().len();
    harness.sync().await.unwrap();
    let after = harness.history.as_ref().expect("a history service").reads();
    let resume = 18_000_001 - ETHEREUM.rescan_overlap_blocks();
    assert_eq!(after.len(), before + 2, "the next pass reads again at once");
    assert!(
        after.iter().skip(before).all(|(_, start)| *start == resume),
        "the next read continues from the frontier, less the reorganization overlap: {after:?}"
    );
}

#[tokio::test]
async fn a_history_service_that_fails_leaves_the_balances_standing() {
    let harness = indexed().await;
    harness.history.as_ref().expect("a history service").fail();
    let progress = harness.sync().await.unwrap();
    let events = harness.drain();
    let balances =
        events.iter().filter(|event| matches!(event, WalletEvent::BalanceChanged(_))).count();
    assert_eq!(balances, SHEET_ENTRIES);
    assert!(!events.iter().any(|event| matches!(event, WalletEvent::TxDetected(_))));
    assert!(!progress.is_history_complete, "history nobody read");
}

#[tokio::test]
async fn a_read_cut_short_never_moves_the_frontier_back() {
    let harness = indexed().await;
    harness.sync().await.unwrap();
    let history = harness.history.as_ref().expect("a history service");
    history.serve(EMPTY_PAGE, EMPTY_PAGE);
    history.truncate();
    let before = history.reads().len();

    let frontier = TIP - ETHEREUM.indexer_lag_blocks();
    for _ in 0..3 {
        harness.clock.advance(EvmConfig::default().history_sweep);
        harness.sync().await.unwrap();
        let cursor = harness.stored_cursor().await;
        assert_eq!(cursor.get("forwardTo").and_then(Value::as_u64), Some(frontier));
    }
    let reads = history.reads();
    assert_eq!(reads.len(), before + 6, "each of the three sweeps reads both lists");
    let resume = frontier - ETHEREUM.rescan_overlap_blocks();
    assert!(reads.iter().skip(before).all(|(_, start)| *start == resume), "{reads:?}");
}

const EMPTY_PAGE: &str = r#"{"status":"0","message":"No transactions found","result":[]}"#;

async fn history_service(pages: Vec<String>) -> LoopbackHttp {
    LoopbackHttp::start(move |request| {
        let page = param_of(request, "page");
        let body = pages.get(page - 1).map_or(EMPTY_PAGE, String::as_str);
        ("200 OK", body.to_owned())
    })
    .await
    .expect("the loopback service starts")
}

fn request_line(request: &ServedRequest) -> &str {
    request.head.lines().next().expect("a request has a request line")
}

fn param_of(request: &ServedRequest, name: &str) -> usize {
    request
        .param(name)
        .and_then(|text| text.parse().ok())
        .expect("every history request names its page and its size")
}

fn token_row(block: u64, hash: B256, contract: &str, value: &str) -> Value {
    serde_json::json!({
        "blockNumber": block.to_string(),
        "timeStamp": "1692000000",
        "hash": hash.to_string(),
        "from": PEER,
        "to": OWNER,
        "contractAddress": contract,
        "value": value,
        "tokenDecimal": "6",
        "gasUsed": "63000",
        "gasPrice": "20000000000",
    })
}

#[tokio::test]
async fn a_full_history_page_with_an_unreadable_row_does_not_end_the_walk() {
    const SPAM: &str = "0x00000000000000000000000000000000DeaDBeef";
    let mut first = Vec::with_capacity(1_000);
    for index in 0..1_000u64 {
        let mut hash = [0u8; 32];
        hash[24..].copy_from_slice(&index.to_be_bytes());
        let block = 18_000_000 + index;
        first.push(if index == 500 {
            token_row(block, B256::from(hash), SPAM, &U256::MAX.to_string())
        } else {
            token_row(block, B256::from(hash), common::USDT, "1000000")
        });
    }
    let later = B256::repeat_byte(0x77);
    let pages = vec![
        serde_json::json!({"status": "1", "message": "OK", "result": first}).to_string(),
        serde_json::json!({
            "status": "1",
            "message": "OK",
            "result": [token_row(18_100_000, later, common::USDT, "2500000")],
        })
        .to_string(),
    ];

    let service = history_service(pages).await;
    let pool = http_pool(ChainId::Ethereum, &[&format!("{}/api", service.url())]);
    let history = EtherscanHistory::new(pool, "a-key", ETHEREUM);
    let owner: Address = OWNER.parse().unwrap();

    let clock = FakeClock::default();
    let tokens = history.tokens(owner, 0, Deadline::NEVER, &clock);
    let page = timeout(Duration::from_secs(20), tokens)
        .await
        .expect("the read finished inside its budget")
        .expect("the service answered");

    assert!(!page.is_truncated(), "the second page is short, so the history ends there");
    assert_eq!(page.rows().len(), 1_000, "one of the first page's thousand rows is unreadable");
    assert_eq!(page.rows().last().map(|row| row.hash), Some(later));
}

/// One byte more than the adapter reads of a history page.
const OVER_A_PAGE: usize = 4 * 1024 * 1024 + 1;

const LARGE_ROW: usize = 170_000;

/// Each request takes a second on `clock`, and a read is given 40.
const READ_SECONDS: u64 = 40;

/// Row `index` carries `calldata[index]` bytes. A page too large to read comes back as filler,
/// since the adapter stops reading it at the limit.
async fn calldata_service(calldata: Vec<usize>, clock: Arc<FakeClock>) -> LoopbackHttp {
    LoopbackHttp::start(move |request| {
        clock.advance(Duration::from_secs(1));
        let (page, size) = (param_of(request, "page"), param_of(request, "offset"));
        let asked = calldata.iter().zip(0u64..).skip((page - 1) * size).take(size);
        if asked.clone().map(|(bytes, _)| bytes).sum::<usize>() >= OVER_A_PAGE {
            return ("200 OK", " ".repeat(OVER_A_PAGE));
        }
        let rows: Vec<Value> = asked
            .map(|(bytes, index)| {
                let hash = B256::from(U256::from(index));
                let mut row = token_row(18_000_000 + index, hash, common::USDT, "1000000");
                row["input"] = Value::String("0".repeat(*bytes));
                row
            })
            .collect();
        ("200 OK", serde_json::json!({"status": "1", "message": "OK", "result": rows}).to_string())
    })
    .await
    .expect("the loopback service starts")
}

async fn read_tokens(calldata: Vec<usize>) -> (HistoryPage<TokenRow>, Vec<usize>) {
    let clock = Arc::new(FakeClock::default());
    let service = calldata_service(calldata, Arc::clone(&clock)).await;
    let pool = http_pool(ChainId::Ethereum, &[&format!("{}/api", service.url())]);
    let history = EtherscanHistory::new(pool, "a-key", ETHEREUM);
    let owner: Address = OWNER.parse().expect("the owner is an address");
    let deadline = clock.deadline_in(Duration::from_secs(READ_SECONDS));
    let page = timeout(Duration::from_secs(60), history.tokens(owner, 0, deadline, &*clock))
        .await
        .expect("the read finished inside its budget")
        .expect("the service answered");
    let sizes = service.requests().iter().map(|request| param_of(request, "offset")).collect();
    (page, sizes)
}

#[tokio::test]
async fn a_history_read_goes_back_to_large_pages_once_the_large_rows_are_behind() {
    let mut calldata = vec![LARGE_ROW; 30];
    calldata.resize(2_400, 0);
    let (page, sizes) = read_tokens(calldata).await;

    assert!(!page.is_truncated(), "{sizes:?}");
    assert_eq!(page.rows().len(), 2_400, "every row once: {sizes:?}");
    assert_eq!(sizes.last(), Some(&1_000), "{sizes:?}");
}

#[tokio::test]
async fn a_history_read_still_going_at_the_deadline_returns_what_it_has() {
    let (page, sizes) = read_tokens(vec![LARGE_ROW; 1_000]).await;

    assert!(page.is_truncated(), "{sizes:?}");
    assert_eq!(sizes.len() as u64, READ_SECONDS, "{sizes:?}");
    assert_eq!(page.rows().len(), 175, "thirty-five pages of five follow the five refused");
}

#[derive(Debug)]
struct Indexer {
    rows: Vec<NativeRow>,
}

#[async_trait]
impl HistoryApi for Indexer {
    async fn native(
        &self,
        _address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<NativeRow>, EvmError> {
        let rows =
            self.rows.iter().filter(|row| row.block_number >= start_block).cloned().collect();
        Ok(HistoryPage::complete(rows))
    }

    async fn tokens(
        &self,
        _address: Address,
        _start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<TokenRow>, EvmError> {
        Ok(HistoryPage::complete(Vec::new()))
    }

    async fn internal(
        &self,
        _address: Address,
        _start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<InternalRow>, EvmError> {
        Ok(HistoryPage::complete(Vec::new()))
    }
}

async fn quiet_indexer(balance: u128) -> (Harness, Arc<FakeHistory>) {
    let history = FakeHistory::new();
    let empty = fixture("etherscan.json", "empty");
    history.serve(&empty, &empty);
    let harness = Harness::new(Setup::with_history(Arc::clone(&history)));
    harness.watch_owner().await.expect("the owner is watched");
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(balance))));
    (harness, history)
}

fn payment_in(block: u64) -> String {
    serde_json::json!({
        "status": "1",
        "message": "OK",
        "result": [{
            "blockNumber": block.to_string(),
            "timeStamp": "1692001200",
            "hash": format!("0x{}", "5b".repeat(32)),
            "from": PEER,
            "to": OWNER,
            "value": ETH.to_string(),
            "gasUsed": "21000",
            "gasPrice": "20000000000",
            "isError": "0",
        }],
    })
    .to_string()
}

#[tokio::test]
async fn coin_a_contract_pays_back_or_pays_out_is_netted_into_one_record_per_transaction() {
    let history = FakeHistory::new();
    history.serve(&fixture("etherscan.json", "txlist_refund"), &fixture("etherscan.json", "empty"));
    history.serve_internal(&fixture("etherscan.json", "txlistinternal"));
    let harness = Harness::new(Setup::with_history(history));
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(5 * ETH))));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert_eq!(records.len(), 2, "the refunded send and the payout, and nothing else: {records:?}");

    let refunded = records
        .iter()
        .find(|record| record.txid.value().starts_with("0x55aa"))
        .expect("the send the router refunded");
    assert_eq!(refunded.direction, TxDirection::Outgoing);
    assert_eq!(
        refunded.amount.base_units(),
        700_000_000_000_000_000,
        "one coin out and three tenths back"
    );
    assert_eq!(
        refunded.fee.map(Amount::base_units),
        Some(120_000 * 20_000_000_000),
        "the sender's fee, counted once"
    );
    assert_eq!(
        refunded.counterparty.as_deref(),
        Some("0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D")
    );

    let payout = records
        .iter()
        .find(|record| record.txid.value().starts_with("0x66bb"))
        .expect("the payout");
    assert_eq!(payout.direction, TxDirection::Incoming);
    assert_eq!(payout.amount.base_units(), 500_000_000_000_000_000);
    assert_eq!(payout.fee, None, "the contract's caller paid for the gas, not us");
    assert_eq!(payout.detection, TxDetection::Full);
    assert_eq!(payout.height.value(), Some(18_000_030));
}

#[tokio::test]
async fn a_change_only_an_internal_call_explains_gets_no_delta_and_an_unexplained_one_does() {
    const BEFORE_THE_CALLS: u128 = 18_000_010;
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(BEFORE_THE_CALLS)));
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    history.serve_internal(&fixture("etherscan.json", "txlistinternal"));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(5_800_000_000_000_000_000))));
    harness.sync().await.unwrap();
    let explained = harness.records();
    assert!(!explained.is_empty());
    assert!(
        explained.iter().all(|record| record.detection == TxDetection::Full),
        "an internal transfer accounts for the change, so nothing is guessed at: {explained:?}"
    );

    history.serve_internal(&fixture("etherscan.json", "empty"));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6_800_000_000_000_000_000))));
    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "the service may still report it");
    harness.clock.advance(DELTA_DELAY.saturating_sub(Duration::from_secs(1)));
    harness.sync().await.unwrap();
    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "not on a read and not on a pass between reads");

    harness.clock.advance(Duration::from_secs(1));
    harness.sync().await.unwrap();
    let guessed = harness.records();
    assert_eq!(guessed.len(), 1, "{guessed:?}");
    let delta = &guessed[0];
    assert_eq!(delta.detection, TxDetection::BalanceDelta);
    assert_eq!(delta.direction, TxDirection::Incoming);
    assert_eq!(delta.amount.base_units(), ETH);
}

#[tokio::test]
async fn a_coin_or_token_balance_change_is_read_in_the_pass_that_sees_it() {
    let mut token_moved = sheet(5 * ETH);
    token_moved[1] = Some(2_500_000);
    for balances in [sheet(6 * ETH), token_moved] {
        let (harness, history) = quiet_indexer(5 * ETH).await;
        harness.sync().await.unwrap();
        harness.sync().await.unwrap();
        let before = history.reads().len();

        harness.node.always(Method::Call, Answer::ok(&aggregate(&balances)));
        harness.sync().await.unwrap();
        assert_eq!(history.reads().len(), before + 2, "{balances:?}");
    }
}

/// A send moves the nonce even when a payment in exactly offsets what it cost.
#[tokio::test]
async fn a_nonce_change_is_read_even_when_no_balance_moved() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(3)));
    harness.sync().await.unwrap();
    harness.sync().await.unwrap();
    let before = history.reads().len();
    assert_eq!(harness.node.calls_to(Method::GetTransactionCount).len(), 2, "one a pass");
    assert!(
        harness.node.calls_to(Method::GetBalance).is_empty(),
        "the nonce rides with the aggregate, so the balances never fall back to a call each"
    );

    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(4)));
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 2);
}

#[tokio::test]
async fn a_quiet_address_is_read_at_growing_intervals_up_to_the_sweep() {
    let sweep = EvmConfig::default().history_sweep;
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();

    for wait in [60, 120, 240, 480, 600, 600].map(Duration::from_secs) {
        assert!(wait <= sweep);
        let before = history.reads().len();
        harness.clock.advance(wait.saturating_sub(Duration::from_secs(1)));
        harness.sync().await.unwrap();
        assert_eq!(history.reads().len(), before, "not due before {wait:?}");

        harness.clock.advance(Duration::from_secs(1));
        harness.sync().await.unwrap();
        assert_eq!(history.reads().len(), before + 2, "due after {wait:?}");
    }
    assert_eq!(
        history.reads().last().map(|read| read.1),
        Some(TIP - ETHEREUM.indexer_lag_blocks() - ETHEREUM.rescan_overlap_blocks()),
        "from the frontier, so nothing a wait skipped is missed"
    );
    assert_eq!(history.internal_reads().len(), 7, "one first read and six due ones");
}

#[tokio::test]
async fn bug_a_sync_the_user_asked_for_reads_a_quiet_address_at_once() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.sync().await.unwrap();
    let before = history.reads().len();

    harness.adapter.hurry();
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 2);
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 2, "one click is one read");
}

#[tokio::test]
async fn a_cold_address_is_read_on_its_first_pass() {
    let both =
        [watched(7, ChainId::Ethereum, OWNER), watched(8, ChainId::Ethereum, common::SECOND)];
    let (harness, history) = quiet_indexer(0).await;
    harness.sync().await.unwrap();

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheets_on(ETHEREUM, 2, 0))));
    harness.watch(&both).await.unwrap();
    harness.sync().await.unwrap();
    let second: Address = common::SECOND.parse().unwrap();
    let reads = history.reads();
    assert_eq!(reads.iter().filter(|(owner, _)| *owner == second).count(), 2, "{reads:?}");
    assert_eq!(reads.len(), 4, "the address already read had no news");

    let harness = harness.carrying(&[]);
    harness.watch(&both).await.unwrap();
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), 8, "a restart reads every address once");
}

#[tokio::test]
async fn a_change_made_while_the_wallet_was_closed_is_news_after_a_restart() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    let harness = harness.rebuilt_with(&[]).await;
    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "the service may not have the payment yet");

    let before = history.reads().len();
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 2, "so it is asked again");
}

#[tokio::test]
async fn a_change_is_read_every_pass_for_two_minutes_and_then_left_to_the_rereads() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "the service has nothing yet, so nothing is guessed at");

    history.serve(&payment_in(TIP), &fixture("etherscan.json", "empty"));
    let before = history.reads().len();
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 2, "unreported news is read again");
    let records = harness.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].detection, TxDetection::Full);

    harness.clock.advance(Duration::from_secs(119));
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 4, "another change may still be unlisted");
    harness.clock.advance(Duration::from_secs(1));
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), before + 4, "the window has closed");
}

#[tokio::test]
async fn a_payment_listed_half_an_hour_late_is_still_recorded() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    for minute in 1..=30u64 {
        let tip = TIP + minute * 5;
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.sync().await.unwrap();
        harness.clock.advance(Duration::from_secs(60));
    }
    harness.drain();

    history.serve(&payment_in(TIP + 1), &fixture("etherscan.json", "empty"));
    harness.clock.advance(EvmConfig::default().history_sweep);
    harness.sync().await.unwrap();
    let (_, start) = *history.reads().last().expect("the sweep read the service");
    assert!(start <= TIP + 1, "the read started at {start}, above the payment");
    assert_eq!(harness.records().len(), 1);
}

#[tokio::test]
async fn a_reread_emits_a_record_again_only_once_it_changed() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    history.serve(&payment_in(TIP), &fixture("etherscan.json", "empty"));
    harness.sync().await.unwrap();
    assert_eq!(harness.records().len(), 1);

    let refund = serde_json::json!({
        "status": "1",
        "message": "OK",
        "result": [{
            "blockNumber": TIP.to_string(),
            "timeStamp": "1692001200",
            "hash": format!("0x{}", "5b".repeat(32)),
            "from": PEER,
            "to": OWNER,
            "value": (ETH / 2).to_string(),
            "isError": "0",
            "type": "call",
        }],
    });
    history.serve_internal(&refund.to_string());
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 5))));
    harness.clock.advance(Duration::from_secs(60));
    harness.sync().await.unwrap();
    let records = harness.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].amount.base_units(), ETH + ETH / 2, "a call listed later adds to it");

    harness.clock.advance(Duration::from_secs(120));
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), 6, "the next reread came round");
    assert!(harness.records().is_empty(), "and found nothing new");
}

#[tokio::test]
async fn records_the_engine_dropped_with_their_cursor_are_emitted_again() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    history.serve(&payment_in(TIP), &fixture("etherscan.json", "empty"));
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = EvmAdapter::builder(
        ETHEREUM,
        Arc::<FakeNode>::clone(&harness.node),
        Arc::<ControlledCursorStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&harness.clock),
    )
    .history(Arc::<FakeHistory>::clone(&history))
    .build();
    adapter.set_watch_set(&[watched(7, ChainId::Ethereum, OWNER)]).await.unwrap();
    let events = FakeEventSink::new();
    adapter.sync(harness.deadline(), &events).await.unwrap();
    assert_eq!(events.records().len(), 1);
    cursors.discard();

    harness.clock.advance(Duration::from_secs(60));
    adapter.sync(harness.deadline(), &events).await.unwrap();
    assert_eq!(events.records().len(), 1, "the stored cursor no longer vouches for the record");
}

#[tokio::test]
async fn a_transfer_listed_after_its_change_became_a_placeholder_names_it() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 10))));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.unwrap();
    let deltas = harness.records();
    assert_eq!(deltas.len(), 1, "{deltas:?}");
    let placeholder = deltas[0].txid.clone();

    history.serve(&payment_in(TIP + 5), &fixture("etherscan.json", "empty"));
    harness.clock.advance(EvmConfig::default().history_sweep);
    harness.sync().await.unwrap();
    let found = harness.records();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].replaces, Some(placeholder), "the payment accounts for the change");

    harness.clock.advance(EvmConfig::default().history_sweep);
    harness.sync().await.unwrap();
    assert!(
        harness.records().iter().all(|record| record.replaces.is_none()),
        "a placeholder is named once"
    );
}

/// A list with one payment of the owner's, whose nonce the service names.
fn sent_at_nonce(hash: &str, nonce: u64, block: u64) -> String {
    serde_json::json!({
        "status": "1",
        "message": "OK",
        "result": [{
            "blockNumber": block.to_string(),
            "timeStamp": "1692000000",
            "hash": hash,
            "nonce": nonce.to_string(),
            "from": SIGNER,
            "to": PEER,
            "value": "5",
            "gasUsed": "21000",
            "gasPrice": "20000000000",
            "isError": "0",
        }],
    })
    .to_string()
}

/// Past a day, that no node has it doesn't say that it wasn't mined, but another transaction at its
/// nonce does.
#[tokio::test]
async fn a_send_forgotten_by_every_node_ends_once_the_service_lists_another_at_its_nonce() {
    const TWO_DAYS: u64 = 2 * 86_400_000 / ETHEREUM.block_millis;
    let tip = TIP + TWO_DAYS;
    let deep = tip + 1 - u64::from(ETHEREUM.confirmations_target);
    let other = format!("0x{}", "0d".repeat(32));
    for (listed, nonce, block, is_replaced) in [
        (Some(&other), 12, deep, true),
        (Some(&other), 12, deep + 1, false),
        (Some(&other), 11, deep, false),
        (None, 12, deep, false),
    ] {
        let harness = Harness::sent_with(Setup::with_history(FakeHistory::new())).await;
        let txid = harness.stored_txids().await.remove(0);
        harness.clock.advance(Duration::from_hours(48));
        harness.node.quiet(&sheet(5 * ETH));
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
        let history = harness.history.as_ref().expect("a history service");
        let rows = sent_at_nonce(listed.unwrap_or(&txid), nonce, block);
        history.serve(&rows, &fixture("etherscan.json", "empty"));
        for _ in 0..3 {
            harness.sync().await.unwrap();
        }
        let has_ended = harness
            .records()
            .iter()
            .any(|record| record.txid.value() == txid && record.outcome == TxOutcome::Replaced);
        let case = format!("{listed:?} at nonce {nonce} in block {block}");
        assert_eq!(has_ended, is_replaced, "{case}");
        assert_eq!(harness.adapter.in_flight(), usize::from(!is_replaced), "{case}");
    }
}

fn usdc_payments(rows: &[(u64, u8, u64)]) -> String {
    let rows: Vec<Value> = rows
        .iter()
        .map(|&(block, hash, units)| {
            token_row(
                block,
                B256::repeat_byte(hash),
                TokenId::UsdcErc20.contract(),
                &units.to_string(),
            )
        })
        .collect();
    serde_json::json!({"status": "1", "message": "OK", "result": rows}).to_string()
}

/// Modeled on mainnet payments, the second of which the wallet left out of its history.
#[tokio::test]
async fn a_payment_the_service_lists_late_does_not_hide_the_one_after_it() {
    let empty = fixture("etherscan.json", "empty");
    let (harness, history) = quiet_indexer(0).await;
    let show = |block: u64, usdc: u128| {
        let mut balances = sheet(0);
        balances[sheet_index(ETHEREUM, TokenId::UsdcErc20)] = Some(usdc);
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(block))));
        harness.node.always(Method::Call, Answer::ok(&aggregate(&balances)));
    };
    show(TIP, 90_424_400);
    harness.sync().await.unwrap();

    show(TIP + 1, 91_117_967);
    harness.sync().await.unwrap();
    harness.clock.advance(Duration::from_secs(196));
    harness.drain();

    show(TIP + 17, 294_788_727);
    let late = (TIP + 1, 0x09, 693_567);
    history.serve(&empty, &usdc_payments(&[late]));
    harness.sync().await.unwrap();
    assert_eq!(harness.records().len(), 1, "only the late payment is listed");

    history.serve(&empty, &usdc_payments(&[late, (TIP + 17, 0xce, 203_670_760)]));
    harness.clock.advance(Duration::from_secs(12));
    harness.sync().await.unwrap();
    assert!(
        harness.records().iter().any(|record| record.amount.base_units() == 203_670_760),
        "the next pass reads the service again"
    );
}

/// `txlist` also lists the owner's token transfer, as a call that moves no coin.
#[tokio::test]
async fn a_token_transfer_the_owner_sent_carries_its_fee_and_explains_the_coin_it_took() {
    const BEFORE_THE_SEND: u128 = 18_000_000;
    let only_the_send = |key: &str| {
        let mut page: Value = serde_json::from_str(&fixture("etherscan.json", key)).unwrap();
        page["result"]
            .as_array_mut()
            .expect("a page of rows")
            .retain(|row| row["hash"].as_str().expect("a row hash").starts_with("0x22e0"));
        page.to_string()
    };
    let history = FakeHistory::new();
    history.serve(&only_the_send("txlist"), &only_the_send("tokentx"));
    let harness = Harness::new(Setup::with_history(history));
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(BEFORE_THE_SEND)));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(5 * ETH))));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert_eq!(records.len(), 2, "the token record and the call's: {records:?}");
    let of_asset = |asset: AssetId| {
        records.iter().find(|record| record.asset == asset).expect("a record of the asset")
    };
    let fee_wei = 65_000 * 20_000_000_000;
    let sent = of_asset(AssetId::Token(TokenId::UsdtErc20.into()));
    assert_eq!(sent.direction, TxDirection::Outgoing);
    assert_eq!(sent.amount.base_units(), 1_000_000);
    assert_eq!(sent.counterparty.as_deref(), Some(PEER));
    assert_eq!(sent.fee.map(Amount::base_units), Some(fee_wei));
    let call = of_asset(AssetId::Native(ChainId::Ethereum));
    assert_eq!(call.txid, sent.txid);
    assert_eq!(call.amount, Amount::ZERO);
    assert_eq!(call.fee.map(Amount::base_units), Some(fee_wei));

    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(5 * ETH - fee_wei))));
    harness.sync().await.unwrap();
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.detection == TxDetection::Full),
        "the send's own row accounts for the fee, so nothing is guessed at: {records:?}"
    );
}

#[tokio::test]
async fn an_op_stack_send_is_priced_by_its_receipt_rather_than_its_gas() {
    let sent = format!("0x{}", "5d".repeat(32));
    let paid = format!("0x{}", "5e".repeat(32));
    let usdc = TokenId::UsdcBase.contract();
    let gas_price_wei: u128 = 1_000_000;
    let native_row = |hash: &str, from: &str, to: &str, value: u128| {
        serde_json::json!({
            "blockNumber": "18000001",
            "timeStamp": "1692000012",
            "hash": hash,
            "from": from,
            "to": to,
            "value": value.to_string(),
            "gasUsed": "65000",
            "gasPrice": gas_price_wei.to_string(),
            "isError": "0",
        })
    };
    let txlist = serde_json::json!({
        "status": "1",
        "message": "OK",
        "result": [native_row(&sent, OWNER, usdc, 0), native_row(&paid, PEER, OWNER, ETH)],
    });
    let tokentx = serde_json::json!({
        "status": "1",
        "message": "OK",
        "result": [{
            "blockNumber": "18000001",
            "timeStamp": "1692000012",
            "hash": sent,
            "from": OWNER,
            "contractAddress": usdc,
            "to": PEER,
            "value": "1000000",
            "gasUsed": "65000",
            "gasPrice": gas_price_wei.to_string(),
        }],
    });
    let history = FakeHistory::new();
    history.serve(&txlist.to_string(), &tokentx.to_string());
    let harness = Harness::new(Setup { history: Some(history), ..Setup::on(BASE) });
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheets_on(BASE, 1, ETH))));
    let receipt = receipt_for(&sent, 18_000_001).replacen(
        '{',
        &format!(r#"{{"l1Fee":"{L1_FEE_WEI:#x}","#),
        1,
    );
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt));
    harness.sync().await.unwrap();

    let records = harness.records();
    let fee_wei = 21_000 * 20 * GWEI + L1_FEE_WEI;
    let of_asset = |asset: AssetId| {
        records.iter().find(|record| record.asset == asset).expect("a record of the asset")
    };
    let token = of_asset(AssetId::Token(TokenId::UsdcBase.into()));
    assert_eq!(token.fee.map(Amount::base_units), Some(fee_wei), "{records:?}");
    let native: Vec<_> =
        records.iter().filter(|record| record.asset == AssetId::Native(ChainId::Base)).collect();
    let call = native.iter().find(|record| record.txid == token.txid).expect("the call's record");
    assert_eq!(call.fee.map(Amount::base_units), Some(fee_wei), "the call is the same send");
    let payment = native.iter().find(|record| record.txid != token.txid).expect("the payment");
    assert_eq!(payment.fee, None, "the sender paid, not us");
    assert_eq!(
        harness.node.calls_to(Method::GetTransactionReceipt).len(),
        1,
        "only the owner's own send is asked about"
    );

    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 30))));
    harness.clock.advance(Duration::from_secs(60));
    harness.sync().await.unwrap();
    assert_eq!(harness.history.as_ref().unwrap().reads().len(), 4, "the reread came round");
    assert!(harness.records().is_empty(), "and emitted nothing it had emitted before");
    assert_eq!(
        harness.node.calls_to(Method::GetTransactionReceipt).len(),
        1,
        "a mined transaction's receipt is read once"
    );
}

#[tokio::test]
async fn a_call_the_owner_made_is_named_when_it_gives_or_takes_a_permission() {
    let usdc = TokenId::UsdcBase.contract();
    let word = |text: &str| format!("{text:0>64}");
    let approve =
        |value: &str| format!("0x095ea7b3{}{}", word(PEER.trim_start_matches("0x")), word(value));
    let row = |index: u8, from: &str, to: &str, value: u128, input: &str| {
        serde_json::json!({
            "blockNumber": "18000001",
            "timeStamp": "1692000012",
            "hash": format!("0x{}", hex::encode([index; 32])),
            "from": from,
            "to": to,
            "value": value.to_string(),
            "gasUsed": "46000",
            "gasPrice": "1000000",
            "isError": "0",
            "input": input,
        })
    };
    let cut = approve("64")[..60].to_owned();
    let rows = [
        row(1, OWNER, usdc, 0, &approve("64")),
        row(2, OWNER, usdc, 0, &approve("0")),
        row(3, OWNER, usdc, 0, &cut),
        row(4, PEER, OWNER, ETH, &approve("64")),
    ];
    let txlist = serde_json::json!({ "status": "1", "message": "OK", "result": rows });
    let history = FakeHistory::new();
    history.serve(&txlist.to_string(), &fixture("etherscan.json", "empty"));
    let harness = Harness::new(Setup { history: Some(history), ..Setup::on(ETHEREUM) });
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheets_on(ETHEREUM, 1, ETH));
    harness.sync().await.unwrap();

    let records = harness.records();
    let call_of = |index: u8| {
        let txid = format!("0x{}", hex::encode([index; 32]));
        records.iter().find(|record| record.txid.value() == txid).expect("a record").call
    };
    assert_eq!(call_of(1), Some(TxCall::Approval), "{records:?}");
    assert_eq!(call_of(2), Some(TxCall::Revocation));
    assert_eq!(call_of(3), None, "a service cut it short");
    assert_eq!(call_of(4), None, "a stranger's data says nothing about the owner");
}

#[tokio::test]
async fn a_free_key_on_bnb_smart_chain_falls_back_to_logs_and_stops_asking() {
    let history = FakeHistory::new();
    history.refuse(&fixture("etherscan.json", "free_tier_chain"));
    let harness = Harness::new(Setup { history: Some(Arc::clone(&history)), ..Setup::on(BSC) });
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheets_on(BSC, 1, ETH));

    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), 1, "one refusal decides it");
    assert!(!harness.node.calls_to(Method::GetLogs).is_empty(), "the same pass walks logs instead");
    harness.drain();
    harness.node.forget_calls();

    harness.node.quiet(&sheets_on(BSC, 1, 2 * ETH));
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), 1, "the service is not asked again");
    assert!(history.internal_reads().is_empty());
    assert!(!harness.node.calls_to(Method::GetLogs).is_empty());
    let records = harness.records();
    assert!(
        records.iter().any(|record| record.detection == TxDetection::BalanceDelta),
        "native activity shows the way it does without a key: {records:?}"
    );
}

/// Since 1 November 2026 every free Etherscan key shares one pool of calls for Arbitrum One.
const SPENT_POOL: &str = r#"{"status":"0","message":"NOTOK","result":"Community Free API limit reached. Resets 2026-06-24 12:00:00 UTC."}"#;

#[tokio::test]
async fn bug_a_service_with_nothing_left_to_give_leaves_the_history_to_logs_for_an_hour() {
    let history = FakeHistory::new();
    history.refuse(SPENT_POOL);
    let harness =
        Harness::new(Setup { history: Some(Arc::clone(&history)), ..Setup::on(ARBITRUM) });
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheets_on(ARBITRUM, 1, ETH));
    harness.sync().await.unwrap();
    assert!(
        !harness.node.calls_to(Method::GetLogs).is_empty(),
        "a user without a key sees the token transfers, so one with a key should too"
    );
    assert_eq!(history.reads().len(), 1);

    history.serve(&fixture("etherscan.json", "txlist"), &fixture("etherscan.json", "empty"));
    history.accept();
    harness.clock.advance(Duration::from_mins(59));
    harness.sync().await.unwrap();
    assert_eq!(history.reads().len(), 1, "it is left alone for a while");

    harness.clock.advance(Duration::from_mins(1));
    harness.drain();
    harness.node.forget_calls();
    harness.sync().await.unwrap();
    assert!(history.reads().len() > 1, "then it is asked again");
    assert!(!harness.records().is_empty(), "and lists what the logs left out");
    assert!(harness.node.calls_to(Method::GetLogs).is_empty());
}

/// A bot filter answers a proxy or Tor address this way.
#[tokio::test]
async fn bug_a_service_that_refuses_the_caller_leaves_the_history_to_logs() {
    for status in ["403 Forbidden", "401 Unauthorized"] {
        let service = LoopbackHttp::start(move |_| (status, String::from("<html>no</html>")))
            .await
            .expect("the loopback service starts");
        let pool = http_pool(ChainId::Ethereum, &[&format!("{}/api", service.url())]);
        let node = FakeNode::new();
        node.quiet(&sheet(ETH));
        let clock = Arc::new(FakeClock::default());
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = EvmAdapter::builder(
            ETHEREUM,
            Arc::<FakeNode>::clone(&node),
            cursors,
            Arc::<FakeClock>::clone(&clock),
        )
        .history(Arc::new(EtherscanHistory::keyless(pool, ETHEREUM)))
        .build();
        let owner = watched(7, ChainId::Ethereum, OWNER);
        adapter.set_watch_set(&[owner]).await.unwrap();
        for _ in 0..2 {
            let deadline = clock.deadline_in(Duration::from_secs(60));
            adapter.sync(deadline, &FakeEventSink::new()).await.unwrap();
        }
        assert!(!node.calls_to(Method::GetLogs).is_empty(), "{status}: nothing else lists tokens");
        assert_eq!(service.requests().len(), 1, "{status}");
    }
}

/// Keyless Routescan allows 10,000 requests a day, and Ethereum and Avalanche both use it.
#[tokio::test]
async fn a_wallet_with_many_addresses_sweeps_each_of_them_less_often() {
    const HALF_A_DAYS_LIMIT: usize = 5_000;
    for count in [1u8, 10, 40] {
        let history = FakeHistory::new();
        let harness = Harness::new(Setup::with_history(Arc::clone(&history)));
        let addresses: Vec<WatchedAddress> = (1..=count)
            .map(|index| {
                let address = Address::repeat_byte(index).to_checksum(None);
                watched(index.into(), ChainId::Ethereum, &address)
            })
            .collect();
        harness.watch(&addresses).await.unwrap();
        harness.node.quiet(&sheets_on(ETHEREUM, addresses.len(), 0));
        for _ in 0..24 * 60 / 5 {
            harness.sync().await.unwrap();
            harness.clock.advance(Duration::from_mins(5));
        }
        let asked = history.reads().len() + history.internal_reads().len();
        assert!(asked < HALF_A_DAYS_LIMIT, "{count} addresses asked {asked} times in a day");
        assert!(asked > usize::from(count) * 3, "{count} addresses are still swept");
    }
}

#[tokio::test]
async fn an_internal_read_names_the_chain_and_the_key_and_no_last_block() {
    let owner: Address = OWNER.parse().unwrap();
    let service = history_service(Vec::new()).await;
    let pool = http_pool(ChainId::Bsc, &[&format!("{}/api", service.url())]);
    let etherscan = EtherscanHistory::new(pool, "a-key", BSC);
    let clock = FakeClock::default();
    timeout(Duration::from_secs(20), etherscan.internal(owner, 10, Deadline::NEVER, &clock))
        .await
        .expect("the read finished inside its budget")
        .expect("the service answered");
    let requests = service.requests();
    let line = request_line(&requests[0]);
    assert!(line.contains("chainid=56&"), "{line}");
    assert!(line.contains("action=txlistinternal&"), "{line}");
    assert!(line.contains("&startblock=10&"), "{line}");
    assert!(!line.contains("endblock"), "{line}");
    assert!(line.contains("&apikey=a-key"), "{line}");
}

#[tokio::test]
async fn a_keyless_service_is_sent_no_key() {
    let owner: Address = OWNER.parse().unwrap();
    let service = history_service(Vec::new()).await;
    let pool = http_pool(ChainId::Avalanche, &[&format!("{}/api", service.url())]);
    let routescan = EtherscanHistory::keyless(pool, AVALANCHE);
    assert!(format!("{routescan:?}").contains("has_key: false"), "{routescan:?}");
    let clock = FakeClock::default();
    timeout(Duration::from_secs(20), routescan.native(owner, 10, Deadline::NEVER, &clock))
        .await
        .expect("the read finished inside its budget")
        .expect("the service answered");
    let requests = service.requests();
    let line = request_line(&requests[0]);
    assert!(line.contains("action=txlist&"), "{line}");
    assert!(line.contains("&startblock=10&"), "{line}");
    assert!(!line.contains("apikey"), "{line}");
}

#[tokio::test]
async fn bug_one_wrong_tip_does_not_move_the_history_read_past_the_chain() {
    const ANOTHER_NETWORKS_TIP: u64 = 536_000_000;
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    for tip in [ANOTHER_NETWORKS_TIP, TIP + 5] {
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.clock.advance(EvmConfig::default().history_sweep);
        harness.sync().await.unwrap();
    }

    let (_, start) = *history.reads().last().expect("the sweep read the service");
    assert!(start <= TIP + 5, "the read starts at {start}, so no later payment is ever listed");
}

/// Withdrawn stake arrives without a transaction, so no list ever names it.
#[tokio::test]
async fn bug_a_row_that_explained_one_change_does_not_explain_the_next_after_a_restart() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    history.serve(&payment_in(TIP), &fixture("etherscan.json", "empty"));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();

    let harness = harness.rebuilt_with(&[]).await;
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(9 * ETH))));
    harness.sync().await.unwrap();
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.unwrap();
    let deltas: Vec<_> = harness
        .records()
        .into_iter()
        .filter(|record| record.detection == TxDetection::BalanceDelta)
        .map(|record| record.amount.base_units())
        .collect();
    assert_eq!(deltas, [3 * ETH], "the listed payment was one coin and already judged");
}

async fn deltas_of_withdrawn_stake(harness: &Harness, balance: u128) -> Vec<u128> {
    harness.drain();
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 50))));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(balance + 3 * ETH))));
    harness.sync().await.expect("the pass completes");
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.expect("the pass completes");
    let records = harness.records().into_iter();
    records
        .filter(|record| record.detection == TxDetection::BalanceDelta)
        .map(|record| record.amount.base_units())
        .collect()
}

#[tokio::test]
async fn bug_a_payment_the_first_balance_already_counts_does_not_explain_the_next_change() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    history.serve(&payment_in(TIP - 10), &fixture("etherscan.json", "empty"));
    harness.sync().await.unwrap();
    assert_eq!(harness.records().len(), 1, "the payment is listed by the first read");

    assert_eq!(deltas_of_withdrawn_stake(&harness, 5 * ETH).await, [3 * ETH]);
}

/// The first change became a balance delta before the service listed its payment.
#[tokio::test]
async fn bug_a_payment_listed_beside_a_later_change_does_not_explain_it() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 10))));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.unwrap();
    assert_eq!(harness.records().len(), 1, "the change is judged");

    history.serve(&payment_in(TIP + 5), &fixture("etherscan.json", "empty"));
    assert_eq!(deltas_of_withdrawn_stake(&harness, 6 * ETH).await, [3 * ETH]);
}

/// The service can be a block ahead of the node that gives the balance.
#[tokio::test]
async fn bug_a_payment_listed_before_the_balance_shows_it_still_explains_its_own_change() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    harness.drain();

    let mut listed: Value = serde_json::from_str(&payment_in(TIP + 1)).unwrap();
    let mut second = listed["result"][0].clone();
    second["blockNumber"] = Value::String((TIP + 2).to_string());
    second["hash"] = Value::String(B256::repeat_byte(0x5c).to_string());
    listed["result"].as_array_mut().expect("a page of rows").push(second);
    history.serve(&listed.to_string(), &fixture("etherscan.json", "empty"));
    for (height, balance) in [(TIP + 1, 6 * ETH), (TIP + 2, 7 * ETH)] {
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(height))));
        harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(balance))));
        harness.sync().await.unwrap();
    }
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.detection == TxDetection::Full),
        "each payment has its row, so a delta shows the second one twice: {records:?}"
    );
}

/// Before v0.4.0 a cursor named no block for its judged balance.
#[tokio::test]
async fn bug_a_payment_mined_before_the_first_pass_after_an_update_explains_its_own_change() {
    let stored = serde_json::json!({
        "version": 1,
        "forwardTo": TIP - 1_000,
        "backfillFrom": 0,
        "nativeBalance": 5 * ETH,
        "nativeNonce": 0,
        "settledThrough": 0,
    });
    for is_first_read_refused in [true, false] {
        let (mut harness, history) = quiet_indexer(6 * ETH).await;
        let cursor = CursorBytes::new(stored.to_string().into_bytes());
        harness
            .cursors
            .advance(CursorScope::Address(7), ScanStream::EvmLogScan, cursor)
            .await
            .unwrap();
        if is_first_read_refused {
            history.refuse(&fixture("etherscan.json", "rate_limited"));
        }
        harness.sync().await.unwrap();
        assert!(!history.reads().is_empty(), "the first pass asks the service");
        assert!(harness.records().is_empty(), "the service may still list the payment");

        let listing = FakeHistory::new();
        listing.serve(&payment_in(TIP - 10), &fixture("etherscan.json", "empty"));
        harness.history = Some(listing);
        let harness = harness.rebuilt_with(&[]).await;
        harness.sync().await.unwrap();
        harness.clock.advance(DELTA_DELAY);
        harness.sync().await.unwrap();
        let records = harness.records();
        assert!(!records.is_empty(), "the service lists the payment");
        assert!(
            records.iter().all(|record| record.detection == TxDetection::Full),
            "the payment has its own row, so a delta shows it twice: {records:?}"
        );
    }
}

#[tokio::test]
async fn bug_a_key_the_history_service_rejects_leaves_the_history_to_logs() {
    let history = FakeHistory::new();
    history.refuse(&fixture("etherscan.json", "bad_key"));
    let harness = Harness::new(Setup { history: Some(history), ..Setup::on(ARBITRUM) });
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheets_on(ARBITRUM, 1, ETH));
    harness.sync().await.unwrap();
    harness.sync().await.unwrap();
    assert!(
        !harness.node.calls_to(Method::GetLogs).is_empty(),
        "without a key the wallet reads token transfers from logs, and a revoked one is no better"
    );
}

/// Etherscan's documented answer when it runs out of time for a query.
#[tokio::test]
async fn bug_a_busy_history_service_defers_a_change_like_any_other_outage() {
    let (harness, history) = quiet_indexer(5 * ETH).await;
    harness.sync().await.unwrap();
    let busy = "Unexpected err, timeout occurred or server too busy. Please try again later";
    let refusal = serde_json::json!({"status": "0", "message": "NOTOK", "result": busy});
    history.refuse(&refusal.to_string());

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();
    harness.clock.advance(DELTA_DELAY);
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(records.is_empty(), "the service may still list the payment: {records:?}");
}

/// The service reports both with HTTP 200.
#[tokio::test]
async fn a_busy_or_unreadable_history_host_is_passed_over_for_the_next() {
    let busy = fixture("etherscan.json", "rate_limited");
    for body in [busy, String::from("<html>502 Bad Gateway</html>")] {
        let failing = history_service(vec![body.clone()]).await;
        let working = history_service(vec![payment_in(TIP)]).await;
        let urls = [&failing, &working].map(|service| format!("{}/api", service.url()));
        let pool = http_pool(ChainId::Avalanche, &[&urls[0], &urls[1]]);
        let history = EtherscanHistory::keyless(pool, AVALANCHE);
        let owner: Address = OWNER.parse().unwrap();
        let clock = FakeClock::default();
        let read = history.native(owner, 0, Deadline::NEVER, &clock);
        let read = timeout(Duration::from_secs(20), read).await.expect("the read finished in time");
        assert_eq!(failing.requests().len(), 1, "it is asked first: {body}");
        let listed = read.map(|page| page.rows().len());
        assert!(matches!(listed, Ok(1)), "{body}: {listed:?}");
    }
}

/// Etherscan's free plan allows three calls a second.
#[tokio::test]
async fn bug_a_rate_limit_partway_through_a_history_keeps_the_pages_already_read() {
    const ROWS: usize = 4_500;
    let has_refused = AtomicBool::new(false);
    let service = LoopbackHttp::start(move |request| {
        let (page, size) = (param_of(request, "page"), param_of(request, "offset"));
        if page == 4 && !has_refused.swap(true, Ordering::SeqCst) {
            return ("200 OK", fixture("etherscan.json", "rate_limited"));
        }
        let rows: Vec<Value> = ((page - 1) * size..ROWS.min(page * size))
            .map(|index| {
                let block = 18_000_000 + index as u64;
                token_row(block, B256::from(U256::from(index)), common::USDT, "1000000")
            })
            .collect();
        ("200 OK", serde_json::json!({"status": "1", "message": "OK", "result": rows}).to_string())
    })
    .await
    .expect("the loopback service starts");
    let pool = http_pool(ChainId::Ethereum, &[&format!("{}/api", service.url())]);
    let history = EtherscanHistory::new(pool, "a-key", ETHEREUM);
    let owner: Address = OWNER.parse().unwrap();

    let clock = FakeClock::default();
    let read = timeout(Duration::from_secs(20), history.tokens(owner, 0, Deadline::NEVER, &clock))
        .await
        .expect("the read finished inside its budget");
    let rows = read.as_ref().map(|page| page.rows().len());
    assert!(
        matches!(rows, Ok(3_000..)),
        "three pages of a thousand rows came back before the refusal: {rows:?}"
    );
}

async fn recorded_over(
    passes: usize,
    clock: &Arc<FakeClock>,
    history: Arc<dyn HistoryApi>,
    addresses: &[WatchedAddress],
) -> HashSet<(i64, u64)> {
    let node = FakeNode::new();
    node.quiet(&sheets_on(ETHEREUM, addresses.len(), ETH));
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter = EvmAdapter::builder(ETHEREUM, node, cursors, Arc::<FakeClock>::clone(clock))
        .history(history)
        .build();
    adapter.set_watch_set(addresses).await.expect("the addresses are watched");
    let events = FakeEventSink::new();
    for _ in 0..passes {
        let deadline = clock.deadline_in(Duration::from_secs(120));
        adapter.sync(deadline, &events).await.expect("the pass completes");
        clock.advance(EvmConfig::default().history_sweep);
    }
    let records = events.records();
    records.iter().filter_map(|record| Some((record.address_id, record.height.value()?))).collect()
}

/// Etherscan's documented answer to a query over more rows than it can list in time.
#[tokio::test]
async fn bug_an_address_whose_history_cannot_be_listed_does_not_hide_the_next_ones() {
    const PAID_AT: u64 = 18_000_000;
    let service = LoopbackHttp::start(|request| {
        let line = request_line(request);
        let body = if line.contains(OWNER) {
            let refusal = "Query Timeout occured. Please select a smaller result dataset";
            serde_json::json!({"status": "0", "message": "NOTOK", "result": refusal}).to_string()
        } else if line.contains("action=txlist&") {
            payment_in(PAID_AT).replace(OWNER, common::SECOND)
        } else {
            EMPTY_PAGE.to_owned()
        };
        ("200 OK", body)
    })
    .await
    .expect("the loopback service starts");
    let pool = http_pool(ChainId::Ethereum, &[&format!("{}/api", service.url())]);
    let history = Arc::new(EtherscanHistory::new(pool, "a-key", ETHEREUM));
    let both =
        [watched(7, ChainId::Ethereum, OWNER), watched(8, ChainId::Ethereum, common::SECOND)];

    let recorded = recorded_over(5, &Arc::new(FakeClock::default()), history, &both).await;
    assert!(
        recorded.contains(&(8, PAID_AT)),
        "the service lists the second address, but no pass asks about it after the first fails"
    );
}

/// Like `EtherscanHistory`, it reads nothing of a list once the deadline has passed.
#[derive(Debug)]
struct SlowTransactions {
    rows: Vec<NativeRow>,
    clock: Arc<FakeClock>,
}

fn nothing_by<T>(deadline: Deadline, clock: &dyn Clock) -> HistoryPage<T> {
    if deadline.is_expired(clock) {
        HistoryPage::truncated(Vec::new())
    } else {
        HistoryPage::complete(Vec::new())
    }
}

#[async_trait]
impl HistoryApi for SlowTransactions {
    async fn native(
        &self,
        _address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<NativeRow>, EvmError> {
        let mut listed = Vec::new();
        for row in self.rows.iter().filter(|row| row.block_number >= start_block) {
            if deadline.is_expired(clock) {
                return Ok(HistoryPage::truncated(listed));
            }
            self.clock.advance(Duration::from_secs(10));
            listed.push(row.clone());
        }
        Ok(HistoryPage::complete(listed))
    }

    async fn tokens(
        &self,
        _address: Address,
        _start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<TokenRow>, EvmError> {
        Ok(nothing_by(deadline, clock))
    }

    async fn internal(
        &self,
        _address: Address,
        _start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<InternalRow>, EvmError> {
        Ok(nothing_by(deadline, clock))
    }
}

fn sent_in(block: u64) -> NativeRow {
    NativeRow {
        nonce: None,
        call: None,
        block_number: block,
        timestamp: 1_692_000_000,
        hash: B256::from(U256::from(block)),
        from: OWNER.parse().expect("the owner is an address"),
        to: Some(PEER.parse().expect("the peer is an address")),
        value: GWEI,
        gas_used: Some(21_000),
        gas_price: Some(20 * GWEI),
        is_failed: false,
    }
}

#[tokio::test]
async fn bug_a_history_whose_transactions_alone_fill_a_pass_is_still_read_to_its_end() {
    let rows: Vec<NativeRow> = (0..20).map(|index| sent_in(12_000_000 + index * 100_000)).collect();
    let listed = rows.len();
    let clock = Arc::new(FakeClock::default());
    let history = Arc::new(SlowTransactions { rows, clock: Arc::clone(&clock) });
    let recorded =
        recorded_over(10, &clock, history, &[watched(7, ChainId::Ethereum, OWNER)]).await;
    assert_eq!(
        recorded.len(),
        listed,
        "ten passes have time for a hundred and twenty rows, but each one starts over from the \
         first: {recorded:?}"
    );
}

/// Each batch of receipts takes seven seconds, as it can over Tor.
async fn base_with_a_long_history(receipt: &str) -> (EvmAdapter, Arc<FakeClock>) {
    let rows = (0..600).map(|index| sent_in(17_000_000 + index)).collect();
    let indexer = Indexer { rows };
    let node = FakeNode::new();
    node.quiet(&sheets_on(BASE, 1, ETH));
    node.always(Method::GetTransactionReceipt, Answer::ok(receipt));
    let clock = Arc::new(FakeClock::default());
    let delay = Duration::from_secs(7);
    let slow = SlowCalls::new(node, &clock, Method::GetTransactionReceipt, delay);
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter = EvmAdapter::builder(BASE, slow, cursors, Arc::<FakeClock>::clone(&clock))
        .history(Arc::new(indexer))
        .build();
    adapter
        .set_watch_set(&[watched(7, ChainId::Base, OWNER)])
        .await
        .expect("the address is watched");
    (adapter, clock)
}

/// The OP Stack's deposit specification: a deposit an account makes at the portal itself keeps that
/// account as its sender, mints for it, and then moves the value, at a gas price of zero.
#[tokio::test]
async fn bug_coin_bridged_to_oneself_through_the_portal_is_income() {
    use TxDirection::{Incoming, Outgoing, SelfTransfer};
    let deposit = format!("0x{}", "5d".repeat(32));
    for (to, mint_wei, direction, amount) in [
        (OWNER, Some(ETH), Incoming, ETH),
        (OWNER, Some(3 * ETH), Incoming, 3 * ETH),
        (OWNER, None, SelfTransfer, ETH),
        (PEER, Some(ETH), Outgoing, 0),
    ] {
        let txlist = serde_json::json!({"status": "1", "message": "OK", "result": [{
            "blockNumber": "18000001",
            "timeStamp": "1692000012",
            "hash": deposit,
            "from": OWNER,
            "to": to,
            "value": ETH.to_string(),
            "gasUsed": "21000",
            "gasPrice": "0",
            "isError": "0",
        }]});
        let history = FakeHistory::new();
        history.serve(&txlist.to_string(), &fixture("etherscan.json", "empty"));
        let harness = Harness::new(Setup { history: Some(history), ..Setup::on(BASE) });
        harness.watch_owner().await.unwrap();
        harness.node.quiet(&sheets_on(BASE, 1, ETH));
        let receipt = receipt_for(&deposit, 18_000_001).replace("0x4a817c800", "0x0");
        harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt));
        let mint = mint_wei.map_or_else(|| String::from("null"), quantity);
        harness.node.always(
            Method::GetTransactionByHash,
            Answer::ok(&format!(r#"{{"hash":"{deposit}","type":"0x7e","mint":{mint}}}"#)),
        );
        harness.sync().await.unwrap();

        let records = harness.records();
        let [record] = records.as_slice() else { panic!("one row: {records:?}") };
        assert_eq!(record.direction, direction, "{to} {mint_wei:?}");
        assert_eq!(record.amount.base_units(), amount, "{to} {mint_wei:?}");
        assert_eq!(record.fee, Some(Amount::ZERO));
        harness.clock.advance(Duration::from_secs(60));
        harness.sync().await.unwrap();
        assert_eq!(harness.node.calls_to(Method::GetTransactionByHash).len(), 1, "it is read once");
    }
}

#[tokio::test(start_paused = true)]
async fn an_op_stack_history_too_long_to_price_in_one_pass_is_priced_over_the_next_ones() {
    let landed =
        common::receipt("success").replacen('{', &format!(r#"{{"l1Fee":"{L1_FEE_WEI:#x}","#), 1);
    let (adapter, clock) = base_with_a_long_history(&landed).await;
    let events = FakeEventSink::new();

    let mut fees = HashMap::new();
    let mut passes = 0;
    loop {
        passes += 1;
        let deadline = clock.deadline_in(Duration::from_secs(120));
        let progress = adapter.sync(deadline, &events).await.expect("the pass completes");
        fees.extend(events.records().into_iter().map(|record| (record.txid, record.fee)));
        if progress.is_history_complete {
            break;
        }
    }
    assert_eq!(passes, 2);
    assert_eq!(fees.len(), 600);
    let priced = Amount::from_base_units(65_000 * 20 * GWEI + L1_FEE_WEI);
    assert!(fees.values().all(|fee| *fee == Some(priced)), "a fee leaves out the L1 data fee");
}

#[tokio::test(start_paused = true)]
async fn bug_a_pass_that_prices_a_long_op_stack_history_still_reports_its_balances() {
    let (adapter, clock) = base_with_a_long_history("null").await;
    let events = FakeEventSink::new();

    let progress = adapter.sync(clock.deadline_in(Duration::from_secs(120)), &events).await;
    let reported = balances(&events.drain()).len();
    assert!(
        progress.is_ok() && reported == sheets_on(BASE, 1, ETH).len(),
        "indexed reads stop at the deadline and a pass always reads balances, but {reported} were \
         reported and the pass answered {progress:?}"
    );
}
