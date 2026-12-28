use std::sync::Arc;

use jelly_chains::AdapterFactory;
use jelly_core::{
    AdapterBuilder, ChainId, Clock as _, CoreError, EndpointOverride, SystemClock, TxDirection,
    TxOutcome, test_util::MemoryPinStore,
};
use jelly_net::{Network, test_util::LoopbackHttp};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::common::{Desk, Listed};

const STRANGER: &str = "rU893viamSnsfP3zjzM2KPxjqZjXSXK6VF";
const FIRST_LEDGER: u64 = 90_000_000;
const RIPPLE_EPOCH_UNIX_SECS: i64 = 946_684_800;
const RECEIVED_DROPS: u64 = 10_000_000;
const SENT_DROPS: u64 = 2_000_000;

type OnSubmit = Box<dyn Fn() + Send>;

/// One account, whose balance and history follow from its transactions.
struct Ledger {
    index: u64,
    balance_drops: u64,
    sequence: u64,
    txs: Vec<Value>,
    on_submit: Option<OnSubmit>,
}

impl Ledger {
    fn new() -> Self {
        Self {
            index: FIRST_LEDGER,
            balance_drops: 0,
            sequence: FIRST_LEDGER + 1,
            txs: Vec::new(),
            on_submit: None,
        }
    }

    /// Closes a ledger that moves the account's balance to `balance_drops`.
    fn close(&mut self, hash: &str, from: &str, to: &str, amount_drops: u64, balance_drops: u64) {
        self.index += 1;
        let account = if from == STRANGER { to } else { from };
        self.txs.push(json!({"validated":true,"ledger_index":self.index,"hash":hash,
            "Account":from,"Destination":to,"Amount":amount_drops.to_string(),"Fee":"10",
            "date":SystemClock.now_secs().expect("the clock works") - RIPPLE_EPOCH_UNIX_SECS,
            "meta":{"TransactionResult":"tesSUCCESS","delivered_amount":amount_drops.to_string(),
                "AffectedNodes":[{"ModifiedNode":{"LedgerEntryType":"AccountRoot",
                    "FinalFields":{"Account":account,"Balance":balance_drops.to_string()},
                    "PreviousFields":{"Balance":self.balance_drops.to_string()}}}]}}));
        self.balance_drops = balance_drops;
    }

    fn answer(&self, method: &str, params: &Value) -> Value {
        let closed_at = SystemClock.now_secs().expect("the clock works") - RIPPLE_EPOCH_UNIX_SECS;
        match method {
            "server_info" => json!({"info":{"network_id":0}}),
            "server_state" => json!({"state":{"server_state":"full","validated_ledger":{
                "seq":self.index,"hash":"AB".repeat(32),"reserve_base":1_000_000,
                "reserve_inc":200_000,"close_time":closed_at}}}),
            "account_info" if params["account"] != STRANGER && self.balance_drops == 0 => {
                json!({"error":"actNotFound","status":"error"})
            }
            "account_info" => json!({"validated":true,"ledger_index":self.index,"account_data":{
                "Account":params["account"],"Balance":self.balance_drops.to_string(),
                "Sequence":self.sequence,"OwnerCount":0,"Flags":0}}),
            "fee" => json!({"drops":{"minimum_fee":"10","open_ledger_fee":"10"}}),
            "account_tx" => {
                let within = |row: &&Value| {
                    params["ledger_index_min"].as_u64() <= row["ledger_index"].as_u64()
                        && row["ledger_index"].as_u64() <= params["ledger_index_max"].as_u64()
                };
                let rows: Vec<&Value> = self.txs.iter().rev().filter(within).collect();
                json!({"account":params["account"],"validated":true,"transactions":rows,
                    "ledger_index_min":params["ledger_index_min"],
                    "ledger_index_max":params["ledger_index_max"]})
            }
            "submit" => {
                if let Some(react) = &self.on_submit {
                    react();
                }
                json!({"engine_result":"tesSUCCESS"})
            }
            "tx" => {
                let found = self.txs.iter().find(|row| row["hash"] == params["transaction"]);
                found
                    .cloned()
                    .unwrap_or_else(|| json!({"error":"txnNotFound","searched_all":false}))
            }
            _ => json!({"error":"unknownCmd"}),
        }
    }
}

async fn serve(ledger: &Arc<Mutex<Ledger>>) -> LoopbackHttp {
    let ledger = Arc::clone(ledger);
    LoopbackHttp::start(move |request| {
        let call: Value = serde_json::from_str(&request.body).expect("a json request");
        let method = call["method"].as_str().expect("a method");
        let result = ledger.lock().answer(method, &call["params"][0]);
        ("200 OK", json!({"result":result}).to_string())
    })
    .await
    .expect("a loopback server")
}

/// The app's own, with this server in place of the shipped ones.
fn factory(server: &LoopbackHttp) -> Arc<dyn AdapterBuilder> {
    let pins = Arc::new(MemoryPinStore::new());
    let network =
        Network::start(Arc::new(SystemClock), pins, None, jelly_chains::chains().entries())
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
    Arc::new(factory)
}

#[tokio::test]
async fn an_xrp_payment_sent_just_before_a_crash_is_followed_until_it_is_validated() {
    let ledger = Arc::new(Mutex::new(Ledger::new()));
    let server = serve(&ledger).await;
    let desk = Desk::new(ChainId::Xrp, factory(&server)).await;
    let ours = desk.address.address.clone();
    desk.sync().await;
    assert_eq!((desk.activity().await, desk.balance().await), (Vec::new(), 0));

    let income = "CD".repeat(32);
    ledger.lock().close(&income, STRANGER, &ours, RECEIVED_DROPS, RECEIVED_DROPS);
    let received = || Listed {
        txid: income.clone(),
        direction: TxDirection::Incoming,
        outcome: TxOutcome::Success,
        amount: RECEIVED_DROPS.into(),
        fee: None,
        height: Some(FIRST_LEDGER + 1),
        counterparty: Some(String::from(STRANGER)),
    };
    desk.sync().await;
    assert_eq!(desk.activity().await, [received()]);
    assert_eq!(desk.balance().await, RECEIVED_DROPS.into());

    let clock = Arc::clone(&desk.clock);
    ledger.lock().on_submit = Some(Box::new(move || clock.set_broken(true)));
    let (txid, fee) = desk.send(STRANGER, SENT_DROPS.into()).await;
    ledger.lock().on_submit = None;
    let sent = |outcome, height| Listed {
        txid: txid.clone(),
        direction: TxDirection::Outgoing,
        outcome,
        amount: SENT_DROPS.into(),
        fee: Some(fee),
        height,
        counterparty: Some(String::from(STRANGER)),
    };
    let desk = desk.reopened().await;
    desk.sync().await;
    assert_eq!(desk.activity().await, [received(), sent(TxOutcome::Unknown, None)]);
    assert_eq!(desk.balance().await, RECEIVED_DROPS.into(), "no ledger has the payment yet");
    let second = desk.engine.prepare_tx(desk.request(STRANGER, SENT_DROPS.into())).await;
    assert!(matches!(second, Err(CoreError::Chain(_))), "{second:?}");

    let left = RECEIVED_DROPS - SENT_DROPS - 10;
    ledger.lock().close(&txid, &ours, STRANGER, SENT_DROPS, left);
    desk.sync().await;
    let sent = sent(TxOutcome::Success, Some(FIRST_LEDGER + 2));
    assert_eq!(desk.activity().await, [received(), sent]);
    assert_eq!(desk.balance().await, left.into());
    desk.engine.prepare_tx(desk.request(STRANGER, SENT_DROPS.into())).await.unwrap();
    desk.engine.shutdown().await.unwrap();
}
