use std::collections::HashSet;
use std::mem::take;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainError, ChainId, Clock as _,
    CursorBytes, CursorScope, CursorStore as _, Deadline, EndpointAttempt, FailureKind, HeldReason,
    KeyKind, ScanStream, WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder, assert_refused,
        balance_updates, balances, endpoint, key_material_of,
    },
};
use jelly_net::NetError;
use jelly_xrp::{ENTRY, Method, XrpAdapter, XrpError, XrpNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::common::{BUSY, Node, OWNER, RECIPIENT, key, request, transaction, watched};

#[tokio::test]
async fn history_pages_resume_across_adapter_restarts() {
    let node = Node::new();
    for sequence in 1..=4 {
        node.state.lock().pages.push_back(json!({
            "account":OWNER,"validated":true,"ledger_index_min":32570,"ledger_index_max":90_000_000,
            "transactions":[],"marker":{"ledger":80_000_000,"seq":sequence},
        }));
    }
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(!progress.is_history_complete);
    assert_eq!(node.cursors.advance_count(), 3);
    drop(adapter);
    let adapter = node.adapter().await;
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    let history = node.calls_to(Method::AccountTx);
    assert!(history[0].get("marker").is_none());
    assert_eq!(history[3]["marker"]["seq"], 3);
}

#[tokio::test]
async fn bug_servers_that_keep_only_recent_ledgers_still_show_what_arrives() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    let row = |hash: &str, ledger: u32| {
        let mut row = transaction(&hash.repeat(32), "tesSUCCESS", 10_000_000, 7_999_990);
        row["ledger_index"] = ledger.into();
        row
    };
    let (held, arrived) = (row("AB", 89_999_990), row("CD", 90_000_001));
    let page = |first_ledger: u32, last_ledger: u32, rows: &[&Value]| {
        json!({"account":OWNER,"validated":true,"ledger_index_min":first_ledger,
            "ledger_index_max":last_ledger,"transactions":rows})
    };
    let first = 89_999_488;
    // A pass first asks for the old ledgers, and then goes on with the recent ones.
    for (ledger, next_ledger, rows, hash) in
        [(90_000_000, first, &[&held][..], "AB"), (90_000_001, 90_000_001, &[&arrived], "CD")]
    {
        node.state.lock().ledger = ledger;
        node.state.lock().pages =
            [page(first, ledger, &[&held]), page(next_ledger, ledger, rows)].into();
        let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert!(!progress.is_history_complete, "the older ledgers are still unread");
        let [record] = sink.records().try_into().expect("a row read before is not written again");
        assert_eq!(record.txid.value(), hash.repeat(32));
        let asked = node.calls_to(Method::AccountTx).pop().unwrap();
        assert_eq!(asked["ledger_index_min"], next_ledger);
    }
    assert_eq!(node.cursors.advance_count(), 0);

    // A server with the whole history reads it from the start.
    node.state.lock().pages = [page(32_570, 90_000_001, &[&held, &arrived])].into();
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    assert_eq!(sink.records().len(), 2);
    assert_eq!(node.calls_to(Method::AccountTx).last().unwrap()["ledger_index_min"], 32_570);
}

#[tokio::test]
async fn bug_one_wrong_ledger_does_not_end_the_history() {
    for is_half_read in [false, true] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let sink = FakeEventSink::new();
        {
            let mut state = node.state.lock();
            state.ledger = 4_000_000_000;
            if is_half_read {
                for sequence in 1..=3 {
                    state.pages.push_back(json!({"account":OWNER,"validated":true,
                        "ledger_index_min":32_570,"ledger_index_max":4_000_000_000_u32,
                        "transactions":[],"marker":{"ledger":32_571,"seq":sequence}}));
                }
            }
        }
        let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert_eq!(progress.is_history_complete, !is_half_read);
        node.clock.advance(Duration::from_secs(4));
        let arrived = transaction(&"CD".repeat(32), "tesSUCCESS", 10_000_000, 12_000_000);
        {
            let mut state = node.state.lock();
            state.ledger = 90_000_001;
            state.pages = [json!({"account":OWNER,"validated":true,"ledger_index_min":32_570,
                "ledger_index_max":90_000_001,"transactions":[arrived]})]
            .into();
        }
        assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
        let last = node.calls_to(Method::AccountTx).pop().unwrap();
        assert_eq!(last["ledger_index_min"], 32_570);
        assert_eq!(last["ledger_index_max"], 90_000_001);
        assert_eq!(sink.records().len(), 1);
    }
}

#[tokio::test]
async fn bug_an_account_nothing_changed_is_asked_for_no_history() {
    let node = Node::new();
    let adapter = node.adapter().await;
    // A payment arrives in the third pass, and a server that leaves the ledger out proves nothing.
    for (ledger, previous_ledger, call_count) in [
        (90_000_000, Some(80_000_000), 1),
        (90_000_001, Some(80_000_000), 1),
        (90_000_301, Some(90_000_301), 2),
        (90_000_302, None, 3),
    ] {
        node.state.lock().ledger = ledger;
        node.state.lock().sender.previous_ledger = previous_ledger;
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert!(progress.is_history_complete);
        assert_eq!(node.calls_to(Method::AccountTx).len(), call_count, "{ledger}");
    }
    let history = node.calls_to(Method::AccountTx);
    let first_ledgers: Vec<&Value> = history.iter().map(|call| &call["ledger_index_min"]).collect();
    assert_eq!(first_ledgers, [32_570, 90_000_001, 90_000_302], "each goes on after the last");
}

#[tokio::test]
async fn an_address_without_an_account_is_asked_for_its_history_once_in_256_ledgers() {
    let node = Node::new();
    node.state.lock().sender.is_funded = false;
    let adapter = node.adapter().await;
    for (ledger, call_count) in
        [(90_000_000, 1), (90_000_001, 1), (90_000_255, 1), (90_000_256, 2), (90_000_511, 2)]
    {
        node.state.lock().ledger = ledger;
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert!(progress.is_history_complete);
        assert_eq!(node.calls_to(Method::AccountTx).len(), call_count, "{ledger}");
    }
    assert_eq!(node.cursors.advance_count(), 2, "a pass that reads no history stores nothing");
    assert_eq!(node.calls_to(Method::AccountTx)[1]["ledger_index_min"], 90_000_001);
}

#[tokio::test]
async fn the_payment_that_creates_an_account_shows_in_the_next_pass() {
    let node = Node::new();
    node.state.lock().sender.is_funded = false;
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    for ledger in [90_000_000, 90_000_001] {
        node.state.lock().ledger = ledger;
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    }
    assert!(sink.records().is_empty());
    let mut created = transaction(&"CD".repeat(32), "tesSUCCESS", 0, 10_000_000);
    created["ledger_index"] = 90_000_002.into();
    {
        let mut state = node.state.lock();
        state.ledger = 90_000_002;
        state.sender.is_funded = true;
        state.sender.previous_ledger = Some(90_000_002);
        state.pages.push_back(json!({"account":OWNER,"validated":true,
            "ledger_index_min":90_000_001,"ledger_index_max":90_000_002,
            "transactions":[created]}));
    }
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_eq!(sink.records().len(), 1);
    let history = node.calls_to(Method::AccountTx);
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["ledger_index_min"], 90_000_001, "the first unread ledger");
}

#[tokio::test]
async fn an_account_gone_since_the_last_pass_has_its_history_read_at_once() {
    let node = Node::new();
    node.state.lock().sender.previous_ledger = Some(80_000_000);
    let adapter = node.adapter().await;
    for (ledger, is_funded, call_count) in [
        (90_000_000, true, 1),
        (90_000_001, false, 2),
        (90_000_002, false, 2),
        (90_000_003, true, 2),
        (90_000_004, false, 3),
    ] {
        node.state.lock().ledger = ledger;
        node.state.lock().sender.is_funded = is_funded;
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(node.calls_to(Method::AccountTx).len(), call_count, "{ledger}");
    }
}

#[tokio::test]
async fn an_address_without_an_account_is_read_again_after_a_restart_or_a_lost_cursor() {
    let node = Node::new();
    node.state.lock().sender.is_funded = false;
    node.adapter().await.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.state.lock().ledger = 90_000_001;
    let adapter = node.adapter().await;
    for _ in 0..2 {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    }
    let lost = CursorBytes::copied(b"not json");
    let scope = CursorScope::Address(1);
    node.cursors.advance(scope, ScanStream::XrpTransactions, lost).await.unwrap();
    for _ in 0..2 {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    }
    let history = node.calls_to(Method::AccountTx);
    let first_ledgers: Vec<&Value> = history.iter().map(|call| &call["ledger_index_min"]).collect();
    assert_eq!(first_ledgers, [32_570, 90_000_001, 32_570]);
}

#[tokio::test]
async fn bug_balances_show_and_a_payment_leaves_while_a_history_is_read() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    let sink = FakeEventSink::new();
    let history = node.history.lock().await;
    let paying = async {
        assert_eq!(balance_ids(&sink), [1, 2]);
        let discarded = adapter.build_tx(&request()).await.unwrap();
        adapter.pending_tracker().unwrap().discard(&discarded).await.unwrap();
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        drop(history);
    };
    let paying = timeout(Duration::from_secs(5), paying);
    let (progress, paid) = tokio::join!(adapter.sync(Deadline::NEVER, &sink), paying);
    paid.expect("the pass holds nothing a payment needs");
    progress.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 1);
    assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), BUSY);
}

#[tokio::test]
async fn unvalidated_history_never_advances_the_cursor() {
    let node = Node::new();
    let mut tx = transaction(&"AB".repeat(32), "tesSUCCESS", 10_000_000, 7_999_990);
    tx["validated"] = false.into();
    node.state.lock().pages.push_back(json!({"account":OWNER,"validated":true,
        "ledger_index_min":32570,"ledger_index_max":90_000_000,"transactions":[tx]}));
    let adapter = node.adapter().await;
    let error = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
    assert_eq!(node.cursors.advance_count(), 0);
    assert_eq!(
        node.cursors.load_scan(CursorScope::Address(1), ScanStream::XrpTransactions).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn bug_an_address_whose_history_cannot_be_read_does_not_hide_the_next_ones_balance() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    let sink = FakeEventSink::new();
    node.state.lock().pages.push_back(json!({"account":RECIPIENT,"validated":true,
        "ledger_index_min":32570,"ledger_index_max":90_000_000,"transactions":[]}));
    adapter.sync(Deadline::NEVER, &sink).await.unwrap_err();
    assert_eq!(
        balance_ids(&sink),
        [1, 2],
        "expected both addresses to report a balance while the first one's history cannot be read"
    );
}

fn balance_ids(sink: &FakeEventSink) -> Vec<i64> {
    balances(&sink.drain()).into_iter().map(|(address_id, ..)| address_id).collect()
}

#[tokio::test]
async fn each_pass_starts_one_address_further_on() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    for order in [[1, 2], [2, 1], [1, 2]] {
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert_eq!(balance_ids(&sink), order);
    }
}

#[tokio::test]
async fn an_unreadable_history_cursor_walks_the_address_again_and_blocks_no_payment() {
    for bytes in [
        b"not json".as_slice(),
        br#"{"version":99,"next_ledger":null,"last_ledger":null,"marker":null}"#,
        br#"{"version":1,"next_ledger":"invalid"}"#,
    ] {
        let node = Node::new();
        let scope = CursorScope::Address(1);
        node.cursors
            .advance(scope, ScanStream::XrpTransactions, CursorBytes::copied(bytes))
            .await
            .unwrap();
        let adapter = node.adapter().await;
        for _ in 0..2 {
            let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
            assert!(progress.is_history_complete);
        }
        let history = node.calls_to(Method::AccountTx);
        assert_eq!(history.len(), 1, "the first pass stored a readable cursor");
        assert_eq!(history[0]["ledger_index_min"], 32_570);
        adapter.build_tx(&request()).await.unwrap();
    }
}

fn none_ready() -> XrpError {
    NetError::NoneReady { chain: ChainId::Xrp, operation: "account_info" }.into()
}

fn timed_out() -> XrpError {
    let attempts = vec![EndpointAttempt::new(endpoint(), FailureKind::Timeout, "")];
    let operation = "account_info";
    NetError::AllFailed { chain: ChainId::Xrp, operation, attempts, has_sent: true }.into()
}

/// Each try can take 45 seconds.
#[tokio::test]
async fn a_pass_with_no_endpoint_ready_stops_at_the_first_address() {
    for failure in [none_ready as fn() -> XrpError, timed_out] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
        adapter.set_watch_set(&[watched(), second]).await.unwrap();
        node.state.lock().failures =
            [OWNER, RECIPIENT].map(|address| (address.to_owned(), failure)).into();
        let failed = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
        assert!(matches!(failed, Err(ChainError::EndpointsDown { .. })), "{failed:?}");
        assert_eq!(node.calls_to(Method::AccountInfo).len(), 1);
    }
}

#[tokio::test]
async fn bug_a_silent_address_with_a_payment_on_its_way_starves_no_other() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.state.lock().failures = vec![(OWNER.to_owned(), timed_out)];
    node.state.lock().calls.clear();
    let sink = FakeEventSink::new();
    for _ in 0..2 {
        adapter.sync(Deadline::NEVER, &sink).await.expect_err("one address is unread");
    }
    assert_eq!(balance_ids(&sink), [2]);
    let [history] = node.calls_to(Method::AccountTx).try_into().expect("one history is read");
    assert_eq!(history["account"], RECIPIENT);
    let accounts = node.calls_to(Method::AccountInfo);
    let asked = accounts.iter().filter(|params| params["account"] == OWNER);
    assert_eq!(asked.count(), 2, "once in each pass");
}

#[tokio::test]
async fn bug_a_balance_older_than_the_last_one_read_is_not_announced() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    for (ledger, balance_drops) in [(90_000_001, 7_999_990), (90_000_000, 10_000_000)] {
        {
            let mut state = node.state.lock();
            state.ledger = ledger;
            state.balance_drops = balance_drops;
        }
        let _ = adapter.sync(Deadline::NEVER, &sink).await;
    }
    let announced: Vec<u128> =
        balances(&sink.drain()).into_iter().map(|(.., balance)| balance.base_units()).collect();
    assert_eq!(
        announced.last(),
        Some(&7_999_990),
        "expected the balance of validated ledger 90,000,001 to stand when the next server is \
         still at 90,000,000, but the passes announced {announced:?}"
    );
}

#[tokio::test]
async fn balances_are_total_xrp_and_history_uses_actual_balance_changes() {
    let node = Node::new();
    node.state.lock().ledger = 90_000_001;
    let mut tx = transaction(&"CD".repeat(32), "tesSUCCESS", 10_000_000, 9_999_980);
    tx["Amount"] = "1000000000000".into();
    tx["Flags"] = 0x0002_0000.into();
    tx["meta"]["delivered_amount"] = "10".into();
    node.state.lock().pages.push_back(json!({"account":OWNER,"validated":true,
        "ledger_index_min":32570,"ledger_index_max":90_000_001,"transactions":[tx]}));
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let events = sink.drain();
    assert!(events.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(balance) if balance.balance.base_units() == 10_000_000 && balance.held[&HeldReason::Reserve].base_units() == 1_400_000)));
    assert!(events.iter().any(
        |event| matches!(event, WalletEvent::TxDetected(record) if record.amount.base_units() == 10)
    ));
}

const TIP: u64 = 90_000_000;
const HISTORY_LEDGERS: RangeInclusive<u64> = 50_000_001..=50_000_602;

/// Answers as rippled on the first pass and as Clio after. rippled's marker names the next
/// row it hasn't returned and Clio's the last row it returned.
#[derive(Debug, Default)]
struct SwitchingServers {
    passes: Mutex<u32>,
}

impl SwitchingServers {
    fn history_page(&self, params: &Value) -> Value {
        let is_clio = *self.passes.lock() > 1;
        let number = |name: &str| params[name].as_u64().expect("the request names its range");
        let first = number("ledger_index_min");
        let last = number("ledger_index_max");
        let limit = usize::try_from(number("limit")).expect("a page limit fits usize");
        let ledgers: Vec<u64> =
            HISTORY_LEDGERS.filter(|ledger| (first..=last).contains(ledger)).collect();
        let start = match params.get("marker") {
            Some(marker) => {
                let resume = marker["ledger"].as_u64().expect("the fake wrote the marker");
                ledgers
                    .iter()
                    .position(|ledger| if is_clio { *ledger > resume } else { *ledger >= resume })
                    .unwrap_or(ledgers.len())
            }
            None => 0,
        };
        let page: Vec<u64> = ledgers.iter().skip(start).take(limit).copied().collect();
        let mut transactions = Vec::with_capacity(page.len());
        for ledger in &page {
            let mut row =
                transaction(&format!("{ledger:064X}"), "tesSUCCESS", 10_000_000, 7_999_990);
            row["ledger_index"] = (*ledger).into();
            transactions.push(row);
        }
        let mut result = json!({"account":OWNER,"validated":true,"ledger_index_min":first,
            "ledger_index_max":last,"transactions":transactions});
        if let Some(unreturned) = ledgers.iter().skip(start).nth(limit) {
            let resume = if is_clio {
                page.last().expect("a page that stops short holds rows")
            } else {
                unreturned
            };
            result["marker"] = json!({"ledger":resume,"seq":0});
        }
        result
    }
}

#[async_trait]
impl XrpNode for SwitchingServers {
    async fn call(&self, method: Method, params: &Value) -> Result<Value, XrpError> {
        match method {
            Method::ServerState => {
                let mut passes = self.passes.lock();
                *passes += 1;
                Ok(json!({"state":{"validated_ledger":{"seq":TIP,"hash":"AB".repeat(32),
                    "reserve_base":1_000_000,"reserve_inc":200_000,"close_time":0}}}))
            }
            Method::AccountInfo => Ok(json!({"validated":true,"ledger_index":TIP,"account_data":{
                "Account":OWNER,"Balance":"10000000","Sequence":7,"OwnerCount":0,"Flags":0}})),
            Method::AccountTx => Ok(self.history_page(params)),
            Method::ServerInfo
            | Method::AccountObjects
            | Method::DepositAuthorized
            | Method::Fee
            | Method::LedgerEntry
            | Method::Tx
            | Method::Submit => panic!("a sync sends no {} call", method.as_str()),
        }
    }

    async fn broadcast(&self, _blob: &str, _should_fail_hard: bool) -> Result<Value, XrpError> {
        panic!("a sync submits nothing")
    }
}

#[tokio::test]
async fn a_history_marker_resumed_on_another_server_skips_no_transaction() {
    let adapter = XrpAdapter::new(
        Arc::new(SwitchingServers::default()),
        Arc::new(MemoryCursorStore::new()),
        Arc::new(FakeClock::default()),
    );
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    for _ in 0..10 {
        if adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete {
            break;
        }
    }
    let detected: HashSet<String> =
        sink.records().iter().map(|record| record.txid.value().to_owned()).collect();
    let missing: Vec<u64> =
        HISTORY_LEDGERS.filter(|ledger| !detected.contains(&format!("{ledger:064X}"))).collect();
    assert!(
        missing.is_empty(),
        "expected every transaction in the account's history to be detected, but the ones in \
         ledgers {missing:?} were skipped when a marker stored by one server was resumed on \
         another"
    );
}

async fn has_more_at_once(adapter: &XrpAdapter) -> bool {
    timeout(Duration::ZERO, adapter.wait_activity()).await.is_ok()
}

#[tokio::test]
async fn a_long_history_is_read_on_at_once_and_a_finished_or_pruned_one_waits_for_the_poll() {
    let adapter = XrpAdapter::new(
        Arc::new(SwitchingServers::default()),
        Arc::new(MemoryCursorStore::new()),
        Arc::new(FakeClock::default()),
    );
    adapter.set_watch_set(&[watched()]).await.unwrap();
    for is_read in [false, true, true] {
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(progress.is_history_complete, is_read);
        assert_eq!(has_more_at_once(&adapter).await, !is_read);
    }

    let pruned = Node::new();
    pruned.state.lock().first_ledger = 89_999_488;
    let stuck = Node::new();
    for sequence in 1..=3 {
        stuck.state.lock().pages.push_back(json!({"account":OWNER,"validated":true,
            "ledger_index_min":32_570,"ledger_index_max":90_000_000,"transactions":[],
            "marker":{"ledger":32_570,"seq":sequence}}));
    }
    for node in [pruned, stuck] {
        let adapter = node.adapter().await;
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert!(!progress.is_history_complete);
        assert!(!has_more_at_once(&adapter).await, "another pass would get no further");
    }
}

#[tokio::test]
async fn a_server_hours_behind_does_not_start_the_history_over() {
    let node = Node::new();
    node.adapter().await.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.state.lock().ledger -= 5_000;
    // A new adapter knows no newer ledger than the server's.
    node.adapter().await.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(node.calls_to(Method::AccountTx).len(), 1);
    assert_eq!(node.cursors.advance_count(), 1);
}

#[tokio::test]
async fn the_reserve_of_an_account_is_the_held_part_of_its_balance() {
    for (balance_drops, owner_count, held_drops) in
        [(10_000_000, 2, 1_400_000), (1_000_000, 0, 1_000_000), (900_000, 0, 900_000)]
    {
        let node = Node::new();
        {
            let mut state = node.state.lock();
            state.balance_drops = balance_drops;
            state.owner_count = owner_count;
        }
        let adapter = node.adapter().await;
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        let expected =
            BalanceUpdate::new(1, AssetId::Native(ChainId::Xrp), Amount::from(balance_drops))
                .holding(HeldReason::Reserve, Amount::from(held_drops));
        assert_eq!(balance_updates(&sink.drain()), [expected]);
    }
}

/// Twenty accounts a transaction changed once, on a server that takes four seconds for a history
/// and one for anything else.
#[derive(Debug)]
struct Crowd {
    clock: Arc<FakeClock>,
    calls: Mutex<Vec<(Method, Value)>>,
}

impl Crowd {
    fn watched() -> Vec<WatchedAddress> {
        let one = |id: u8| {
            let key = key_material_of(KeyKind::Secp256k1, vec![id; 32]);
            let address = ENTRY.address(&key, None).expect("a key has an address");
            WatchedAddressBuilder::new(id.into(), ChainId::Xrp, &address).build()
        };
        (1..=20).map(one).collect()
    }
}

#[async_trait]
impl XrpNode for Crowd {
    async fn call(&self, method: Method, params: &Value) -> Result<Value, XrpError> {
        let pace_secs = if method == Method::AccountTx { 4 } else { 1 };
        self.clock.advance(Duration::from_secs(pace_secs));
        self.calls.lock().push((method, params["account"].clone()));
        match method {
            Method::ServerState => Ok(json!({"state":{"validated_ledger":{"seq":90_000_000,
                "hash":"AB".repeat(32),"reserve_base":1_000_000,"reserve_inc":200_000,
                "close_time":self.clock.now_secs()? - 946_684_800}}})),
            Method::AccountInfo => Ok(json!({"validated":true,"ledger_index":90_000_000,
                "account_data":{"Account":params["account"],"Balance":"10000000","Sequence":7,
                    "OwnerCount":0,"Flags":0,"PreviousTxnLgrSeq":80_000_000}})),
            Method::AccountTx => Ok(json!({"account":params["account"],"validated":true,
                "transactions":[],"ledger_index_min":params["ledger_index_min"],
                "ledger_index_max":params["ledger_index_max"]})),
            Method::ServerInfo
            | Method::AccountObjects
            | Method::DepositAuthorized
            | Method::Fee
            | Method::LedgerEntry
            | Method::Tx
            | Method::Submit => panic!("a sync sends no {method} call"),
        }
    }

    async fn broadcast(&self, _blob: &str, _should_fail_hard: bool) -> Result<Value, XrpError> {
        panic!("a sync submits nothing")
    }
}

#[tokio::test]
async fn bug_every_balance_of_a_large_wallet_shows_before_any_history_is_read() {
    let crowd = Arc::new(Crowd { clock: Arc::new(FakeClock::default()), calls: Mutex::default() });
    let adapter = XrpAdapter::new(
        Arc::<Crowd>::clone(&crowd),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&crowd.clock),
    );
    adapter.set_watch_set(&Crowd::watched()).await.unwrap();
    let mut histories = Vec::new();
    for pass in 1..=5 {
        let sink = FakeEventSink::new();
        // The ledger, the twenty accounts in half of the rest, and five histories.
        let deadline = crowd.clock.deadline_in(Duration::from_secs(41));
        let progress = adapter.sync(deadline, &sink).await.unwrap();
        let mut shown = balance_ids(&sink);
        shown.sort_unstable();
        assert_eq!(shown, (1..=20).collect::<Vec<i64>>(), "pass {pass}");
        let calls = take(&mut *crowd.calls.lock());
        let read = calls.into_iter().filter(|(method, _)| *method == Method::AccountTx);
        histories.extend(read.map(|(_, address)| address));
        assert_eq!(progress.is_history_complete, histories.len() == 20, "pass {pass}");
    }
    let every: Vec<Value> =
        Crowd::watched().iter().map(|entry| json!(entry.address.value())).collect();
    assert_eq!(histories, every, "each history is read once, from where the last pass stopped");
}

#[tokio::test]
async fn bug_a_pass_too_short_for_every_balance_still_reads_them_all_and_every_history() {
    for budget_secs in [4, 7, 19, 21, 60] {
        let crowd =
            Arc::new(Crowd { clock: Arc::new(FakeClock::default()), calls: Mutex::default() });
        let adapter = XrpAdapter::new(
            Arc::<Crowd>::clone(&crowd),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&crowd.clock),
        );
        adapter.set_watch_set(&Crowd::watched()).await.unwrap();
        let sink = FakeEventSink::new();
        for _ in 0..40 {
            let deadline = crowd.clock.deadline_in(Duration::from_secs(budget_secs));
            let progress = adapter.sync(deadline, &sink).await.unwrap();
            let read = read_histories(&crowd.calls.lock()).len();
            assert!(!progress.is_history_complete || read == 20, "{budget_secs} s: {read} read");
        }
        let shown: HashSet<i64> = balance_ids(&sink).into_iter().collect();
        let read = read_histories(&crowd.calls.lock()).len();
        assert_eq!((shown.len(), read), (20, 20), "balances and histories in {budget_secs} s");
    }
}

fn read_histories(calls: &[(Method, Value)]) -> HashSet<String> {
    let read = calls.iter().filter(|(method, _)| *method == Method::AccountTx);
    read.filter_map(|(_, address)| address.as_str().map(str::to_owned)).collect()
}
