use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, CursorBytes, CursorScope, CursorStore as _, Deadline,
    HeldReason, ScanStream, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder, balances},
};
use jelly_xrp::{Method, XrpAdapter, XrpError, XrpNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::common::{Node, OWNER, RECIPIENT, key, request, transaction, watched};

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
    let row = transaction(&"AB".repeat(32), "tesSUCCESS", 10_000_000, 7_999_990);
    let page = |first_ledger: u32| {
        json!({"account":OWNER,"validated":true,"ledger_index_min":first_ledger,
            "ledger_index_max":90_000_001,"transactions":[row]})
    };
    node.state.lock().ledger = 90_000_001;
    node.state.lock().first_ledger = 89_999_488;
    node.state.lock().pages = [page(89_999_488), page(89_999_488)].into();
    for record_count in [1, 0] {
        let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert!(!progress.is_history_complete, "the older ledgers are still unread");
        assert_eq!(sink.records().len(), record_count, "each row is read once");
    }
    assert_eq!(node.cursors.advance_count(), 0);

    node.state.lock().pages = [page(32_570)].into();
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    assert_eq!(sink.records().len(), 1, "a server with every ledger reads them all");
}

#[tokio::test]
async fn bug_one_wrong_ledger_does_not_end_the_history() {
    // The second read of a marker that doesn't move leaves the walk half done.
    for marker in [None, Some("stuck")] {
        let node = Node::new();
        let adapter = node.adapter().await;
        node.state.lock().ledger = 4_000_000_000;
        let page = json!({"account":OWNER,"validated":true,"transactions":[],"marker":marker,
            "ledger_index_min":32_570,"ledger_index_max":4_000_000_000_u32});
        node.state.lock().pages = [page.clone(), page].into();
        let read = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
        assert_eq!(read.is_ok(), marker.is_none());
        node.clock.advance(Duration::from_secs(4));
        node.state.lock().ledger = 90_000_000;
        node.state.lock().pages.clear();
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        let last = node.calls_to(Method::AccountTx).pop().unwrap();
        assert_eq!((&last["ledger_index_min"], &last["marker"]), (&json!(32_570), &Value::Null));
        assert_eq!(last["ledger_index_max"], 90_000_000);
    }
}

#[tokio::test]
async fn bug_an_account_nothing_changed_is_asked_for_no_history() {
    let node = Node::new();
    let adapter = node.adapter().await;
    for (previous_ledger, call_count) in [(80_000_000, 1), (80_000_000, 1), (90_000_001, 2)] {
        node.state.lock().sender.previous_ledger = Some(previous_ledger);
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert!(progress.is_history_complete);
        assert_eq!(node.calls_to(Method::AccountTx).len(), call_count);
        node.state.lock().ledger = 90_000_001;
    }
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
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        drop(history);
    };
    let paying = timeout(Duration::from_secs(5), paying);
    let (progress, paid) = tokio::join!(adapter.sync(Deadline::NEVER, &sink), paying);
    paid.expect("the pass holds nothing a payment needs");
    progress.unwrap();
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

#[tokio::test]
async fn a_pass_with_no_endpoint_ready_stops_at_the_first_address() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    node.state.lock().has_no_endpoint_ready = true;
    let failed = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    assert!(matches!(failed, Err(ChainError::EndpointsDown { .. })), "{failed:?}");
    assert_eq!(node.calls_to(Method::AccountInfo).len(), 1);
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
    async fn call(&self, method: Method, params: Value) -> Result<Value, XrpError> {
        match method {
            Method::ServerState => {
                let mut passes = self.passes.lock();
                *passes += 1;
                Ok(json!({"state":{"validated_ledger":{"seq":TIP,"hash":"AB".repeat(32),
                    "reserve_base":1_000_000,"reserve_inc":200_000,"close_time":0}}}))
            }
            Method::AccountInfo => Ok(json!({"validated":true,"ledger_index":TIP,"account_data":{
                "Account":OWNER,"Balance":"10000000","Sequence":7,"OwnerCount":0,"Flags":0}})),
            Method::AccountTx => Ok(self.history_page(&params)),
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
