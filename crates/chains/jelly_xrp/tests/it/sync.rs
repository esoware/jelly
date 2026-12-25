use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, CursorScope, CursorStore as _, Deadline, ScanStream,
    WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder, balances},
};
use jelly_xrp::{Method, XrpAdapter, XrpError, XrpNode};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::common::{Node, OWNER, RECIPIENT, transaction, watched};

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
async fn a_truncated_history_range_cannot_look_complete() {
    let node = Node::new();
    node.state.lock().pages.push_back(json!({"account":OWNER,"validated":true,
        "ledger_index_min":89_000_000,"ledger_index_max":90_000_000,"transactions":[]}));
    let adapter = node.adapter().await;
    let error = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
    assert_eq!(node.cursors.advance_count(), 0);
}

#[tokio::test]
async fn bug_an_address_whose_history_cannot_be_read_does_not_hide_the_next_ones_balance() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, ChainId::Xrp, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    let sink = FakeEventSink::new();
    for _ in 0..3 {
        node.state.lock().pages.push_back(json!({"account":OWNER,"validated":true,
            "ledger_index_min":89_000_000,"ledger_index_max":90_000_000,"transactions":[]}));
        let _ = adapter.sync(Deadline::NEVER, &sink).await;
    }
    let updated: HashSet<i64> =
        balances(&sink.drain()).into_iter().map(|(address_id, ..)| address_id).collect();
    assert_eq!(
        updated,
        HashSet::from([1, 2]),
        "expected both addresses to report a balance while the first one's history cannot be read"
    );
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
    assert!(events.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(balance) if balance.balance.base_units() == 10_000_000)));
    assert!(events.iter().any(
        |event| matches!(event, WalletEvent::TxDetected(record) if record.amount.base_units() == 10)
    ));
}

#[tokio::test]
async fn a_row_that_only_threads_an_account_does_not_stop_history() {
    let node = Node::new();
    node.state.lock().ledger = 90_000_001;
    let mut trust_set = transaction(&"63".repeat(32), "tesSUCCESS", 10_000_000, 9_999_990);
    trust_set["meta"]["AffectedNodes"].as_array_mut().unwrap().push(json!({"ModifiedNode":{
        "LedgerEntryType":"AccountRoot","LedgerIndex":"BF".repeat(32),
        "PreviousTxnID":"AB".repeat(32),"PreviousTxnLgrSeq":40_000_000}}));
    let mut incoming = transaction(&"CD".repeat(32), "tesSUCCESS", 9_999_990, 10_000_990);
    incoming["Account"] = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh".into();
    incoming["Destination"] = OWNER.into();
    node.state.lock().pages.push_back(json!({"account":OWNER,"validated":true,
        "ledger_index_min":32570,"ledger_index_max":90_000_001,"transactions":[trust_set, incoming]}));
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    let detected: Vec<_> = sink.records().iter().map(|record| record.amount.base_units()).collect();
    assert_eq!(detected, [0, 1000]);
    assert_eq!(node.cursors.advance_count(), 1);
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
            | Method::Tx
            | Method::Submit => panic!("a sync sends no {} call", method.as_str()),
        }
    }

    async fn broadcast(&self, _blob: &str) -> Result<Value, XrpError> {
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
    let detected: HashSet<String> = sink
        .drain()
        .into_iter()
        .filter_map(|event| {
            if let WalletEvent::TxDetected(record) = event {
                Some(record.txid.value().to_owned())
            } else {
                None
            }
        })
        .collect();
    let missing: Vec<u64> =
        HISTORY_LEDGERS.filter(|ledger| !detected.contains(&format!("{ledger:064X}"))).collect();
    assert!(
        missing.is_empty(),
        "expected every transaction in the account's history to be detected, but the ones in \
         ledgers {missing:?} were skipped when a marker stored by one server was resumed on \
         another"
    );
}
