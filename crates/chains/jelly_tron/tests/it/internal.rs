use std::sync::Arc;

use jelly_core::{
    Amount, TxDirection, TxOutcome, TxRecord, WalletEvent,
    test_util::{FakeEventSink, records},
};
use jelly_tron::{
    Route, TronConfig,
    test_util::{TRX_OWNER, TRX_OWNER_HEX, TRX_RECIPIENT_HEX},
};

use crate::common::{
    Answer, FakeNode, HISTORY_SWEEP, TRX, account, balances_only, canonical, fixture, history_page,
    pass, quiet_history, transfer_row, watching_owner,
};

const PAYER_HEX: &str = "416804040d601e099c588b5e7392e92c56a54609c9";
const OPERATOR_HEX: &str = "4125883a7c842f157d3a4cbea1976c92591d674d16";
const OTHER_HEX: &str = TRX_RECIPIENT_HEX;

/// The payout `internal_page1.json` describes.
const PAYOUT: &str = "7a3f0c9e1b5d2a8c4e6f0b1d3c5e7a9b2d4f6a8c0e1b3d5f7a9c1e3b5d7f9a1c";
/// The transaction of the step `internal_page1.json` lists as rejected.
const REJECTED: &str = "3e8d1f6a0c2b4d5e7f9a1b3c5d7e9f0a2b4c6d8e0f1a3b5c7d9e1f2a4b6c8d0e";
const SWAP: &str = "5c2e9a7f1d3b8e6a4c0f2d9b7e5a3c1f8d6b4e2a0c9f7d5b3e1a8c6f4d2b0e9a";

#[derive(Debug, Clone, Copy)]
struct Step {
    from_hex: &'static str,
    to_hex: &'static str,
    sun: u64,
    is_rejected: bool,
}

impl Step {
    const fn paid(from_hex: &'static str, to_hex: &'static str, sun: u64) -> Self {
        Self { from_hex, to_hex, sun, is_rejected: false }
    }

    const fn rejected(self) -> Self {
        Self { is_rejected: true, ..self }
    }

    fn inner(&self) -> String {
        self.json("")
    }

    fn listed(&self, call: &ContractCall) -> String {
        self.json(&format!(
            r#""tx_id":"{}","block_timestamp":{},"#,
            call.txid, call.timestamp_millis
        ))
    }

    fn json(&self, listing: &str) -> String {
        format!(
            r#"{{{listing}"data":{{"note":"call","rejected":{},"call_value":{{"_":{}}}}},
                "to_address":"{}","from_address":"{}"}}"#,
            self.is_rejected, self.sun, self.to_hex, self.from_hex
        )
    }
}

#[derive(Debug, Clone)]
struct ContractCall {
    txid: String,
    sender_hex: &'static str,
    block: u64,
    timestamp_millis: i64,
    value_sun: u64,
    contract_ret: &'static str,
    fee_sun: u64,
    steps: Vec<Step>,
}

impl ContractCall {
    fn new(txid: &str, sender_hex: &'static str) -> Self {
        Self {
            txid: txid.to_owned(),
            sender_hex,
            block: 85_304_911,
            timestamp_millis: 1_786_585_800_000,
            value_sun: 0,
            contract_ret: "SUCCESS",
            fee_sun: 1_234_000,
            steps: Vec::new(),
        }
    }

    fn row(&self) -> String {
        let steps: Vec<String> = self.steps.iter().map(Step::inner).collect();
        format!(
            r#"{{"txID":"{}","blockNumber":{},"block_timestamp":{},
                "ret":[{{"contractRet":"{}","fee":{}}}],
                "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
                  "data":"3ccfd60b","owner_address":"{}","contract_address":"{PAYER_HEX}",
                  "call_value":{}}}}}}}]}},
                "internal_transactions":[{}]}}"#,
            self.txid,
            self.block,
            self.timestamp_millis,
            self.contract_ret,
            self.fee_sun,
            self.sender_hex,
            self.value_sun,
            steps.join(",")
        )
    }

    fn held(&self) -> String {
        format!(
            r#"{{"ret":[{{"contractRet":"{}"}}],"txID":"{}",
                "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
                  "data":"3ccfd60b","owner_address":"{}","contract_address":"{PAYER_HEX}",
                  "call_value":{}}}}}}}]}}}}"#,
            self.contract_ret, self.txid, self.sender_hex, self.value_sun
        )
    }

    fn findable(&self, fake: &Arc<FakeNode>) -> Arc<FakeNode> {
        fake.on_matching(Route::TransactionById, &self.txid, Answer::body(&self.held())).on(
            Route::TransactionInfoById,
            Answer::body(&format!(r#"{{"id":"aa","blockNumber":{}}}"#, self.block)),
        )
    }
}

fn trx_records(events: &[WalletEvent], txid: &str) -> Vec<TxRecord> {
    records(events)
        .into_iter()
        .filter(|record| record.asset == TRX && record.txid.value() == txid)
        .collect()
}

fn lookups(fake: &FakeNode, txid: &str) -> usize {
    fake.calls()
        .iter()
        .filter(|call| {
            call.route == Route::TransactionById
                && call.body.as_deref().is_some_and(|body| body.contains(txid))
        })
        .count()
}

#[tokio::test]
async fn a_contract_payout_is_recorded_as_incoming_trx_from_the_contract() {
    let fake = ContractCall::new(PAYOUT, OPERATOR_HEX).findable(
        &quiet_history(&balances_only(TRX_OWNER))
            .always(Route::InternalHistory, Answer::body(fixture!("internal_page1"))),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let reported = records(&sink.drain());
    assert_eq!(reported.len(), 1, "the rejected step moved nothing: {reported:?}");
    let record = reported.first().unwrap();
    assert_eq!(record.txid.value(), PAYOUT, "the transaction the transfer ran in");
    assert_eq!(record.asset, TRX);
    assert_eq!(record.direction, TxDirection::Incoming);
    assert_eq!(record.amount, Amount::from_base_units(1_000_000));
    assert_eq!(record.counterparty, Some(canonical(PAYER_HEX)), "the contract that paid");
    assert_eq!(record.fee, None, "the operator that called the contract paid the fee");
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!(record.height, Some(85_304_911));
    assert_eq!(record.timestamp, Some(1_786_585_800));
    assert_eq!(record.confirmations, 3, "two blocks under the tip");

    let calls = harness.fake.calls();
    let internal = format!("/v1/accounts/{TRX_OWNER}/internal-transactions");
    assert!(calls.iter().any(|call| call.route == Route::InternalHistory && call.path == internal));
    assert_eq!(lookups(&harness.fake, REJECTED), 0, "a step that reverted is never looked up");
}

#[tokio::test]
async fn every_trx_movement_of_one_transaction_nets_into_one_record() {
    let back = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 3_000_000);
    let more = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 2_000_000);
    let mut swap = ContractCall::new(SWAP, TRX_OWNER_HEX);
    swap.value_sun = 10_000_000;
    swap.steps = vec![
        back,
        more,
        Step::paid(PAYER_HEX, OTHER_HEX, 4_000_000),
        Step::paid(PAYER_HEX, TRX_OWNER_HEX, 7_000_000).rejected(),
    ];
    let first = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 1_000_000);
    let second = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 500_000);
    let mut payout = ContractCall::new(PAYOUT, OPERATOR_HEX);
    payout.block = 85_304_878;
    payout.timestamp_millis = 1_786_585_700_000;
    payout.steps = vec![first, second];

    let internal =
        [back.listed(&swap), more.listed(&swap), first.listed(&payout), second.listed(&payout)];
    let listed: Vec<&str> = internal.iter().map(String::as_str).collect();
    let fake = payout.findable(
        &balances_only(TRX_OWNER)
            .on(Route::NativeHistory, history_page(&[swap.row().as_str()], None))
            .on(Route::TokenHistory, Answer::body(fixture!("page_empty")))
            .always(Route::InternalHistory, history_page(&listed, None)),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let events = sink.drain();

    let swapped = trx_records(&events, SWAP);
    assert_eq!(swapped.len(), 1, "one record for the whole transaction: {swapped:?}");
    let swapped = swapped.first().unwrap();
    assert_eq!(swapped.direction, TxDirection::Outgoing);
    assert_eq!(swapped.amount, Amount::from_base_units(5_000_000), "ten out, five back");
    assert_eq!(swapped.fee, Some(Amount::from_base_units(1_234_000)), "the fee counted once");
    assert_eq!(swapped.counterparty, Some(canonical(PAYER_HEX)));

    let paid = trx_records(&events, PAYOUT);
    assert_eq!(paid.len(), 1, "one record for the whole transaction: {paid:?}");
    let paid = paid.first().unwrap();
    assert_eq!(paid.direction, TxDirection::Incoming);
    assert_eq!(paid.amount, Amount::from_base_units(1_500_000));
    assert_eq!(paid.fee, None);

    assert_eq!(
        lookups(&harness.fake, SWAP),
        0,
        "the native stream already reported the swap whole, internal transfers and all"
    );
    assert_eq!(lookups(&harness.fake, PAYOUT), 1, "two steps of one payout read it once");
}

#[tokio::test]
async fn a_rejected_step_and_the_steps_of_a_failed_transaction_move_nothing() {
    let refund = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 1_000_000);
    let mut reverted = ContractCall::new(PAYOUT, OPERATOR_HEX);
    reverted.contract_ret = "REVERT";
    reverted.steps = vec![refund];
    let refused = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 2_000_000).rejected();
    let mut partial = ContractCall::new(REJECTED, OPERATOR_HEX);
    partial.timestamp_millis = 1_786_585_500_000;
    let mut failed = ContractCall::new(SWAP, TRX_OWNER_HEX);
    failed.value_sun = 5_000_000;
    failed.contract_ret = "OUT_OF_ENERGY";
    failed.fee_sun = 345_000;
    failed.steps = vec![Step::paid(PAYER_HEX, TRX_OWNER_HEX, 3_000_000)];

    let internal = [refund.listed(&reverted), refused.listed(&partial)];
    let listed: Vec<&str> = internal.iter().map(String::as_str).collect();
    let fake = reverted.findable(
        &balances_only(TRX_OWNER)
            .on(Route::NativeHistory, history_page(&[failed.row().as_str()], None))
            .on(Route::TokenHistory, Answer::body(fixture!("page_empty")))
            .always(Route::InternalHistory, history_page(&listed, None)),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let reported = records(&sink.drain());
    assert_eq!(reported.len(), 1, "only the failed send is history: {reported:?}");
    let record = reported.first().unwrap();
    assert_eq!(record.txid.value(), SWAP);
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.direction, TxDirection::Outgoing);
    assert_eq!(record.amount, Amount::ZERO, "a failed call moved nothing, out or back");
    assert_eq!(record.fee, Some(Amount::from_base_units(345_000)), "and still cost its fee");
    assert_eq!(lookups(&harness.fake, REJECTED), 0, "a rejected step is never looked up");
}

#[tokio::test]
async fn an_own_call_the_internal_list_shows_first_is_recorded_from_the_native_one() {
    let refund = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 4_000_000);
    let mut swap = ContractCall::new(SWAP, TRX_OWNER_HEX);
    swap.value_sun = 10_000_000;
    swap.steps = vec![refund];
    let internal = history_page(&[refund.listed(&swap).as_str()], None);
    let fake = swap.findable(
        &quiet_history(&balances_only(TRX_OWNER)).always(Route::InternalHistory, internal),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    assert!(records(&sink.drain()).is_empty(), "the list lacks its fee and what it paid");

    fake.always(Route::NativeHistory, history_page(&[swap.row().as_str()], None));
    harness.clock.advance(HISTORY_SWEEP);
    pass(&harness, &sink).await;
    let [record] = trx_records(&sink.drain(), SWAP).try_into().expect("one record");
    assert_eq!(record.direction, TxDirection::Outgoing);
    assert_eq!(record.amount, Amount::from_base_units(6_000_000), "ten out, four back");
    assert_eq!(record.fee, Some(Amount::from_base_units(1_234_000)));
}

#[tokio::test]
async fn a_balance_change_the_native_stream_explains_is_no_news() {
    let oldest = transfer_row(&"b0".repeat(32), 1_786_585_000_000, TRX_OWNER_HEX, OTHER_HEX, 5);
    let fake = balances_only(TRX_OWNER)
        .on(Route::NativeHistory, history_page(&[oldest.as_str()], None))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    harness.fake.forget_calls();

    let newer = transfer_row(&"b1".repeat(32), 1_786_585_100_000, TRX_OWNER_HEX, OTHER_HEX, 5);
    fake.always(Route::NativeHistory, history_page(&[newer.as_str(), oldest.as_str()], None))
        .always(Route::Account, account(TRX_OWNER, 6_999_995));
    pass(&harness, &sink).await;
    assert_eq!(harness.fake.count(Route::InternalHistory), 0, "the change is explained");

    let newest = transfer_row(&"b2".repeat(32), 1_786_585_200_000, TRX_OWNER_HEX, OTHER_HEX, 5);
    fake.always(
        Route::NativeHistory,
        history_page(&[newest.as_str(), newer.as_str(), oldest.as_str()], None),
    )
    .always(Route::Account, account(TRX_OWNER, 6_999_989));
    pass(&harness, &sink).await;
    assert_eq!(harness.fake.count(Route::InternalHistory), 1, "a sun went unexplained");
}
