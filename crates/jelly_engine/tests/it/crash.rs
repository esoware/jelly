use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jelly_chains::AdapterFactory;
use jelly_core::{
    Amount, AssetId, ChainId, Clock as _, CoreError, EndpointOverride, PhraseLength, SystemClock,
    TxOutcome, TxRequest, WalletColor, WalletEvent,
    test_util::{MemoryPinStore, TxRequestBuilder},
};
use jelly_engine::{
    EngineDeps, PassphraseInput, TxQuery, WalletEngine,
    test_util::{self, BreakableClock},
};
use jelly_net::{Network, test_util::LoopbackHttp};
use jelly_vault::test_util::MemoryKeyStore;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{PASSWORD, next_detected, secret};

const RECIPIENT: &str = "rU893viamSnsfP3zjzM2KPxjqZjXSXK6VF";
const LEDGER: u64 = 90_000_000;
const RIPPLE_EPOCH_UNIX_SECS: i64 = 946_684_800;

/// A server that takes every payment, and closes no ledger.
async fn ledger_server(clock: Arc<BreakableClock>) -> LoopbackHttp {
    let has_crashed = AtomicBool::new(false);
    LoopbackHttp::start(move |request| {
        let call: Value = serde_json::from_str(&request.body).expect("a json request");
        let params = &call["params"][0];
        let now_unix_secs = SystemClock.now_secs().expect("the clock works");
        let result = match call["method"].as_str().expect("a method") {
            "server_info" => json!({"info":{"network_id":0}}),
            "server_state" => json!({"state":{"server_state":"full","validated_ledger":{
                "seq":LEDGER,"hash":"AB".repeat(32),"reserve_base":1_000_000,"reserve_inc":200_000,
                "close_time":now_unix_secs - RIPPLE_EPOCH_UNIX_SECS}}}),
            "account_info" => json!({"validated":true,"ledger_index":LEDGER,"account_data":{
                "Account":params["account"],"Balance":"10000000","Sequence":7,"OwnerCount":0,
                "Flags":0}}),
            "fee" => json!({"drops":{"minimum_fee":"10","open_ledger_fee":"10"}}),
            "account_tx" => json!({"account":params["account"],"validated":true,
                "ledger_index_min":params["ledger_index_min"],
                "ledger_index_max":params["ledger_index_max"],"transactions":[]}),
            "submit" => {
                // The database takes no row after the first one, as if the app were gone.
                if !has_crashed.swap(true, Ordering::SeqCst) {
                    clock.set_broken(true);
                }
                json!({"engine_result":"tesSUCCESS"})
            }
            _ => json!({"error":"txnNotFound","searched_all":false}),
        };
        ("200 OK", json!({"result":result}).to_string())
    })
    .await
    .expect("a loopback server")
}

async fn open(
    directory: &Path,
    clock: &Arc<BreakableClock>,
    keystore: &Arc<MemoryKeyStore>,
    server: &LoopbackHttp,
) -> WalletEngine {
    let table = jelly_chains::chains();
    let pins = Arc::new(MemoryPinStore::new());
    let network = Network::start(Arc::new(SystemClock), pins, None, table.entries())
        .expect("the network starts");
    let defaults = network.registry().defaults(ChainId::Xrp).expect("the shipped servers");
    let shipped = defaults.endpoints.iter().map(|entry| EndpointOverride {
        is_enabled: false,
        ..EndpointOverride::new(entry.url.clone())
    });
    let own = [EndpointOverride::new(server.url())];
    let rows: Vec<_> = shipped.chain(own).map(|row| (ChainId::Xrp, row)).collect();
    assert!(network.registry().load_overrides(rows).is_empty(), "a server was refused");
    let factory = AdapterFactory::new();
    factory.attach(network);
    let deps = EngineDeps {
        data_dir: directory.to_path_buf(),
        clock: Arc::<BreakableClock>::clone(clock),
        keystore: Arc::<MemoryKeyStore>::clone(keystore),
        builder: Arc::new(factory),
        table,
    };
    WalletEngine::start(test_util::config(), deps).await.expect("the engine starts").engine
}

#[tokio::test]
async fn bug_a_payment_sent_just_before_a_crash_is_listed_and_holds_its_coins() {
    let scratch = TempDir::new().unwrap();
    let clock = Arc::new(BreakableClock::default());
    let keystore = Arc::new(MemoryKeyStore::default());
    let server = ledger_server(Arc::clone(&clock)).await;
    let engine = open(scratch.path(), &clock, &keystore, &server).await;
    let password = || secret(PASSWORD);
    let (color, length) = (WalletColor::default(), PhraseLength::Twelve);
    let created = engine
        .create_seed_wallet("crashing", color, password(), length, PassphraseInput::None)
        .await
        .unwrap();
    let mut events = engine.subscribe();
    let from = engine.add_address(ChainId::Xrp, None, None).await.unwrap().id;
    while !matches!(events.recv().await.unwrap(), WalletEvent::BalanceChanged(_)) {}
    let xrp = AssetId::Native(ChainId::Xrp);
    let amount = Amount::from_base_units(2_000_000);
    let request = || -> TxRequest { TxRequestBuilder::new(from, RECIPIENT, xrp, amount).build() };
    let prepared = engine.prepare_tx(request()).await.unwrap();
    let txid = engine.submit_tx(prepared.id, password(), prepared.preview_digest).await.unwrap();
    engine.shutdown().await.unwrap();

    clock.set_broken(false);
    let engine = open(scratch.path(), &clock, &keystore, &server).await;
    assert!(engine.list_txs(TxQuery::default()).await.is_err(), "the wallet is still locked");
    let mut events = engine.subscribe();
    engine.unlock_wallet(created.wallet.id, password(), None).await.unwrap();
    next_detected(&mut events).await;
    let rows = engine.list_txs(TxQuery::default()).await.unwrap().rows;
    let [row] = rows.as_slice() else { panic!("expected one row, got {rows:?}") };
    assert_eq!((row.txid.as_str(), row.outcome), (txid.value(), TxOutcome::Unknown));
    assert_eq!((row.amount, row.height), (amount, None));
    assert_eq!(row.counterparty.as_deref(), Some(RECIPIENT));
    let held = engine.prepare_tx(request()).await;
    assert!(matches!(held, Err(CoreError::Chain(_))), "{held:?}");
    engine.shutdown().await.unwrap();
}
