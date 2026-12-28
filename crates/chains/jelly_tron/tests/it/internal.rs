use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, ChainAdapter as _, TxDirection, TxOutcome, TxRecord, WalletEvent,
    test_util::{FakeEventSink, records},
};
use jelly_tron::{
    Route, TronConfig,
    test_util::{TRX_OWNER, TRX_OWNER_HEX, TRX_RECIPIENT_HEX},
};
use serde_json::Value;

use crate::common::{
    Answer, FakeNode, HISTORY_SWEEP, Harness, TRX, account, balances_only, canonical, fixture,
    head_after, history_page, pass, quiet_history, set_clock_after, transfer_row, txids, watched,
    watching_owner,
};

const PAYER_HEX: &str = "416804040d601e099c588b5e7392e92c56a54609c9";
const OPERATOR_HEX: &str = "4125883a7c842f157d3a4cbea1976c92591d674d16";
const OTHER_HEX: &str = TRX_RECIPIENT_HEX;

const PAYOUT: &str = "7a3f0c9e1b5d2a8c4e6f0b1d3c5e7a9b2d4f6a8c0e1b3d5f7a9c1e3b5d7f9a1c";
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
        fake.on_matching(Route::TransactionById, &self.txid, Answer::body(&self.held()))
            .on_matching(
                Route::NativeHistory,
                &format!("min_timestamp={}", self.timestamp_millis - 1),
                history_page(&[self.row().as_str()], None),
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

async fn watching(address: &str, fake: &Arc<FakeNode>) -> Harness {
    let harness = Harness::new(fake);
    harness.adapter.set_watch_set(&[watched(9, address)]).await.expect("it is watched");
    harness
}

#[tokio::test]
async fn a_contract_payout_is_recorded_as_incoming_trx_from_the_contract() {
    const PAID: &str = "TQRnCPeFea1enwDZtVUaFbErV7yaqNA3rG";
    const PAID_IN: &str = "ce53073f53b6fba3b450b2a0d0198cc21126c94134ac24f220fca87ffe239631";
    const NOTHING_IN: &str = "566b1d411782087164b18319a4c8931803435298e2bd1daa922d0a9c681aacab";
    let fake = quiet_history(&balances_only(PAID))
        .always(Route::InternalHistory, Answer::body(fixture!("internal_page1")))
        .on_matching(Route::TransactionById, PAID_IN, Answer::body(fixture!("internal_held")))
        .on_matching(
            Route::NativeHistory,
            "only_from=true",
            Answer::body(fixture!("internal_parent")),
        );
    let harness = watching(PAID, &fake).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let [record] = records(&sink.drain()).try_into().expect("the one that moved TRX");
    assert_eq!(record.txid.value(), PAID_IN, "the transaction the transfer ran in");
    assert_eq!((record.asset, record.direction), (TRX, TxDirection::Incoming));
    assert_eq!(record.amount, Amount::from_base_units(118_384_352));
    assert_eq!(
        record.counterparty,
        Some(canonical("410019fd4754f5670abf7b5b72f3892b4f795e61aa")),
        "the contract that paid"
    );
    assert_eq!(record.fee, None, "the account that called the contract paid the fee");
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!((record.height.value(), record.timestamp), (Some(82_494_721), Some(1_778_152_395)));

    let calls = harness.fake.calls();
    let internal = format!("/v1/accounts/{PAID}/internal-transactions");
    assert!(calls.iter().any(|call| call.route == Route::InternalHistory && call.path == internal));
    let parent = calls
        .iter()
        .find(|call| call.query.contains("only_from=true"))
        .expect("the payout was read from its sender's history");
    assert_eq!(parent.path, "/v1/accounts/TCEEJKaAT4mF3AsjqwUUHmHvosq67x3FTz/transactions");
    assert_eq!(lookups(&harness.fake, NOTHING_IN), 0, "a step that moved nothing");
}

#[tokio::test]
async fn a_payout_of_the_accounts_own_call_is_one_record_with_the_calls_fee() {
    const CALLER: &str = "TQW9QLBUPF2pYvhxSjMeTwBCrhm3s1sn2a";
    let pages: Value = serde_json::from_str(fixture!("own_call_payout")).unwrap();
    let page = |name: &str| Answer::body(&pages.get(name).expect("a page").to_string());
    let fake = quiet_history(&balances_only(CALLER))
        .always(Route::NativeHistory, page("native"))
        .always(Route::InternalHistory, page("internal"));
    let harness = watching(CALLER, &fake).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    let [record] = records(&sink.drain()).try_into().expect("one record for both rows");
    assert_eq!((record.asset, record.direction), (TRX, TxDirection::Incoming));
    assert_eq!(record.amount, Amount::from_base_units(6_471_728_420));
    assert_eq!(record.fee, Some(Amount::from_base_units(990_300)));
    assert_eq!(record.height.value(), Some(82_524_820));
}

#[tokio::test]
async fn an_internal_transfers_parent_is_found_beyond_the_first_sender_history_page() {
    let (parent, listed) = payout(PAYOUT, 85_304_911, 1_786_585_800_000);
    let other = ContractCall::new(SWAP, OPERATOR_HEX).row();
    let first_page = vec![other.as_str(); 200];
    let fake = paid_by(&parent, &listed)
        .on_matching(
            Route::NativeHistory,
            "only_from=true",
            history_page(&first_page, Some("FpParent")),
        )
        .on_matching(
            Route::NativeHistory,
            "fingerprint=FpParent",
            history_page(&[parent.row().as_str()], None),
        );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let reported = trx_records(&sink.drain(), PAYOUT);
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].amount, Amount::from_base_units(1_000_000));
    let calls = fake.calls();
    let pages: Vec<_> = calls.iter().filter(|call| call.query.contains("only_from=true")).collect();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].path, pages[1].path);
    assert_eq!(pages[1].query, format!("{}&fingerprint=FpParent", pages[0].query));

    fake.forget_calls();
    pass(&harness, &sink).await;
    assert_eq!(fake.count(Route::InternalHistory), 0);
}

fn parent_pages(fake: &FakeNode) -> usize {
    fake.calls().iter().filter(|call| call.query.contains("only_from=true")).count()
}

fn paid_by(parent: &ContractCall, listed: &str) -> Arc<FakeNode> {
    let receipt = format!(r#"{{"id":"aa","blockNumber":{}}}"#, parent.block);
    quiet_history(&balances_only(TRX_OWNER))
        .always(Route::InternalHistory, history_page(&[listed], None))
        .on_matching(Route::TransactionById, &parent.txid, Answer::body(&parent.held()))
        .on_matching(Route::TransactionInfoById, &parent.txid, Answer::body(&receipt))
}

#[tokio::test]
async fn bug_a_payout_its_senders_history_never_lists_is_recorded_from_its_own_steps() {
    let steps = [
        Step::paid(PAYER_HEX, TRX_OWNER_HEX, 1_000_000),
        Step::paid(OPERATOR_HEX, TRX_OWNER_HEX, 5_000_000),
        Step::paid(PAYER_HEX, TRX_OWNER_HEX, 9_000_000).rejected(),
    ];
    let paid = ContractCall::new(PAYOUT, OPERATOR_HEX);
    let mut reverted = paid.clone();
    reverted.contract_ret = "REVERT";
    let own = ContractCall::new(PAYOUT, TRX_OWNER_HEX);
    for (call, amount) in [(paid, Some(6_000_000)), (reverted, None), (own, None)] {
        let listed: Vec<String> = steps.iter().map(|step| step.listed(&call)).collect();
        let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
        let fake = paid_by(&call, "")
            .on_matching(Route::NativeHistory, "only_from=true", history_page(&[], None))
            .always(Route::InternalHistory, history_page(&listed, None));
        let harness = watching_owner(&fake, TronConfig::default()).await;
        let sink = FakeEventSink::new();
        pass(&harness, &sink).await;

        let reported = trx_records(&sink.drain(), PAYOUT);
        let amounts: Vec<u128> = reported.iter().map(|record| record.amount.base_units()).collect();
        assert_eq!(amounts, Vec::from_iter(amount), "{call:?}");
        for record in reported {
            assert_eq!(record.direction, TxDirection::Incoming);
            assert_eq!(record.counterparty, Some(canonical(OPERATOR_HEX)), "the larger payer");
            assert_eq!((record.outcome, record.fee), (TxOutcome::Success, None));
            assert_eq!(record.height.value(), Some(85_304_911));
        }
    }
}

/// The first page ends between two steps of one payout.
#[tokio::test]
async fn a_payout_a_page_cuts_in_two_is_recorded_from_all_its_steps() {
    let call = ContractCall::new(PAYOUT, OPERATOR_HEX);
    let first = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 1_000_000).listed(&call);
    let second = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 5_000_000).listed(&call);
    let fake = paid_by(&call, "")
        .on_matching(Route::NativeHistory, "only_from=true", history_page(&[], None))
        .always(Route::InternalHistory, history_page(&[&first], Some("Fp1")))
        .on_matching(Route::InternalHistory, "fingerprint=Fp1", history_page(&[&second], None));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let reported = trx_records(&sink.drain(), PAYOUT);
    let amounts: Vec<u128> = reported.iter().map(|record| record.amount.base_units()).collect();
    assert_eq!(amounts, [6_000_000]);
}

#[tokio::test]
async fn an_empty_sender_history_page_ends_the_search_for_a_parent() {
    let (parent, listed) = payout(PAYOUT, 85_304_911, 1_786_585_800_000);
    let fake = paid_by(&parent, &listed).on_matching(
        Route::NativeHistory,
        "only_from=true",
        history_page(&[], Some("FpEmpty")),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    assert_eq!(trx_records(&sink.drain(), PAYOUT).len(), 1, "from its own steps");
    assert_eq!(parent_pages(&fake), 1, "a page with no rows is the end of the history");
}

#[tokio::test]
async fn the_search_for_a_parent_stops_at_its_page_budget() {
    let (parent, listed) = payout(PAYOUT, 85_304_911, 1_786_585_800_000);
    let other = ContractCall::new(SWAP, OPERATOR_HEX).row();
    let mut fake = paid_by(&parent, &listed);
    for page in 1..=20u8 {
        let fingerprint = format!("Fp{page:02}");
        fake = fake.on_matching(
            Route::NativeHistory,
            "only_from=true",
            history_page(&[other.as_str()], Some(&fingerprint)),
        );
    }
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;

    assert_eq!(trx_records(&sink.drain(), PAYOUT).len(), 1, "from its own steps");
    assert_eq!(
        parent_pages(&fake),
        5,
        "an indexer that never runs out of fingerprints is not followed past the budget"
    );
}

#[tokio::test]
async fn a_transfer_whose_parent_is_listed_late_is_recorded_at_once_and_only_once() {
    let (late, row) = payout(PAYOUT, 85_304_911, 1_786_585_800_000);
    let fake = paid_by(&late, &row)
        .on_matching(Route::NativeHistory, "only_from=true", history_page(&[], None))
        .on_matching(
            Route::NativeHistory,
            "only_from=true",
            history_page(&[late.row().as_str()], None),
        );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let [paid] = trx_records(&sink.drain(), PAYOUT).try_into().expect("from its own steps");
    assert_eq!(paid.amount, Amount::from_base_units(1_000_000));

    harness.clock.advance(Duration::from_secs(60));
    harness.fake.forget_calls();
    pass(&harness, &sink).await;
    assert_eq!(harness.fake.count(Route::InternalHistory), 1);
    assert!(trx_records(&sink.drain(), PAYOUT).is_empty(), "the reread has nothing to add");
}

#[tokio::test]
async fn an_old_transfer_whose_parent_is_never_listed_does_not_hold_up_its_stream() {
    let (unlisted, unlisted_row) = payout(&"b1".repeat(32), 85_302_500, 1_786_578_600_000);
    let (listed, listed_row) = payout(&"b0".repeat(32), 85_302_400, 1_786_578_300_000);
    let fake = listed.findable(
        &paid_by(&unlisted, &unlisted_row)
            .always(
                Route::InternalHistory,
                history_page(&[unlisted_row.as_str(), listed_row.as_str()], None),
            )
            .on_matching(
                Route::NativeHistory,
                &format!("min_timestamp={}", unlisted.timestamp_millis - 1),
                history_page(&[], None),
            ),
    );
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let reported = records(&sink.drain());
    assert_eq!(txids(&reported), [&unlisted.txid, &listed.txid]);

    harness.fake.forget_calls();
    harness.clock.advance(HISTORY_SWEEP + Duration::from_secs(1));
    pass(&harness, &sink).await;
    assert_eq!(harness.fake.count(Route::InternalHistory), 1, "the sweep reads the stream");
    assert_eq!(lookups(&harness.fake, &unlisted.txid), 0, "and stops at the frontier");
    assert!(records(&sink.drain()).is_empty());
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

fn payout(txid: &str, block: u64, timestamp_millis: i64) -> (ContractCall, String) {
    let mut call = ContractCall::new(txid, OPERATOR_HEX);
    call.block = block;
    call.timestamp_millis = timestamp_millis;
    let step = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 1_000_000);
    call.steps = vec![step];
    let listed = step.listed(&call);
    (call, listed)
}

#[tokio::test]
async fn the_internal_stream_goes_on_where_its_budget_stopped_it() {
    const DAY_SECS: i64 = 86_400;
    const NEWEST: &str = "order_by=block_timestamp,desc";
    let (p0, row0) = payout(&"a0".repeat(32), 85_304_000, 1_786_583_000_000);
    let (p1, row1) = payout(&"a1".repeat(32), 85_304_100, 1_786_583_300_000);
    let (p2, row2) = payout(&"a2".repeat(32), 85_304_200, 1_786_583_600_000);
    let (p3, row3) = payout(&"a3".repeat(32), 85_304_300, 1_786_583_900_000);
    let (p4, row4) = payout(&"a4".repeat(32), 85_304_400, 1_786_584_200_000);
    let (p5, row5) = payout(&"a5".repeat(32), 85_304_500, 1_786_584_500_000);
    let mut fake = quiet_history(&balances_only(TRX_OWNER))
        .always(Route::NowBlock, head_after(DAY_SECS))
        .always(Route::InternalHistory, history_page(&[&row0, &row1], Some("Fp1")))
        .on_matching(Route::InternalHistory, NEWEST, history_page(&[&row2, &row1], Some("Fp2")))
        .on_matching(
            Route::InternalHistory,
            "min_timestamp=1786583300000",
            history_page(&[&row1, &row2], None),
        );
    for call in [&p0, &p1, &p2, &p3, &p4, &p5] {
        fake = call.findable(&fake);
    }
    let config = TronConfig { history_pages: 1, ..TronConfig::default() };
    let harness = watching_owner(&fake, config).await;
    set_clock_after(&harness.clock, DAY_SECS);
    let sink = FakeEventSink::new();
    assert!(!pass(&harness, &sink).await.is_history_complete);
    assert_eq!(txids(&records(&sink.drain())), [&p0.txid, &p2.txid]);
    assert!(pass(&harness, &sink).await.is_history_complete);
    assert_eq!(txids(&records(&sink.drain())), [&p1.txid]);

    fake.always(Route::Account, account(TRX_OWNER, 10_000_000))
        .always(Route::InternalHistory, history_page(&[&row5, &row4], Some("Fp3")))
        .on_matching(
            Route::InternalHistory,
            "min_timestamp=1786583600001",
            history_page(&[&row3, &row4], Some("Fp4")),
        )
        .on_matching(
            Route::InternalHistory,
            "min_timestamp=1786584200000",
            history_page(&[&row4, &row5], None),
        );
    pass(&harness, &sink).await;
    assert_eq!(txids(&records(&sink.drain())), [&p3.txid, &p5.txid]);
    pass(&harness, &sink).await;
    assert_eq!(txids(&records(&sink.drain())), [&p4.txid]);

    // The news of the balance is read for a minute.
    harness.clock.advance(Duration::from_secs(61));
    pass(&harness, &sink).await;
    harness.fake.forget_calls();
    pass(&harness, &sink).await;
    assert_eq!(harness.fake.count(Route::InternalHistory), 0, "caught up and nothing new");
    assert!(records(&sink.drain()).is_empty());
}

#[tokio::test]
async fn a_transaction_both_streams_list_reads_the_same_whichever_lists_it_first() {
    let refund = Step::paid(PAYER_HEX, TRX_OWNER_HEX, 4_000_000);
    let mut swap = ContractCall::new(SWAP, TRX_OWNER_HEX);
    swap.timestamp_millis = 1_786_575_000_000;
    swap.value_sun = 10_000_000;
    swap.fee_sun = 345_000;
    swap.steps = vec![refund];
    let native = || history_page(&[swap.row().as_str()], None);
    let internal = || history_page(&[refund.listed(&swap).as_str()], None);
    let quiet = || quiet_history(&balances_only(TRX_OWNER));

    let fake = swap.findable(&quiet().always(Route::InternalHistory, internal()));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    let sink = FakeEventSink::new();
    pass(&harness, &sink).await;
    let from_internal = trx_records(&sink.drain(), SWAP);
    fake.always(Route::NativeHistory, native());
    harness.clock.advance(HISTORY_SWEEP + Duration::from_secs(1));
    pass(&harness, &sink).await;
    let from_native = trx_records(&sink.drain(), SWAP);
    assert_eq!(from_internal.len(), 1, "{from_internal:?}");
    assert_eq!(from_internal, from_native, "the later list rewrites the row with the same values");
    let record = from_native.first().unwrap();
    assert_eq!(record.direction, TxDirection::Outgoing);
    assert_eq!(record.amount, Amount::from_base_units(6_000_000), "ten out, four back");
    assert_eq!(record.fee, Some(Amount::from_base_units(345_000)));
    assert_eq!(record.counterparty, Some(canonical(PAYER_HEX)));

    let fake = swap.findable(&quiet().always(Route::NativeHistory, native()));
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &sink).await;
    let native_first = trx_records(&sink.drain(), SWAP);
    fake.always(Route::InternalHistory, internal());
    harness.clock.advance(HISTORY_SWEEP + Duration::from_secs(1));
    pass(&harness, &sink).await;
    let internal_later = trx_records(&sink.drain(), SWAP);
    assert_eq!(internal_later.len(), 1, "{internal_later:?}");
    assert_eq!(native_first, internal_later);
    assert_eq!(native_first, from_native);

    let fake =
        quiet().always(Route::NativeHistory, native()).always(Route::InternalHistory, internal());
    let harness = watching_owner(&fake, TronConfig::default()).await;
    pass(&harness, &sink).await;
    assert_eq!(trx_records(&sink.drain(), SWAP), from_native);
    assert_eq!(lookups(&harness.fake, SWAP), 0, "the native row was already whole");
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
