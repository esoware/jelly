use std::collections::{BTreeMap, BTreeSet};
use std::iter::once;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::consensus::encode::deserialize_hex;
use bitcoin::{OutPoint, ScriptBuf, Transaction};
use jelly_core::{
    AdapterBuilder, AdapterSet, BuildRequest, ChainAdapter, ChainId, ChainOutcome, Clock,
    ScriptKind, SystemClock, Transport, TxDirection, TxOutcome,
};
use jelly_electrum::{
    Method,
    test_util::{ANYTHING_ELSE, Answer, script_hash},
};
use jelly_net::{Endpoint, NetRuntime, PacerPolicy};
use jelly_utxo::{
    UtxoAdapter, UtxoParams,
    test_util::{FakeChain, test_key, tx_paying, tx_spending},
};
use parking_lot::Mutex;
use tokio::select;
use tokio::time::sleep;

use crate::common::{Desk, Listed, password};

/// The server has only block zero to prove its network with.
const PARAMS: UtxoParams = UtxoParams { checkpoint: None, ..jelly_bitcoin::PARAMS };
const FIRST_TIP: u32 = 800_000;
const RECEIVED_SAT: u64 = 500_000;
const SENT_SAT: u64 = 100_000;

/// What it lists follows from the transactions it holds. It takes a payment without ever answering.
#[derive(Debug)]
struct Server {
    chain: FakeChain,
    ledger: Mutex<Ledger>,
}

#[derive(Debug)]
struct Ledger {
    tip: u32,
    /// Each with its block.
    txs: Vec<(Transaction, Option<u32>)>,
}

type Rows<'a> = BTreeMap<&'a ScriptBuf, Vec<String>>;

fn lists(rows: Rows<'_>) -> Answer {
    let by_script = rows
        .into_iter()
        .map(|(script, rows)| (script_hash(script), format!("[{}]", rows.join(","))));
    let empty = (String::from(ANYTHING_ELSE), String::from("[]"));
    Answer::Keyed(by_script.chain([empty]).collect())
}

impl Server {
    fn new() -> Arc<Self> {
        let ledger = Ledger { tip: FIRST_TIP, txs: Vec::new() };
        let server = Arc::new(Self { chain: FakeChain::new(), ledger: Mutex::new(ledger) });
        let floor =
            r#"{"mempoolminfee":0.00001,"minrelaytxfee":0.00001,"incrementalrelayfee":0.00001}"#;
        server.chain.server.always(Method::MempoolInfo, Answer::Result(String::from(floor)));
        server.chain.server.always(Method::EstimateFee, Answer::Result(String::from("0.00005")));
        server.chain.server.always(Method::Broadcast, Answer::Silence);
        server.publish();
        server
    }

    fn list(&self, txs: impl IntoIterator<Item = Transaction>) {
        self.ledger.lock().txs.extend(txs.into_iter().map(|tx| (tx, None)));
        self.publish();
    }

    /// One block with everything that waits.
    fn mine(&self) {
        {
            let mut ledger = self.ledger.lock();
            ledger.tip += 1;
            let height = ledger.tip;
            for (_, mined_at) in &mut ledger.txs {
                mined_at.get_or_insert(height);
            }
        }
        self.publish();
    }

    async fn offered(&self) -> Transaction {
        loop {
            if let Some(call) = self.chain.server.calls_to(Method::Broadcast).first() {
                let [raw]: [String; 1] = serde_json::from_str(&call.params).expect("one parameter");
                return deserialize_hex(&raw).expect("a transaction");
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn publish(&self) {
        let ledger = self.ledger.lock();
        let mut paid: BTreeMap<OutPoint, (&ScriptBuf, u64, u32)> = BTreeMap::new();
        for (tx, height) in &ledger.txs {
            let txid = tx.compute_txid();
            for (vout, output) in (0..).zip(&tx.output) {
                let coin = (&output.script_pubkey, output.value.to_sat(), height.unwrap_or(0));
                paid.insert(OutPoint { txid, vout }, coin);
            }
        }
        let mut histories = Rows::new();
        for (tx, height) in &ledger.txs {
            let spent = tx.input.iter().filter_map(|input| paid.get(&input.previous_output));
            let touched: BTreeSet<&ScriptBuf> = spent
                .map(|(script, ..)| *script)
                .chain(tx.output.iter().map(|output| &output.script_pubkey))
                .collect();
            let (txid, height) = (tx.compute_txid(), height.unwrap_or(0));
            for script in touched {
                let row = format!(r#"{{"tx_hash":"{txid}","height":{height}}}"#);
                histories.entry(script).or_default().push(row);
            }
        }
        let mut unspents = Rows::new();
        let inputs = ledger.txs.iter().flat_map(|(tx, _)| &tx.input);
        let spent: BTreeSet<OutPoint> = inputs.map(|input| input.previous_output).collect();
        for (OutPoint { txid, vout }, (script, sats, height)) in
            paid.iter().filter(|(outpoint, _)| !spent.contains(outpoint))
        {
            let row = format!(
                r#"{{"tx_hash":"{txid}","tx_pos":{vout},"value":{sats},"height":{height}}}"#
            );
            unspents.entry(script).or_default().push(row);
        }
        let known: Vec<Transaction> = ledger.txs.iter().map(|(tx, _)| tx.clone()).collect();
        let now_secs = SystemClock.now_secs().expect("the clock works");
        let now_secs = u32::try_from(now_secs).expect("a block's time");
        self.chain.server.always(Method::GetHistory, lists(histories));
        self.chain.server.always(Method::ListUnspent, lists(unspents));
        self.chain.transactions(&known);
        self.chain.tip(ledger.tip, now_secs);
        self.chain.header(now_secs);
    }
}

#[async_trait]
impl AdapterBuilder for Server {
    async fn build(&self, request: &BuildRequest) -> AdapterSet {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let runtime = NetRuntime::with_pacing(Arc::clone(&clock), PacerPolicy::UNTHROTTLED);
        let transport = Transport::ElectrumSsl;
        let url = "ssl://electrum.invalid:50002";
        let endpoint = Endpoint::parse(ChainId::Bitcoin, transport, url).expect("it parses");
        self.chain.server.serves_bitcoin();
        let connector = Arc::new(self.chain.server.connector(PARAMS.electrum_chain()));
        let pool = runtime.pool(ChainId::Bitcoin, transport, connector, vec![endpoint]);
        let cursors = Arc::clone(&request.cursors);
        let adapter = UtxoAdapter::new(&PARAMS, Arc::new(pool), cursors, clock, None)
            .expect("the pool is Bitcoin's");
        let adapter: Arc<dyn ChainAdapter> = Arc::new(adapter);
        once((ChainId::Bitcoin, ChainOutcome::Built(adapter))).collect()
    }
}

#[tokio::test]
async fn a_bitcoin_payment_sent_just_before_a_crash_is_followed_until_it_is_mined() {
    let server = Server::new();
    let desk = Desk::new(ChainId::Bitcoin, Arc::<Server>::clone(&server)).await;
    desk.sync().await;
    assert_eq!((desk.activity().await, desk.balance().await), (Vec::new(), 0));

    let stranger = test_key(&PARAMS, ScriptKind::P2wpkh, 2);
    let ours = PARAMS.script_pubkey(&desk.address.address).unwrap();
    let parent = tx_paying(&[(stranger.script_pubkey(), RECEIVED_SAT + 1_000)]);
    let income = tx_spending(&parent, 0, &[(ours, RECEIVED_SAT)]);
    server.list([parent]);
    server.mine();
    server.list([income.clone()]);
    let received = |height: Option<u32>| Listed {
        txid: income.compute_txid().to_string(),
        direction: TxDirection::Incoming,
        outcome: TxOutcome::Success,
        amount: RECEIVED_SAT.into(),
        fee: None,
        height: height.map(u64::from),
        counterparty: Some(stranger.address().to_owned()),
    };
    desk.sync().await;
    assert_eq!(desk.activity().await, [received(None)]);
    server.mine();
    desk.sync().await;
    let received_at = Some(FIRST_TIP + 2);
    assert_eq!(desk.activity().await, [received(received_at)]);
    assert_eq!(desk.balance().await, RECEIVED_SAT.into());

    let request = desk.request(stranger.address(), SENT_SAT.into());
    let prepared = desk.engine.prepare_tx(request).await.unwrap();
    let fee = prepared.preview.fee.base_units();
    let payment = select! {
        sent = desk.engine.submit_tx(prepared.id, password()) => panic!("no answer: {sent:?}"),
        payment = server.offered() => payment,
    };
    let sent = |outcome, height: Option<u32>| Listed {
        txid: payment.compute_txid().to_string(),
        direction: TxDirection::Outgoing,
        outcome,
        amount: SENT_SAT.into(),
        fee: Some(fee),
        height: height.map(u64::from),
        counterparty: Some(stranger.address().to_owned()),
    };
    let desk = desk.reopened().await;
    desk.sync().await;
    assert_eq!(desk.activity().await, [received(received_at), sent(TxOutcome::Unknown, None)]);
    assert_eq!(desk.balance().await, RECEIVED_SAT.into(), "no server lists the payment yet");

    server.list([payment.clone()]);
    desk.sync().await;
    let left = u128::from(RECEIVED_SAT - SENT_SAT) - fee;
    assert_eq!(desk.activity().await, [received(received_at), sent(TxOutcome::Success, None)]);
    assert_eq!(desk.balance().await, left);
    server.mine();
    desk.sync().await;
    let sent = sent(TxOutcome::Success, Some(FIRST_TIP + 3));
    assert_eq!(desk.activity().await, [received(received_at), sent]);
    assert_eq!(desk.balance().await, left);
    desk.engine.shutdown().await.unwrap();
}

/// 0.5.0 stored only the payment's row, neither its bytes nor the coin that it spends.
#[tokio::test]
async fn a_bitcoin_payment_from_0_5_0_is_followed_until_it_is_mined() {
    let payment = include_str!("../stored/0.5.0/bitcoin_payment.hex").trim();
    let payment: Transaction = deserialize_hex(payment).unwrap();
    let [paid, change] = payment.output.as_slice() else { panic!("a payment and its change") };
    let stranger = test_key(&PARAMS, ScriptKind::P2wpkh, 2);
    assert_eq!(paid.script_pubkey, stranger.script_pubkey());
    let parent = tx_paying(&[(stranger.script_pubkey(), RECEIVED_SAT + 1_000)]);
    let income = tx_spending(&parent, 0, &[(change.script_pubkey.clone(), RECEIVED_SAT)]);
    let left = change.value.to_sat();
    let received = || Listed {
        txid: income.compute_txid().to_string(),
        direction: TxDirection::Incoming,
        outcome: TxOutcome::Success,
        amount: RECEIVED_SAT.into(),
        fee: None,
        height: Some(u64::from(FIRST_TIP) + 2),
        counterparty: Some(stranger.address().to_owned()),
    };
    let sent = |outcome, height: Option<u32>| Listed {
        txid: payment.compute_txid().to_string(),
        direction: TxDirection::Outgoing,
        outcome,
        amount: SENT_SAT.into(),
        fee: Some((RECEIVED_SAT - SENT_SAT - left).into()),
        height: height.map(u64::from),
        counterparty: Some(stranger.address().to_owned()),
    };

    let server = Server::new();
    server.list([parent]);
    server.mine();
    server.list([income.clone()]);
    server.mine();
    let desk = Desk::upgraded(ChainId::Bitcoin, Arc::<Server>::clone(&server)).await;
    desk.sync().await;
    assert_eq!(desk.activity().await, [received(), sent(TxOutcome::Unknown, None)]);
    assert_eq!(desk.balance().await, RECEIVED_SAT.into(), "no server lists the payment yet");

    server.list([payment.clone()]);
    desk.sync().await;
    assert_eq!(desk.activity().await, [received(), sent(TxOutcome::Success, None)]);
    assert_eq!(desk.balance().await, left.into());
    server.mine();
    desk.sync().await;
    let mined = sent(TxOutcome::Success, Some(FIRST_TIP + 3));
    assert_eq!(desk.activity().await, [received(), mined]);
    assert_eq!(desk.balance().await, left.into());
    desk.engine.shutdown().await.unwrap();
}
