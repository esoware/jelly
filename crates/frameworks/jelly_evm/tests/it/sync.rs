use std::collections::{HashMap, HashSet};
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CursorBytes, CursorScope,
    CursorStore as _, CustomToken, ScanStream, TokenId, TxDetection, TxDirection, TxOutcome,
    TxRecord, WalletEvent, confirmations,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, balances, records},
};
use jelly_evm::{EvmAdapter, EvmConfig, EvmParams, Method};
use serde_json::Value;
use tokio::time::timeout;

use crate::common::{
    Answer, BASE, BSC, Call, ETH, ETHEREUM, FakeNode, GWEI, Harness, L1_FEE_WEI, OPTIMISM, OWNER,
    PEER, POLYGON, SECOND, SHEET_ENTRIES, SIGNER, Setup, SlowCalls, TIP, TIP_HEX, aggregate,
    fixture, pinned, quantity, receipt, receipt_for, request, sheet, sheet_index, sheets_on,
    watched, word,
};

fn logs(key: &str) -> String {
    fixture("get_logs.json", key)
}

#[tokio::test]
async fn one_pass_reads_the_tip_the_history_and_the_balances_and_stores_a_cursor() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    // The sender-side filter goes first and gets the recorded window.
    harness.node.on(Method::GetLogs, Answer::ok(&logs("result")));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    let mut answered = sheet(5 * ETH);
    answered[sheet_index(ETHEREUM, TokenId::UsdtErc20)] = Some(2_500_000);
    harness.node.always(Method::Call, Answer::ok(&aggregate(&answered)));

    let progress = harness.sync().await.unwrap();
    assert_eq!(progress.chain, ChainId::Ethereum);
    assert_eq!(progress.tip_height, Some(TIP));
    assert_eq!(progress.synced_height, Some(TIP));

    let drained = harness.drain();
    let balances = balances(&drained);
    assert_eq!(balances.len(), SHEET_ENTRIES, "one coin and every token");
    assert_eq!(balances[0].2.base_units(), 5 * ETH);

    let records = records(&drained);
    assert_eq!(
        records.len(),
        2,
        "the duplicate, the foreign contract, the removed log and the positionless one all go"
    );
    let incoming = &records[0];
    assert_eq!(incoming.direction, TxDirection::Incoming);
    assert_eq!(incoming.asset, AssetId::Token(TokenId::UsdtErc20.into()));
    assert_eq!(incoming.amount.base_units(), 2_500_000);
    assert_eq!(incoming.counterparty.as_deref(), Some(PEER));
    assert_eq!(incoming.height, Some(18_000_000));
    assert_eq!(incoming.timestamp, Some(1_692_000_000));
    assert_eq!(incoming.confirmations, confirmations(Some(18_000_000), TIP));
    assert_eq!(incoming.detection, TxDetection::Full);
    assert_eq!(incoming.address_id, 7);
    assert_eq!(incoming.fee, None, "a log carries no fee");

    let outgoing = &records[1];
    assert_eq!(outgoing.direction, TxDirection::Outgoing);
    assert_eq!(outgoing.amount.base_units(), 1_000_000);

    let cursor = harness.stored_cursor().await;
    assert_eq!(cursor.get("version").and_then(Value::as_u64), Some(1));
    assert_eq!(cursor.get("forwardTo").and_then(Value::as_u64), Some(TIP));
    assert_eq!(
        cursor.get("nativeBalance").and_then(Value::as_u64),
        Some(5_000_000_000_000_000_000),
        "the balance is remembered, so a later change can be told from a cold start"
    );
}

#[tokio::test]
async fn a_window_covers_every_watched_address_in_two_requests() {
    let harness = Harness::new(Setup::default().one_window());
    harness
        .watch(&[
            watched(7, ChainId::Ethereum, OWNER),
            watched(8, ChainId::Ethereum, SECOND),
            watched(9, ChainId::Ethereum, PEER),
        ])
        .await
        .unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheets_on(ETHEREUM, 3, 0))));

    harness.sync().await.unwrap();
    assert_eq!(
        harness.node.calls_to(Method::GetLogs).len(),
        2,
        "three addresses, one window, two filters"
    );
    let filters = harness.node.calls_to(Method::GetLogs);
    let sending = &filters[0];
    assert_eq!(
        sending.params.matches("0x000000000000000000000000").count(),
        3,
        "every watched address rides in one topic array: {}",
        sending.params
    );
    assert_eq!(harness.node.calls_to(Method::Call).len(), 1, "one aggregate covers every balance");
}

#[tokio::test]
async fn a_transfer_between_two_watched_addresses_is_recorded_against_both() {
    let harness = Harness::new(Setup::default().one_window());
    harness
        .watch(&[watched(7, ChainId::Ethereum, OWNER), watched(8, ChainId::Ethereum, PEER)])
        .await
        .unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.on(Method::GetLogs, Answer::ok(&logs("result")));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheets_on(ETHEREUM, 2, 0))));

    harness.sync().await.unwrap();
    let records = harness.records();
    let owner_rows = records.iter().filter(|record| record.address_id == 7).count();
    let peer_rows = records.iter().filter(|record| record.address_id == 8).count();
    assert_eq!(owner_rows, 2, "both transfers name the owner");
    assert_eq!(peer_rows, 2, "and both name the peer");
    assert!(
        records
            .iter()
            .any(|record| record.address_id == 8 && record.direction == TxDirection::Outgoing),
        "the peer sent one of them"
    );
}

#[tokio::test]
async fn an_unexplained_native_change_becomes_a_balance_delta_record() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(5 * ETH))));
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(7 * ETH))));
    harness.sync().await.unwrap();

    let records = harness.records();
    let delta = &records[0];
    assert_eq!(delta.detection, TxDetection::BalanceDelta);
    assert_eq!(delta.outcome, TxOutcome::Unknown);
    assert_eq!(delta.direction, TxDirection::Incoming);
    assert_eq!(delta.amount.base_units(), 2 * ETH);
    assert_eq!(delta.address_id, 7);
    assert!(delta.txid.value().starts_with("delta:"), "{}", delta.txid.value());
}

#[tokio::test]
async fn bug_a_transfer_from_a_node_that_leaves_out_the_time_is_dated_by_its_block() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(ETH));
    let undated = logs("result").replace("blockTimestamp", "someTimestamp");
    harness.node.on(Method::GetLogs, Answer::ok(&undated));
    harness.node.always(Method::GetBlockByNumber, Answer::ok(r#"{"timestamp":"0x64d9df00"}"#));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert!(!records.is_empty());
    for record in &records {
        assert_eq!(record.timestamp, Some(0x64d9_df00), "{record:?}");
    }
    let asked = harness.node.calls_to(Method::GetBlockByNumber);
    let heights: HashSet<Option<u64>> = records.iter().map(|record| record.height).collect();
    assert_eq!(asked.len(), heights.len(), "each block once: {asked:?}");
}

#[tokio::test]
async fn an_op_stack_send_explains_its_l1_data_fee_and_yields_no_delta_record() {
    const GAS_FEE_WEI: u128 = 21_000 * 20 * GWEI;
    let harness = Harness::new(Setup::on(BASE).one_window());
    harness.watch(&[watched(7, ChainId::Base, SIGNER)]).await.unwrap();
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(12)));
    harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    harness.node.always(Method::Call, Answer::ok(&word(L1_FEE_WEI)));
    let payment = pinned(PEER, BASE.native(), ETH, 30 * GWEI, GWEI, 21_000);
    let signed = harness.send(&payment).await;
    harness.node.forget_calls();
    harness.drain();

    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::Unreachable);
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheets_on(BASE, 1, 5 * ETH))));
    harness.sync().await.unwrap();
    harness.drain();

    let landed = receipt_for(signed.txid.value(), TIP - 50).replacen(
        '{',
        &format!(r#"{{"l1Fee":"{L1_FEE_WEI:#x}","#),
        1,
    );
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&landed));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    let left = 4 * ETH - GAS_FEE_WEI - L1_FEE_WEI;
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheets_on(BASE, 1, left))));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert!(!records.is_empty(), "the landed send is recorded");
    assert!(
        records.iter().all(|record| record.detection == TxDetection::Full),
        "the receipt's gas and L1 data fee explain the change: {records:?}"
    );
}

#[tokio::test]
async fn an_incoming_payment_in_the_pass_a_send_lands_is_still_recorded() {
    const FEE_WEI: u128 = 65_000 * 20 * GWEI;
    let harness = sent_and_unmined().await;

    // A peer pays two coins in the same interval.
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH - FEE_WEI))));
    harness.sync().await.unwrap();

    let records = harness.records();
    let delta = records.iter().find(|record| record.detection == TxDetection::BalanceDelta);
    assert!(
        delta.is_some_and(|record| record.direction == TxDirection::Incoming
            && record.amount.base_units() == 2 * ETH),
        "the receipt explains its own value and fee and nothing more: {records:?}"
    );
}

#[tokio::test]
async fn a_send_reported_in_an_earlier_pass_does_not_hide_a_later_native_change() {
    let harness = Harness::sent().await;
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    let inside_the_window = receipt_for(&harness.stored_txids().await[0], TIP - 1);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&inside_the_window));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(4 * ETH))));
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH))));
    harness.sync().await.unwrap();

    let records = harness.records();
    let delta = records.iter().find(|record| record.detection == TxDetection::BalanceDelta);
    assert!(
        delta.is_some_and(|record| record.direction == TxDirection::Incoming
            && record.amount.base_units() == 2 * ETH),
        "a receipt reported a pass ago explains nothing this pass saw: {records:?}"
    );
}

/// A block can land between the receipt read and the balance read.
#[tokio::test]
async fn a_send_the_balance_shows_before_its_receipt_is_recorded_once() {
    const FEE_WEI: u128 = 65_000 * 20 * GWEI;
    let harness = sent_and_unmined().await;

    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(4 * ETH - FEE_WEI))));
    harness.sync().await.unwrap();
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt("success")));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert_eq!(records.len(), 1, "the send and nothing else: {records:?}");
    assert!(records.iter().all(|record| record.detection == TxDetection::Full), "{records:?}");
}

/// A receipt can come from a node ahead of the one that read the balance.
#[tokio::test]
async fn a_receipt_read_ahead_of_the_balance_is_counted_once_the_balance_shows_the_send() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    let harness = sent_and_unmined().await;

    let inside_the_window = receipt_for(&harness.stored_txids().await[0], TIP - 1);
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&inside_the_window));
    harness.sync().await.unwrap();

    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(6 * ETH - FEE_WEI))));
    harness.sync().await.unwrap();

    let records = harness.records();
    let deltas: Vec<_> =
        records.iter().filter(|record| record.detection == TxDetection::BalanceDelta).collect();
    assert_eq!(deltas.len(), 1, "{records:?}");
    assert!(
        deltas.iter().all(|record| record.direction == TxDirection::Incoming
            && record.amount.base_units() == 2 * ETH),
        "the payment in, and none of the send: {records:?}"
    );
}

/// The receipt's node can be a whole confirmation target ahead of the balance's, which on
/// BNB Smart Chain is under seven seconds.
#[tokio::test]
async fn a_send_retired_before_the_balance_shows_it_is_not_recorded_again_as_a_delta() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    let harness = sent_and_unmined().await;
    let txid = harness.stored_txids().await.remove(0);

    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, TIP - 20)));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0, "the send is retired");

    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(4 * ETH - FEE_WEI))));
    harness.sync().await.unwrap();

    let records = harness.records();
    let deltas: Vec<_> =
        records.iter().filter(|record| record.detection == TxDetection::BalanceDelta).collect();
    assert!(
        deltas.is_empty(),
        "the balance drop is the wallet's own send, which its receipt already recorded, so it \
         must not be recorded a second time as an unknown payment out: {deltas:?}"
    );
}

fn own_sheets(signer: u128, peer: u128) -> Answer {
    Answer::ok(&aggregate(&[sheet(signer), sheet(peer)].concat()))
}

fn heights(harness: &Harness, tip: u64, at_balances: u64) {
    for height in [tip, at_balances] {
        harness.node.on(Method::BlockNumber, Answer::ok(&quantity(u128::from(height))));
    }
}

async fn sent_and_unmined() -> Harness {
    let harness = Harness::sent().await;
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::Unreachable);
    harness.sync().await.expect("the pass succeeds");
    harness.drain();
    harness
}

async fn paid_to_own_address() -> (Harness, String) {
    paid_to_own_address_after_balances_at(TIP).await
}

async fn paid_to_own_address_after_balances_at(height: u64) -> (Harness, String) {
    let harness = Harness::sent().await;
    let txid = harness.stored_txids().await.remove(0);
    let own = [watched(7, ChainId::Ethereum, SIGNER), watched(8, ChainId::Ethereum, PEER)];
    harness.watch(&own).await.expect("the pass succeeds");
    heights(&harness, TIP, height);
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok(r#"{"blockNumber":null}"#));
    harness.node.always(Method::Call, own_sheets(5 * ETH, ETH));
    harness.sync().await.expect("the pass succeeds");
    harness.drain();
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, TIP)));
    (harness, txid)
}

#[tokio::test]
async fn a_payment_between_own_addresses_is_recorded_at_both_and_never_as_a_delta() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    let (harness, txid) = paid_to_own_address().await;
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, own_sheets(4 * ETH - FEE_WEI, 2 * ETH));
    harness.sync().await.expect("the pass succeeds");
    harness.sync().await.expect("the pass succeeds");

    let records = harness.records();
    assert!(records.iter().all(|record| record.txid.value() == txid), "{records:?}");
    let income = records.iter().find(|record| record.address_id == 8).expect("the recipient's row");
    assert_eq!(income.direction, TxDirection::Incoming);
    assert_eq!(income.amount.base_units(), ETH);
    assert_eq!(income.counterparty.as_deref(), Some(SIGNER));
    assert!(income.fee.is_none() && income.timestamp.is_some(), "{income:?}");
}

#[tokio::test]
async fn a_strangers_payment_beside_an_own_one_is_a_delta_of_only_its_part() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    let (harness, _) = paid_to_own_address().await;
    // The node that gives the balances lags the one that gave the receipt.
    harness.sync().await.unwrap();
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, own_sheets(4 * ETH - FEE_WEI, 5 * ETH));
    harness.sync().await.unwrap();

    let deltas: Vec<_> = harness
        .records()
        .into_iter()
        .filter(|record| record.detection == TxDetection::BalanceDelta)
        .map(|record| (record.address_id, record.amount.base_units()))
        .collect();
    assert_eq!(deltas, [(8, 3 * ETH)]);
}

/// A block can land between the tip read and the balance read.
#[tokio::test]
async fn a_payment_between_own_addresses_names_the_placeholder_its_balance_left_first() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    const MINED_AT: u64 = TIP + 3;
    let (harness, txid) = paid_to_own_address().await;
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, own_sheets(4 * ETH - FEE_WEI, 2 * ETH));
    harness.node.on(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(MINED_AT))));
    harness.sync().await.unwrap();
    let deltas = harness.records();
    assert_eq!(deltas.len(), 1, "{deltas:?}");
    assert_eq!((deltas[0].address_id, deltas[0].detection), (8, TxDetection::BalanceDelta));

    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, MINED_AT)));
    harness.sync().await.unwrap();
    let records = harness.records();
    let income = records.iter().find(|record| record.address_id == 8).expect("the recipient's row");
    assert_eq!(income.txid.value(), txid);
    assert_eq!(income.replaces.as_ref(), Some(&deltas[0].txid), "{income:?}");
}

#[tokio::test]
async fn a_payment_between_own_addresses_a_balance_already_showed_is_not_counted_again() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    const MINED_AT: u64 = TIP + 3;
    for stranger in [ETH, 3 * ETH] {
        let (harness, txid) = paid_to_own_address().await;
        harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
        harness.node.always(Method::Call, own_sheets(4 * ETH - FEE_WEI, 2 * ETH));
        harness.node.on(Method::BlockNumber, Answer::ok(TIP_HEX));
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(MINED_AT))));
        harness.sync().await.unwrap();
        let receipt = receipt_for(&txid, MINED_AT);
        harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt));
        harness.sync().await.unwrap();
        harness.drain();

        harness.node.always(Method::Call, own_sheets(4 * ETH - FEE_WEI, 2 * ETH + stranger));
        harness.sync().await.unwrap();
        let deltas: Vec<_> = harness
            .records()
            .into_iter()
            .filter(|record| record.detection == TxDetection::BalanceDelta)
            .map(|record| (record.address_id, record.amount.base_units()))
            .collect();
        assert_eq!(deltas, [(8, stranger)], "a stranger's {stranger} wei");
    }
}

#[tokio::test]
async fn a_token_balance_wider_than_128_bits_is_left_unknown_and_the_pass_goes_on() {
    const SENTINEL: u128 = 0x00ab_cdef_0123_4567_89ab_cdef;
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    let mut balances = sheet(5 * ETH);
    balances[1] = Some(SENTINEL);
    harness.node.quiet(&balances);
    let sentinel_word = format!("{SENTINEL:064x}");
    let answer = aggregate(&balances);
    assert_eq!(answer.matches(&sentinel_word).count(), 1, "the sentinel word is unique");
    let oversized = answer.replace(&sentinel_word, &"f".repeat(64));
    harness.node.always(Method::Call, Answer::ok(&oversized));

    let pass = harness.sync().await;
    let native_reported = harness.drain().into_iter().any(|event| {
        matches!(event, WalletEvent::BalanceChanged(update)
            if update.asset == AssetId::Native(ChainId::Ethereum)
                && update.balance.base_units() == 5 * ETH)
    });
    assert!(
        pass.is_ok() && native_reported,
        "one token answering a balance no supply can reach is an unknown balance for that token, \
         but the pass answered {pass:?} and the native balance reported is {native_reported}"
    );
}

#[tokio::test]
async fn a_delta_judged_again_after_a_failed_pass_keeps_its_txid() {
    let store = Arc::new(MemoryCursorStore::new());
    let node = FakeNode::new();
    let clock = Arc::new(FakeClock::default());
    let adapter = EvmAdapter::builder(
        ETHEREUM,
        Arc::<FakeNode>::clone(&node),
        Arc::<MemoryCursorStore>::clone(&store),
        Arc::<FakeClock>::clone(&clock),
    )
    .config(Setup::default().one_window().config)
    .build();
    adapter.set_watch_set(&[watched(7, ChainId::Ethereum, OWNER)]).await.unwrap();
    let events = FakeEventSink::new();
    let sheet = |native: u128| aggregate(&sheet(native));
    node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    node.always(Method::GetLogs, Answer::ok("[]"));
    node.always(Method::Call, Answer::ok(&sheet(5 * ETH)));
    adapter.sync(clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();
    events.drain();

    node.always(Method::Call, Answer::ok(&sheet(7 * ETH)));
    store.scan_refusal().store(true, Ordering::SeqCst);
    adapter
        .sync(clock.deadline_in(Duration::from_secs(60)), &events)
        .await
        .expect_err("the cursor write failed");

    store.scan_refusal().store(false, Ordering::SeqCst);
    node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 1))));
    adapter.sync(clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();

    let mut rows: HashMap<String, u128> = HashMap::new();
    for event in events.drain() {
        if let WalletEvent::TxDetected(record) = event
            && record.detection == TxDetection::BalanceDelta
        {
            rows.insert(record.txid.value().to_owned(), record.amount.base_units());
        }
    }
    let total: u128 = rows.values().sum();
    assert_eq!(
        total,
        2 * ETH,
        "the store keeps one row per txid, so one payment of two coins must leave one row of two \
         coins, but these rows were reported: {rows:?}"
    );
}

#[tokio::test]
async fn the_synced_height_is_absent_while_one_address_has_never_been_scanned() {
    static NARROW_WINDOW: EvmParams = EvmParams { log_window_blocks: 32, ..*ETHEREUM };
    let mut setup = Setup::on(&NARROW_WINDOW).one_window();
    setup.config.min_log_window_blocks = 32;
    let harness = Harness::new(setup);
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(0))));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheets_on(ETHEREUM, 2, 0))));

    harness.watch(&[watched(7, ChainId::Ethereum, OWNER)]).await.unwrap();
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    let first = harness.sync().await.unwrap();
    assert_eq!(first.synced_height, Some(TIP));

    // The fresh group sorts first and gets the refusal. The caught-up one has nothing
    // to ask for.
    harness
        .watch(&[watched(7, ChainId::Ethereum, OWNER), watched(8, ChainId::Ethereum, SECOND)])
        .await
        .unwrap();
    harness.node.on(Method::GetLogs, Answer::refused("block range is too large"));
    let joined = harness.sync().await.unwrap();
    assert_eq!(
        joined.synced_height, None,
        "a wallet is not synced to a height one of its addresses has not reached"
    );
    assert_eq!(joined.tip_height, Some(TIP), "the tip is still known");
}

#[tokio::test]
async fn a_pass_that_moves_nothing_writes_no_cursor() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(ETH));

    harness.sync().await.unwrap();
    let advances = harness.cursors.advance_count();

    harness.sync().await.unwrap();
    assert_eq!(harness.cursors.advance_count(), advances, "a quiet pass wrote nothing");
}

#[tokio::test]
async fn a_pass_over_no_addresses_reports_no_heights_without_a_round_trip() {
    let harness = Harness::ethereum();
    let progress = harness.sync().await.unwrap();
    assert_eq!(progress.synced_height, None);
    assert_eq!(progress.tip_height, None);
    assert!(harness.node.calls().is_empty());
}

#[tokio::test]
async fn the_next_pass_re_reads_the_frontier_the_last_one_left() {
    let setup = Setup::default().one_window();
    let overlap = setup.params.rescan_overlap_blocks();
    assert!(overlap > 0, "a network with no overlap could not be reorganized");
    let harness = Harness::new(setup);
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(0))));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));

    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.sync().await.unwrap();
    let first_pass = harness.node.calls_to(Method::GetLogs).len();
    assert!(first_pass > 0, "the first pass read a window");

    let moved = TIP + 10;
    harness.node.always(Method::BlockNumber, Answer::ok(&format!("\"{moved:#x}\"")));
    harness.sync().await.unwrap();

    let windows = harness.node.calls_to(Method::GetLogs);
    let next = &windows[first_pass];
    let from = TIP + 1 - overlap;
    assert!(next.params.contains(&format!("{from:#x}")), "{}", next.params);
    assert!(next.params.contains(&format!("{moved:#x}")), "{}", next.params);
    assert_eq!(
        windows.len(),
        first_pass * 2,
        "the overlap widens the window that was going out, it does not add one"
    );
}

#[tokio::test]
async fn a_window_the_endpoint_refuses_is_halved_and_retried_inside_the_same_pass() {
    static WIDE_WINDOW: EvmParams = EvmParams { log_window_blocks: 1_000, ..*ETHEREUM };
    let mut setup = Setup::on(&WIDE_WINDOW).one_window();
    setup.config.min_log_window_blocks = 250;
    let harness = Harness::new(setup);
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(0))));
    harness
        .node
        .on(Method::GetLogs, Answer::refused("eth_getLogs block range is too large, max 500"));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));

    harness.sync().await.unwrap();
    let windows = harness.node.calls_to(Method::GetLogs);
    assert_eq!(windows.len(), 3, "one refused, then two filters at the narrower width");
    let refused = &windows[0];
    let retried = &windows[1];
    // A 1000-block window up to the tip starts at 0x112a4fd, and a 500-block one
    // at 0x112a6f1.
    assert!(refused.params.contains("0x112a4fd"), "the first width: {}", refused.params);
    assert!(retried.params.contains("0x112a6f1"), "the window halved: {}", retried.params);
}

#[tokio::test]
async fn a_window_no_endpoint_will_serve_leaves_the_cursor_alone_and_the_balances_stand() {
    static NARROW_WINDOW: EvmParams = EvmParams { log_window_blocks: 32, ..*ETHEREUM };
    let mut setup = Setup::on(&NARROW_WINDOW).one_window();
    setup.config.min_log_window_blocks = 32;
    let harness = Harness::new(setup);
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(5 * ETH))));
    harness.node.always(Method::GetLogs, Answer::refused("block range is too large"));

    let progress = harness.sync().await.unwrap();
    assert_eq!(progress.tip_height, Some(TIP));
    let balances = harness
        .drain()
        .into_iter()
        .filter(|event| matches!(event, WalletEvent::BalanceChanged(_)))
        .count();
    assert_eq!(balances, SHEET_ENTRIES, "the balance sheet is read whatever the log walk did");

    let cursor = harness.stored_cursor().await;
    assert_eq!(
        cursor.get("forwardTo").and_then(Value::as_u64),
        None,
        "nothing was scanned, so the frontier did not move"
    );
}

#[tokio::test]
async fn a_pass_whose_budget_has_run_out_walks_no_windows() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(ETH));

    let progress = harness.sync_expired().await.unwrap();
    assert_eq!(progress.tip_height, Some(TIP));
    assert!(harness.node.calls_to(Method::GetLogs).is_empty(), "no window was asked for");
    let cursor = harness.stored_cursor().await;
    assert_eq!(cursor.get("forwardTo").and_then(Value::as_u64), None, "nothing was scanned");
}

#[tokio::test(start_paused = true)]
async fn a_pass_that_cannot_finish_inside_its_budget_is_reported_rather_than_waited_on() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(ETH));
    harness.node.slow_by(Duration::from_secs(300));

    let error = harness.sync().await.expect_err("the budget is sixty seconds");
    let ChainError::EndpointsDown { operation, .. } = error else {
        panic!("unexpected {error:?}");
    };
    assert_eq!(operation, "a sync pass inside its deadline");
}

#[tokio::test(start_paused = true)]
async fn a_pass_whose_deadline_falls_during_a_log_query_returns_the_walk_it_made() {
    static LONG_HISTORY: EvmParams = EvmParams { backfill_floor: TIP - 1_000_000, ..*ETHEREUM };
    let config = EvmConfig { max_backfill_windows: 1_000, ..EvmConfig::default() };
    let node = FakeNode::new();
    node.quiet(&sheet(ETH));
    let clock = Arc::new(FakeClock::default());
    let cursors = Arc::new(MemoryCursorStore::new());
    let slow = SlowCalls::new(node, &clock, Method::GetLogs, Duration::from_secs(1));
    let adapter = EvmAdapter::builder(
        &LONG_HISTORY,
        slow,
        Arc::<MemoryCursorStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&clock),
    )
    .config(config)
    .build();
    adapter.set_watch_set(&[watched(7, ChainId::Ethereum, OWNER)]).await.unwrap();
    let events = FakeEventSink::new();

    // The sixty-first window is part way through when the deadline passes.
    let deadline = clock.deadline_in(Duration::from_millis(60_500));
    let progress = adapter.sync(deadline, &events).await;
    assert!(progress.is_ok(), "a pass that ran out of time stops with what it has: {progress:?}");
    assert!(
        cursors.load_scan(CursorScope::Address(7), ScanStream::EvmLogScan).await.unwrap().is_some(),
        "the windows the pass scanned are kept for the next one"
    );
}

#[tokio::test]
async fn each_carried_token_reports_its_balance_and_its_logged_transfers() {
    for (network, token) in [
        (ETHEREUM, TokenId::LinkErc20),
        (ETHEREUM, TokenId::WbtcErc20),
        (ETHEREUM, TokenId::PaxgErc20),
        (ETHEREUM, TokenId::XautErc20),
        (BSC, TokenId::LinkBep20),
        (BSC, TokenId::XautBep20),
        (BSC, TokenId::EnaBep20),
        (BASE, TokenId::WethBase),
        (OPTIMISM, TokenId::OpOptimism),
    ] {
        let harness = Harness::new(Setup::on(network).one_window());
        harness.watch_owner().await.unwrap();
        let amount = Amount::parse("0.125", token.decimals()).unwrap();
        let mut balances = sheets_on(network, 1, 0);
        balances[sheet_index(network, token)] = Some(amount.base_units());
        harness.node.quiet(&balances);
        let recorded: Vec<Value> = serde_json::from_str(&logs("result")).unwrap();
        let mut incoming = recorded[0].clone();
        incoming["address"] = serde_json::json!(token.contract());
        incoming["data"] = serde_json::json!(format!("0x{:064x}", amount.base_units()));
        harness.node.on(Method::GetLogs, Answer::ok(&serde_json::json!([incoming]).to_string()));
        harness.sync().await.unwrap();
        let asset = AssetId::Token(token.into());
        let events = harness.drain();
        assert!(events.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(update)
            if update.asset == asset && update.balance == amount)));
        assert!(events.iter().any(|event| matches!(event, WalletEvent::TxDetected(record)
            if record.asset == asset && record.amount == amount
                && record.direction == TxDirection::Incoming
                && record.detection == TxDetection::Full)));
    }
}

#[tokio::test]
async fn an_unreadable_scan_cursor_blocks_every_operation_and_is_never_overwritten() {
    let harness = Harness::new(Setup::default().one_window());
    harness
        .cursors
        .advance(CursorScope::Address(7), ScanStream::EvmLogScan, CursorBytes::copied(b"not json"))
        .await
        .unwrap();
    assert!(harness.watch_owner().await.is_err());
    assert!(harness.watch_owner().await.is_err());
    harness.sync().await.unwrap_err();
    let request = request(PEER, ETHEREUM.native(), 1);
    harness.adapter.build_tx(&request).await.unwrap_err();
    assert_eq!(harness.cursors.advance_count(), 1);
}

#[tokio::test]
async fn a_log_walk_far_behind_the_tip_has_history_left_to_read() {
    static SHORT_HISTORY: EvmParams =
        EvmParams { log_window_blocks: 100, backfill_floor: TIP - 99, ..*ETHEREUM };
    let mut setup = Setup::on(&SHORT_HISTORY).one_window();
    setup.config.min_log_window_blocks = 100;
    let harness = Harness::new(setup);
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(0));
    assert!(harness.sync().await.unwrap().is_history_complete);

    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 350))));
    let passes = [
        harness.sync().await.unwrap().is_history_complete,
        harness.sync().await.unwrap().is_history_complete,
        harness.sync().await.unwrap().is_history_complete,
    ];
    assert_eq!(passes, [false, false, true], "each pass reads one window of 100 blocks");
}

#[tokio::test]
async fn an_address_watched_before_its_first_use_has_no_older_history_to_wait_for() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(0));
    harness.sync().await.unwrap();
    assert!(harness.sync().await.unwrap().is_history_complete);

    harness.node.quiet(&sheet(ETH));
    assert!(harness.sync().await.unwrap().is_history_complete, "only new activity was added");

    let used = Harness::new(Setup::default().one_window());
    used.watch_owner().await.unwrap();
    used.node.quiet(&sheet(ETH));
    assert!(!used.sync().await.unwrap().is_history_complete);
}

#[tokio::test]
async fn a_backfill_walks_down_over_successive_passes() {
    static SHORT_HISTORY: EvmParams =
        EvmParams { log_window_blocks: 100, backfill_floor: TIP - 300, ..*ETHEREUM };
    let mut setup = Setup::on(&SHORT_HISTORY);
    setup.config.max_forward_windows = 1;
    setup.config.max_backfill_windows = 1;
    let harness = Harness::new(setup);
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(ETH));
    let lowest_from_block = || {
        let windows = harness.node.calls_to(Method::GetLogs);
        harness.node.forget_calls();
        windows
            .iter()
            .map(|call| {
                let params: Value = serde_json::from_str(&call.params).unwrap();
                let from = params[0]["fromBlock"].as_str().unwrap().trim_start_matches("0x");
                u64::from_str_radix(from, 16).unwrap()
            })
            .min()
    };

    let mut reached = u64::MAX;
    while reached > SHORT_HISTORY.backfill_floor {
        let progress = harness.sync().await.unwrap();
        assert_eq!(progress.synced_height, Some(TIP), "the newest blocks come first");
        let lowest = lowest_from_block().expect("a pass short of the floor sends a window");
        assert!(lowest < reached, "the backfill moved");
        reached = lowest;
        assert_eq!(progress.is_history_complete, reached == SHORT_HISTORY.backfill_floor);
    }
    assert_eq!(reached, SHORT_HISTORY.backfill_floor, "the walk reached the floor");
    harness.sync().await.unwrap();
    assert_eq!(lowest_from_block(), None, "nothing is left to walk");
}

fn windows(harness: &Harness) -> Vec<(u64, u64)> {
    let mut windows: Vec<(u64, u64)> = harness
        .node
        .calls_to(Method::GetLogs)
        .iter()
        .map(|call| {
            let params: Value = serde_json::from_str(&call.params).expect("a log filter");
            let bound = |name: &str| {
                let text = params[0][name].as_str().expect("a bound").trim_start_matches("0x");
                u64::from_str_radix(text, 16).expect("a block height")
            };
            (bound("fromBlock"), bound("toBlock"))
        })
        .collect();
    windows.dedup();
    windows
}

fn move_tip(harness: &Harness, tip: u64) {
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
}

#[tokio::test]
async fn bug_a_quiet_address_asks_for_no_logs() {
    static WALKED: EvmParams = EvmParams { backfill_floor: TIP - 9_999, ..*BASE };
    let harness = Harness::new(Setup::on(&WALKED));
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheets_on(BASE, 1, ETH));
    let mut tip = TIP;
    let mut pass = async || {
        tip += 30;
        move_tip(&harness, tip);
        harness.clock.advance(Duration::from_secs(6));
        assert!(harness.sync().await.unwrap().is_history_complete);
    };
    for _ in 0..25 {
        pass().await;
    }
    harness.node.forget_calls();
    let advances = harness.cursors.advance_count();
    for _ in 0..10 {
        pass().await;
    }
    assert_eq!(windows(&harness), [], "its balances say that nothing happened");
    assert_eq!(harness.cursors.advance_count(), advances, "nothing was read, so nothing is stored");

    let mut paid = sheets_on(BASE, 1, ETH);
    paid[sheet_index(BASE, TokenId::UsdcBase)] = Some(1_000_000);
    harness.node.quiet(&paid);
    pass().await;
    assert_eq!(windows(&harness).len(), 1, "a changed balance is looked for in the same pass");

    for _ in 0..25 {
        pass().await;
    }
    harness.node.forget_calls();
    harness.clock.advance(Duration::from_mins(10));
    pass().await;
    assert_eq!(windows(&harness).len(), 1, "transfers that cancel out change no balance");

    harness.node.forget_calls();
    harness.adapter.hurry();
    pass().await;
    assert_eq!(windows(&harness).len(), 1, "the user asked for a sync");
}

#[tokio::test]
async fn bug_an_address_never_used_walks_no_older_logs() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(0));
    let mut progress = harness.sync().await.unwrap();
    assert!(!progress.is_history_complete, "one node may answer zero for everything");
    for pass in 1..5 {
        move_tip(&harness, TIP + pass);
        progress = harness.sync().await.unwrap();
    }
    assert!(progress.is_history_complete);
    for (from, _) in windows(&harness) {
        assert!(from > TIP - ETHEREUM.log_window_blocks, "a window from {from} finds nothing");
    }

    harness.node.quiet(&sheet(ETH));
    move_tip(&harness, TIP + 5);
    harness.node.forget_calls();
    assert!(harness.sync().await.unwrap().is_history_complete, "only new activity was added");
    assert_eq!(windows(&harness).len(), 1);
}

#[tokio::test]
async fn bug_a_log_window_is_one_request_however_many_filters_and_addresses_it_has() {
    for (network, filters) in [(ETHEREUM, 2), (POLYGON, 4)] {
        let harness = Harness::new(Setup::on(network).one_window());
        harness.watch_owner().await.unwrap();
        harness.node.quiet(&sheets_on(network, 1, ETH));
        harness.sync().await.unwrap();
        assert_eq!(harness.node.calls_to(Method::GetLogs).len(), filters);
        assert_eq!(harness.node.batch_count(), 3, "the tip, the balances, and the logs");
    }

    let mut setup = Setup::default().one_window();
    setup.config.max_backfill_windows = 1;
    let harness = Harness::new(setup);
    let first = watched(7, ChainId::Ethereum, OWNER);
    let second = watched(8, ChainId::Ethereum, SECOND);
    harness.watch(from_ref(&first)).await.unwrap();
    harness.node.quiet(&sheets_on(ETHEREUM, 1, ETH));
    harness.sync().await.unwrap();
    harness.watch(&[first, second]).await.unwrap();
    harness.node.quiet(&sheets_on(ETHEREUM, 2, ETH));
    harness.sync().await.unwrap();

    move_tip(&harness, TIP + 5);
    harness.node.forget_calls();
    harness.sync().await.unwrap();
    let newest: Vec<Call> = harness
        .node
        .calls_to(Method::GetLogs)
        .into_iter()
        .filter(|call| call.params.contains(&format!("{:#x}", TIP + 5)))
        .collect();
    assert_eq!(newest.len(), 2, "both walk back from different blocks: {newest:?}");
    for call in newest {
        let params = call.params.to_ascii_lowercase();
        for owner in [OWNER, SECOND] {
            assert!(params.contains(&owner[2..].to_ascii_lowercase()), "{params}");
        }
    }
}

/// A week away is many windows, and the payment a user looks for is in the last one.
#[tokio::test]
async fn bug_the_newest_logs_are_read_first_after_time_away() {
    static NARROW: EvmParams =
        EvmParams { log_window_blocks: 100, backfill_floor: TIP - 99, ..*ETHEREUM };
    let mut setup = Setup::on(&NARROW);
    setup.config.max_forward_windows = 2;
    let harness = Harness::new(setup);
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(ETH));
    assert!(harness.sync().await.unwrap().is_history_complete);
    harness.node.forget_calls();

    let mut read = Vec::new();
    let mut passes = Vec::new();
    for away in [350, 351, 700, 701, 702, 703] {
        move_tip(&harness, TIP + away);
        let is_complete = harness.sync().await.unwrap().is_history_complete;
        let is_waiting =
            timeout(Duration::from_millis(10), harness.adapter.wait_activity()).await.is_err();
        assert_eq!(is_waiting, is_complete, "a gap is read without a pause");
        passes.push(is_complete);
        read.extend(windows(&harness));
        harness.node.forget_calls();
    }
    assert_eq!(read[0], (TIP + 251, TIP + 350), "the newest come first");
    assert_eq!(passes, [false, true, false, true, true, true]);
    let overlap = NARROW.rescan_overlap_blocks();
    for block in TIP + 1 - overlap..=TIP + 703 {
        assert!(
            read.iter().any(|(from, to)| (*from..=*to).contains(&block)),
            "block {block} was stepped over: {read:?}"
        );
    }
    assert!(read.iter().all(|(from, to)| to - from < 100));
}

/// Nothing else reads the blocks from before the gap again.
#[tokio::test]
async fn a_transfer_reorganized_away_while_the_wallet_was_closed_is_dropped() {
    let another = receipt_for(&format!("0x{}", "77".repeat(32)), TIP - 1);
    for receipt in ["null", &another] {
        let harness = Harness::ethereum();
        harness.watch_owner().await.unwrap();
        harness.node.quiet(&sheet(ETH));
        let recorded: Vec<Value> = serde_json::from_str(&logs("result")).unwrap();
        let mut transfer = recorded[0].clone();
        transfer["blockNumber"] = serde_json::json!(format!("{:#x}", TIP - 1));
        harness.node.on(Method::GetLogs, Answer::ok(&serde_json::json!([transfer]).to_string()));
        harness.sync().await.unwrap();
        let records = harness.records();
        assert_eq!(records.len(), 1, "{records:?}");

        move_tip(&harness, TIP + 5_000);
        harness.node.always(Method::GetTransactionReceipt, Answer::ok(receipt));
        harness.sync().await.unwrap();
        let dropped = harness
            .drain()
            .into_iter()
            .any(|event| matches!(event, WalletEvent::TxDropped(txid) if txid == records[0].txid));
        assert!(dropped, "its block is read again though the walk skipped ahead: {receipt}");
    }
}

/// The oldest token Jelly lists says nothing about one the user added.
#[tokio::test]
async fn bug_a_custom_token_is_looked_for_from_the_first_block() {
    static SHORT: EvmParams =
        EvmParams { log_window_blocks: 10_000_000, backfill_floor: 4_281_611, ..*ETHEREUM };
    let bat = "0x0D8775F648430679A709E98d2b0Cb6250d2887EF";
    let bat = CustomToken::new(ChainId::Ethereum, bat, 18).unwrap();
    for (tokens, lowest) in [(Vec::new(), 4_281_611), (vec![bat], 0)] {
        let node = FakeNode::new();
        let count = TokenId::on(SHORT.chain).count() + tokens.len() + 1;
        node.quiet(&vec![Some(ETH); count]);
        let clock = Arc::new(FakeClock::default());
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = EvmAdapter::builder(
            &SHORT,
            Arc::<FakeNode>::clone(&node),
            cursors,
            Arc::<FakeClock>::clone(&clock),
        )
        .tokens(tokens)
        .build();
        adapter.set_watch_set(&[watched(7, ChainId::Ethereum, OWNER)]).await.unwrap();
        let deadline = clock.deadline_in(Duration::from_secs(60));
        let progress = adapter.sync(deadline, &FakeEventSink::new()).await.unwrap();
        assert!(progress.is_history_complete);
        let calls = node.calls_to(Method::GetLogs);
        let asked = format!("\"fromBlock\":\"{lowest:#x}\"");
        assert!(calls.iter().any(|call| call.params.contains(&asked)), "no window from {lowest}");
    }
}

#[tokio::test]
async fn bug_a_pass_far_behind_the_tip_never_asks_for_more_blocks_than_the_network_serves() {
    let harness = Harness::new(Setup::on(OPTIMISM));
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheets_on(OPTIMISM, 1, 0));
    harness.sync().await.unwrap();
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 50_000))));
    harness.sync().await.unwrap();

    let mut highest = 0;
    for call in harness.node.calls_to(Method::GetLogs) {
        let params: Value = serde_json::from_str(&call.params).unwrap();
        let bound = |name: &str| {
            let text = params[0][name].as_str().expect("a bound").trim_start_matches("0x");
            u64::from_str_radix(text, 16).expect("a block height")
        };
        let (from, to) = (bound("fromBlock"), bound("toBlock"));
        assert!(
            to - from < OPTIMISM.log_window_blocks,
            "blocks {from} to {to} are {} blocks",
            to - from + 1
        );
        highest = highest.max(to);
    }
    assert!(highest > TIP, "the second pass reads on from the tip of the first");
}

#[tokio::test]
async fn bug_a_balance_from_a_node_behind_the_last_one_is_no_payment() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    for (tip, at_balances, native) in [
        (TIP, TIP, 5 * ETH),
        (TIP + 10, TIP + 10, 7 * ETH),
        (TIP + 11, TIP + 4, 5 * ETH),
        (TIP + 12, TIP + 12, 7 * ETH),
    ] {
        heights(&harness, tip, at_balances);
        harness.node.on(Method::Call, Answer::ok(&aggregate(&sheet(native))));
        harness.sync().await.unwrap();
    }
    let records = harness.records();
    assert_eq!(records.len(), 1, "two coins came in once and none went out: {records:?}");
}

#[tokio::test]
async fn bug_a_token_balance_from_a_node_behind_the_last_one_is_not_reported() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    let mut reported = Vec::new();
    for (tip, at_balances, units) in [
        (TIP, TIP, 0),
        (TIP + 10, TIP + 10, 1_000),
        (TIP + 11, TIP + 4, 0),
        (TIP + 12, TIP + 12, 1_000),
    ] {
        heights(&harness, tip, at_balances);
        let mut balances_then = sheet(5 * ETH);
        balances_then[sheet_index(ETHEREUM, TokenId::UsdcErc20)] = Some(units);
        harness.node.on(Method::Call, Answer::ok(&aggregate(&balances_then)));
        harness.sync().await.unwrap();
        let usdc = AssetId::Token(TokenId::UsdcErc20.into());
        reported.extend(
            balances(&harness.drain())
                .into_iter()
                .filter(|(_, asset, _)| *asset == usdc)
                .map(|(_, _, balance)| balance.base_units()),
        );
    }
    assert_eq!(reported, [0, 1_000, 1_000], "the third read is older than the second");
}

/// One endpoint may report a height that no chain has.
#[tokio::test]
async fn a_token_balance_no_newer_read_replaces_is_given_up_after_ten_minutes() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(536_000_000)));
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.quiet(&sheet(5 * ETH));
    harness.sync().await.unwrap();
    assert!(balances(&harness.drain()).is_empty(), "it looks older than the last one");
    harness.clock.advance(Duration::from_secs(600));
    for _ in 0..2 {
        harness.sync().await.unwrap();
        assert_eq!(balances(&harness.drain()).len(), SHEET_ENTRIES);
    }
}

#[tokio::test]
async fn bug_two_changes_judged_at_one_height_are_both_recorded() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(5 * ETH));
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 1))));
    for native in [6 * ETH, 8 * ETH] {
        harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(native))));
        harness.sync().await.unwrap();
    }
    let rows: HashMap<String, u128> = harness
        .records()
        .into_iter()
        .map(|record| (record.txid.value().to_owned(), record.amount.base_units()))
        .collect();
    assert_eq!(
        rows.values().sum::<u128>(),
        3 * ETH,
        "the store keeps one row per txid, so the second payment overwrites the first: {rows:?}"
    );
}

#[tokio::test]
async fn bug_a_payment_names_its_placeholder_when_the_balance_before_it_came_from_a_lagging_node() {
    const FEE_WEI: u128 = 21_000 * 20 * GWEI;
    const MINED_AT: u64 = TIP - 1;
    let (harness, txid) = paid_to_own_address_after_balances_at(TIP - 3).await;
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 2))));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(13)));
    harness.node.always(Method::Call, own_sheets(4 * ETH - FEE_WEI, 2 * ETH));
    harness.sync().await.unwrap();
    let deltas = harness.records();
    assert_eq!(deltas.len(), 1, "{deltas:?}");

    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, MINED_AT)));
    harness.sync().await.unwrap();
    let records = harness.records();
    let income = records.iter().find(|record| record.address_id == 8).expect("the recipient's row");
    assert_eq!(
        income.replaces.as_ref(),
        Some(&deltas[0].txid),
        "without it the payment shows twice, once as an unknown one: {income:?}"
    );
}

#[tokio::test]
async fn bug_income_mined_while_the_wallet_was_closed_is_not_dated_when_it_opens() {
    const DAY_SECS: i64 = 86_400;
    let (harness, txid) = paid_to_own_address().await;
    let week_ago = TIP - 7 * 7_200;
    harness.node.always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(&txid, week_ago)));
    harness.sync().await.unwrap();

    let records = harness.records();
    let income = records.iter().find(|record| record.address_id == 8).expect("the recipient's row");
    let now_secs = harness.clock.now_secs().unwrap();
    assert!(
        income.timestamp.is_none_or(|mined_at| mined_at < now_secs - DAY_SECS),
        "the block is a week below the tip, but the payment is dated now: {income:?}"
    );
}

/// A window on Polygon is four queries, and over Tor each can take seven seconds.
#[tokio::test(start_paused = true)]
async fn bug_a_pass_whose_deadline_falls_in_a_slow_log_window_still_reports_its_balances() {
    let sheet = sheets_on(POLYGON, 1, ETH);
    let node = FakeNode::new();
    node.quiet(&sheet);
    let clock = Arc::new(FakeClock::default());
    let slow = SlowCalls::new(node, &clock, Method::GetLogs, Duration::from_secs(7));
    let cursors = Arc::new(MemoryCursorStore::new());
    let adapter =
        EvmAdapter::builder(POLYGON, slow, cursors, Arc::<FakeClock>::clone(&clock)).build();
    adapter.set_watch_set(&[watched(7, ChainId::Polygon, OWNER)]).await.unwrap();
    let events = FakeEventSink::new();

    let progress = adapter.sync(clock.deadline_in(Duration::from_secs(120)), &events).await;
    let reported = balances(&events.drain()).len();
    assert!(
        progress.is_ok() && reported == sheet.len(),
        "log windows stop at the deadline and a pass always reads balances, but {reported} were \
         reported and the pass answered {progress:?}"
    );
}

async fn paid_in_the_newest_block() -> (Harness, TxRecord) {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.expect("the owner is watched");
    let recorded: Vec<Value> = serde_json::from_str(&logs("result")).expect("recorded logs");
    let mut incoming = recorded[0].clone();
    incoming["blockNumber"] = serde_json::json!(format!("{TIP:#x}"));
    harness.node.on(Method::GetLogs, Answer::ok(&serde_json::json!([incoming]).to_string()));
    harness.node.quiet(&sheet(0));
    harness.sync().await.expect("the pass reads the payment");
    let [paid] = harness.records().try_into().expect("one payment in the newest block");
    (harness, paid)
}

#[tokio::test]
async fn bug_a_token_payment_a_reorg_removed_is_no_longer_reported_as_mined() {
    let (harness, paid) = paid_in_the_newest_block().await;
    assert_eq!((paid.direction, paid.height), (TxDirection::Incoming, Some(TIP)));

    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    for tip in [TIP + 2, TIP + 4] {
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(tip))));
        harness.sync().await.unwrap();
    }
    let events = harness.drain();
    let is_taken_back = events.iter().any(|event| {
        matches!(event, WalletEvent::TxDropped(txid) if *txid == paid.txid)
            || matches!(event, WalletEvent::TxDetected(record)
                if record.txid == paid.txid
                    && matches!(record.outcome, TxOutcome::Replaced | TxOutcome::Failed))
    });
    assert!(
        is_taken_back,
        "two passes read block {TIP} again and the payment is in no block, but its row keeps \
         that height and gains confirmations: {events:?}"
    );
}

/// Nodes at one height can still serve different logs for a while.
#[tokio::test]
async fn a_token_payment_a_log_query_leaves_out_keeps_the_block_its_receipt_names() {
    let (harness, paid) = paid_in_the_newest_block().await;

    harness
        .node
        .always(Method::GetTransactionReceipt, Answer::ok(&receipt_for(paid.txid.value(), TIP)));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 2))));
    harness.sync().await.unwrap();
    assert_eq!(harness.node.calls_to(Method::GetTransactionReceipt).len(), 1, "it was looked up");
    let events = harness.drain();
    assert!(
        !events.iter().any(|event| {
            matches!(event, WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_))
        }),
        "the payment is still mined: {events:?}"
    );
}

#[tokio::test]
async fn a_balance_height_no_later_read_reaches_is_given_up_after_ten_minutes() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(536_000_000)));
    harness.sync().await.unwrap();
    harness.drain();

    harness.node.quiet(&sheet(7 * ETH));
    harness.sync().await.unwrap();
    assert!(harness.drain().is_empty(), "the read looks older than the judged balance");
    harness.clock.advance(Duration::from_secs(600));
    harness.sync().await.unwrap();
    harness.sync().await.unwrap();
    let events = harness.drain();
    assert!(!balances(&events).is_empty(), "the balance is reported again");
    let received: Vec<u128> =
        records(&events).iter().map(|record| record.amount.base_units()).collect();
    assert_eq!(received, [2 * ETH]);
}

/// Once a private send fails, Flashbots Protect answers a few nonce reads with this one so that
/// `MetaMask` drops it.
#[tokio::test]
async fn bug_one_wrong_nonce_does_not_hide_every_later_payment() {
    const WRONG_NONCE: u128 = 1_000_000_001;
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    harness.node.quiet(&sheet(5 * ETH));
    for nonce in [3, WRONG_NONCE, 3] {
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(nonce)));
        harness.sync().await.unwrap();
    }
    harness.drain();

    harness.node.always(Method::Call, Answer::ok(&aggregate(&sheet(7 * ETH))));
    for pass in 1..=10 {
        harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + pass))));
        harness.clock.advance(Duration::from_secs(600));
        harness.sync().await.unwrap();
    }
    let received: u128 = harness.records().iter().map(|record| record.amount.base_units()).sum();
    assert_eq!(
        received,
        2 * ETH,
        "ten passes agree on nonce 3 and two more coins, but the wallet waits for a node that \
         counts to the wrong one"
    );
}
