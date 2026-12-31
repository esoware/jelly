//! The in-memory Electrum server speaks the real wire protocol, so framing, batching,
//! failover, and the chain guard run as they would over a socket.

use std::collections::BTreeMap;
use std::iter::{once, repeat_with};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::absolute::LockTime;
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::transaction::Version;
use bitcoin::{OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, ChainSpec, ChainSyncProgress, Clock,
    CursorStore, Deadline, EndpointLabel, FeeQuote, FeeRate, FeeSelection, ScriptKind, Transport,
    TxRecord, TxRequest, UnsignedTx, WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
    },
};
use jelly_electrum::{
    ElectrumClient, Method,
    test_util::{Answer, FakeConnector, bitcoin_genesis_header},
};
use jelly_net::{Connect, Endpoint, Identity, NetError, NetRuntime, PacerPolicy, Pool};
use jelly_utxo::{
    FeeApi, RecommendedFees, UtxoAdapter, UtxoError, UtxoParams,
    test_util::{
        BLOCK_UNIX_SECONDS, DecodedPayload, FakeChain, ListedUnspent, MINED_AT, TIP, TestKey,
        decode_payload, signed_by, test_key, tx_paying, tx_spending, units,
    },
};
use parking_lot::Mutex;
use serde_json::Value;

pub(crate) const RECIPIENT_VOUT: u32 = 0;
pub(crate) const CHANGE_VOUT: u32 = 1;

/// Not adjacent to [`MINED_AT`], because the fake answers every height with the same
/// header and the client refuses two adjacent headers that don't chain.
pub(crate) const MINED_LATER: u32 = 799_950;

const LITECOIN_BLOCK_ZERO_HEADER: &str = "010000000000000000000000000000000000000000000000000000000000000000000000d9ced4ed1130f7b7faad9be25323ffafa33232a17c3edf6cfd97bee6bafbdd97b9aa8e4ef0ff0f1ecd513f7c";

const HEADERS: &str = include_str!("../../vectors/headers.json");

/// One base unit per vbyte, at or above both compiled floors.
const FLOOR: &str =
    r#"{"mempoolminfee":0.00001,"minrelaytxfee":0.00001,"incrementalrelayfee":0.00001}"#;
/// Five base units per vbyte, above Bitcoin's wallet floor and below Litecoin's.
const ESTIMATE: &str = "0.00005000";

pub(crate) const BITCOIN: UtxoParams = jelly_bitcoin::PARAMS;
pub(crate) const LITECOIN: UtxoParams = jelly_litecoin::PARAMS;
pub(crate) const BITCOIN_CASH: UtxoParams = jelly_bitcoin_cash::PARAMS;
pub(crate) const DOGECOIN: UtxoParams = jelly_dogecoin::PARAMS;

pub(crate) const TABLES: [UtxoParams; 4] = [BITCOIN, LITECOIN, BITCOIN_CASH, DOGECOIN];

/// Dogecoin's floors are three orders of magnitude higher, so `tests/it/dogecoin.rs`
/// runs these flows at its own scale.
pub(crate) const CHAINS: [UtxoParams; 3] = [BITCOIN, LITECOIN, BITCOIN_CASH];

pub(crate) const AUCTIONED: [UtxoParams; 2] = [BITCOIN, LITECOIN];

pub(crate) fn quoted(text: &str) -> String {
    format!("\"{text}\"")
}

pub(crate) fn address_vectors(params: &UtxoParams) -> Value {
    let (_, text) = [
        (ChainId::Bitcoin, include_str!("../../vectors/bitcoin/addresses.json")),
        (ChainId::Litecoin, include_str!("../../vectors/litecoin/addresses.json")),
        (ChainId::BitcoinCash, include_str!("../../vectors/bitcoin_cash/addresses.json")),
        (ChainId::Dogecoin, include_str!("../../vectors/dogecoin/addresses.json")),
    ]
    .into_iter()
    .find(|&(chain, _)| chain == params.chain)
    .expect("every table has address vectors");
    serde_json::from_str(text).expect("the address vectors parse")
}

pub(crate) fn fee_rate_vectors(params: &UtxoParams) -> Value {
    let text = if params.chain == ChainId::Litecoin {
        include_str!("../../vectors/litecoin/fee_rates.json")
    } else {
        include_str!("../../vectors/bitcoin/fee_rates.json")
    };
    serde_json::from_str(text).expect("the fee rate vectors parse")
}

pub(crate) fn kind_of(params: &UtxoParams) -> ScriptKind {
    if params.script_kinds.contains(&ScriptKind::P2wpkh) {
        ScriptKind::P2wpkh
    } else {
        ScriptKind::P2pkh
    }
}

pub(crate) fn header_vector(name: &str) -> String {
    let file: Value = serde_json::from_str(HEADERS).expect("the header vectors parse");
    text(&file, name)
}

pub(crate) fn rows(value: &Value, pointer: &str) -> Vec<Value> {
    value.pointer(pointer).and_then(Value::as_array).cloned().unwrap_or_else(|| panic!("{pointer}"))
}

pub(crate) fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_else(|| panic!("{key} is not text")).to_owned()
}

pub(crate) fn number(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or_else(|| panic!("{key} is not a number"))
}

pub(crate) fn spec(params: &UtxoParams) -> &'static ChainSpec {
    [&jelly_bitcoin::SPEC, &jelly_litecoin::SPEC, &jelly_bitcoin_cash::SPEC, &jelly_dogecoin::SPEC]
        .into_iter()
        .find(|spec| spec.chain == params.chain)
        .expect("every table has a spec")
}

pub(crate) fn genesis_header(params: &UtxoParams) -> String {
    if params.chain == ChainId::Litecoin {
        LITECOIN_BLOCK_ZERO_HEADER.to_owned()
    } else if params.chain == ChainId::Dogecoin {
        header_vector("dogecoin0")
    } else {
        bitcoin_genesis_header()
    }
}

pub(crate) fn checkpoint_header(params: &UtxoParams) -> Option<String> {
    params.checkpoint?;
    let name = if params.chain == ChainId::BitcoinCash {
        "bitcoinCash840000"
    } else if params.chain == ChainId::Litecoin {
        "litecoin2520000"
    } else {
        "bitcoin975000"
    };
    Some(header_vector(name))
}

pub(crate) fn watched(params: &UtxoParams, id: i64, address: &str) -> WatchedAddress {
    WatchedAddressBuilder::new(id, params.chain, address).build()
}

pub(crate) fn drain(params: &UtxoParams, to: &str, fee: FeeSelection) -> TxRequest {
    TxRequestBuilder::new(7, to, AssetId::Native(params.chain), Amount::ZERO)
        .send_max()
        .fee(fee)
        .build()
}

/// A rate and its decimal rendering are exact inverses, so this is the rate that gets
/// planned.
pub(crate) fn at(rate: FeeRate) -> FeeSelection {
    FeeSelection::Rate { rate: rate.format_sat_per_vb() }
}

pub(crate) fn payload(tx: &UnsignedTx) -> DecodedPayload {
    decode_payload(tx)
}

pub(crate) fn quoted_rate(quote: &FeeQuote) -> FeeRate {
    let Some(FeeSelection::Rate { rate: ref sat_per_vb }) = quote.custom else {
        panic!("{:?} is not a utxo fee", quote.custom);
    };
    FeeRate::parse_sat_per_vb(sat_per_vb).expect("a quoted rate parses")
}

pub(crate) const fn every_level_at(rate: FeeRate, minimum: Option<FeeRate>) -> RecommendedFees {
    RecommendedFees { hour: rate, half_hour: rate, fastest: rate, minimum }
}

pub(crate) fn coinbase_paying(
    script_pubkey: ScriptBuf,
    value: u64,
    version: Version,
) -> Transaction {
    Transaction {
        version,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::from(vec![0x03, 0x01, 0x02, 0x03]),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut { value: bitcoin::Amount::from_sat(value), script_pubkey }],
    }
}

#[derive(Debug)]
pub(crate) struct FakeFeeApi {
    answer: Mutex<Option<RecommendedFees>>,
    calls: AtomicU64,
}

impl FakeFeeApi {
    pub(crate) const fn answering(answer: RecommendedFees) -> Self {
        Self { answer: Mutex::new(Some(answer)), calls: AtomicU64::new(0) }
    }

    pub(crate) const fn silent() -> Self {
        Self { answer: Mutex::new(None), calls: AtomicU64::new(0) }
    }

    pub(crate) fn set_answer(&self, answer: Option<RecommendedFees>) {
        *self.answer.lock() = answer;
    }

    pub(crate) fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl FeeApi for FakeFeeApi {
    async fn recommended(&self) -> Result<RecommendedFees, UtxoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answer.lock().ok_or_else(|| {
            UtxoError::Net(NetError::Status {
                endpoint: EndpointLabel::new("https", "fees.invalid", None),
                status: 503,
            })
        })
    }
}

#[derive(Debug)]
pub(crate) struct Setup {
    pub(crate) params: UtxoParams,
    pub(crate) fees: Option<Arc<dyn FeeApi>>,
    pub(crate) genesis_hex: String,
    pub(crate) checkpoint_hex: Option<String>,
    pub(crate) connector: Option<Arc<dyn Connect<ElectrumClient>>>,
    /// Besides the first one, in the pool's order.
    pub(crate) other_servers: usize,
}

/// Each endpoint's port says which fake serves it.
#[derive(Debug)]
struct EachServer(Vec<FakeConnector>);

impl EachServer {
    fn at(&self, endpoint: &Endpoint) -> &FakeConnector {
        let mut servers = (0..).zip(&self.0);
        let found = servers.find(|(index, _)| endpoint.url() == server_url(*index));
        found.expect("every endpoint has a server").1
    }
}

#[async_trait]
impl Connect<ElectrumClient> for EachServer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<ElectrumClient>, NetError> {
        self.at(endpoint).connect(endpoint).await
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        connection: &ElectrumClient,
    ) -> Result<Identity, NetError> {
        self.at(endpoint).identify(endpoint, connection).await
    }
}

fn server_url(index: u16) -> String {
    format!("ssl://electrum.invalid:{}", 50_002 + index)
}

impl Setup {
    pub(crate) fn on(params: &UtxoParams) -> Self {
        Self {
            params: *params,
            fees: None,
            genesis_hex: genesis_header(params),
            checkpoint_hex: checkpoint_header(params),
            connector: None,
            other_servers: 0,
        }
    }

    pub(crate) fn with_fees(params: &UtxoParams, api: Arc<FakeFeeApi>) -> Self {
        let fees: Arc<dyn FeeApi> = api;
        Self { fees: Some(fees), ..Self::on(params) }
    }
}

#[derive(Debug)]
pub(crate) struct Harness {
    pub(crate) params: UtxoParams,
    pub(crate) adapter: UtxoAdapter,
    pub(crate) chain: FakeChain,
    pub(crate) others: Vec<FakeChain>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) events: FakeEventSink,
}

impl Harness {
    pub(crate) fn new(setup: Setup) -> Self {
        Self::over(setup, Arc::new(MemoryCursorStore::new()))
    }

    pub(crate) fn over(setup: Setup, cursors: Arc<MemoryCursorStore>) -> Self {
        Self::with_store(setup, Arc::<MemoryCursorStore>::clone(&cursors), cursors)
    }

    pub(crate) fn with_store(
        setup: Setup,
        cursors: Arc<MemoryCursorStore>,
        store: Arc<dyn CursorStore>,
    ) -> Self {
        let params = setup.params;
        let clock = Arc::new(FakeClock::new((u64::from(BLOCK_UNIX_SECONDS) + 600) * 1_000));
        let as_clock: Arc<dyn Clock> = Arc::<FakeClock>::clone(&clock);
        let chains: Vec<FakeChain> =
            repeat_with(FakeChain::new).take(setup.other_servers + 1).collect();
        // The identity probe asks for height zero and the checkpoint in one batch before
        // anything else, so their headers queue ahead of the standing header a pass reads.
        let proof: Vec<String> = [Some(&setup.genesis_hex), setup.checkpoint_hex.as_ref()]
            .into_iter()
            .flatten()
            .map(|hex| quoted(hex))
            .collect();
        for chain in &chains {
            chain.server.on(Method::BlockHeader, Answer::Each(proof.clone()));
            // Standing answers, because a failed call would put the endpoint in a cooldown
            // the frozen clock never leaves.
            chain.server.always(Method::MempoolInfo, Answer::Result(FLOOR.to_owned()));
            chain.server.always(Method::EstimateFee, Answer::Result(ESTIMATE.to_owned()));
        }

        let connector = setup.connector.unwrap_or_else(|| {
            let served = |chain: &FakeChain| chain.server.connector(params.electrum_chain());
            Arc::new(EachServer(chains.iter().map(served).collect()))
        });
        let runtime = NetRuntime::with_pacing(Arc::clone(&as_clock), PacerPolicy::UNTHROTTLED);
        let endpoints = (0..)
            .zip(&chains)
            .map(|(index, _)| {
                Endpoint::parse(params.chain, Transport::ElectrumSsl, &server_url(index))
                    .expect("the fake endpoint parses")
            })
            .collect();
        let pool: Arc<Pool<ElectrumClient>> =
            Arc::new(runtime.pool(params.chain, Transport::ElectrumSsl, connector, endpoints));
        let mut chains = chains.into_iter();

        Self {
            params,
            adapter: UtxoAdapter::new(&params, pool, store, as_clock, setup.fees)
                .expect("the pool serves the table's chain"),
            chain: chains.next().expect("there is always a first"),
            others: chains.collect(),
            cursors,
            clock,
            events: FakeEventSink::new(),
        }
    }

    /// In the pool's order.
    pub(crate) fn servers(&self) -> impl Iterator<Item = &FakeChain> {
        once(&self.chain).chain(&self.others)
    }

    pub(crate) fn deadline(&self) -> Deadline {
        self.clock.deadline_in(Duration::from_secs(60))
    }

    pub(crate) async fn watch(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        self.adapter.set_watch_set(addresses).await
    }

    pub(crate) async fn sync(&self) -> Result<ChainSyncProgress, ChainError> {
        self.adapter.sync(self.deadline(), &self.events).await
    }

    pub(crate) fn drain(&self) -> Vec<WalletEvent> {
        self.events.drain()
    }

    /// Drains the events.
    pub(crate) fn records(&self) -> Vec<TxRecord> {
        self.events.records()
    }

    pub(crate) fn request(&self, to: &str, amount: u64, sat_per_vb: &str) -> TxRequest {
        TxRequestBuilder::new(7, to, AssetId::Native(self.params.chain), units(amount))
            .fee(FeeSelection::Rate { rate: sat_per_vb.to_owned() })
            .build()
    }

    pub(crate) fn key(&self, kind: ScriptKind, seed: u8) -> TestKey {
        test_key(&self.params, kind, seed)
    }

    pub(crate) fn serve(&self, method: Method, json: &str) {
        self.chain.server.always(method, Answer::Result(json.to_owned()));
    }

    /// Sorted by txid, the order a pass requests them in.
    pub(crate) fn queue_transactions(&self, txs: &[Transaction]) {
        let mut sorted = txs.to_vec();
        sorted.sort_by_key(Transaction::compute_txid);
        self.chain.queue_transactions(&sorted);
    }

    pub(crate) fn calls(&self, method: Method) -> usize {
        self.chain.server.calls_to(method).len()
    }

    pub(crate) fn forget_calls(&self) {
        self.chain.server.forget_calls();
    }
}

#[derive(Debug)]
pub(crate) struct Wallet {
    pub(crate) params: UtxoParams,
    pub(crate) ours: TestKey,
    pub(crate) theirs: TestKey,
    pub(crate) funding: Transaction,
    pub(crate) payment: Transaction,
    pub(crate) values: Vec<u64>,
}

impl Wallet {
    pub(crate) fn new(params: &UtxoParams, kind: ScriptKind, values: &[u64]) -> Self {
        let ours = test_key(params, kind, 1);
        let theirs = test_key(params, kind_of(params), 2);
        let total: u64 = values.iter().sum();
        let funding = tx_paying(&[(theirs.script_pubkey(), total + 10_000)]);
        let outputs: Vec<(ScriptBuf, u64)> =
            values.iter().map(|value| (ours.script_pubkey(), *value)).collect();
        let payment = tx_spending(&funding, 0, &outputs);
        Self { params: *params, ours, theirs, funding, payment, values: values.to_vec() }
    }

    pub(crate) fn address(&self) -> WatchedAddress {
        watched(&self.params, 7, self.ours.address())
    }

    /// Signed by the wallet's key, which `funding` has to pay at `vout`.
    pub(crate) fn spending(
        &self,
        funding: &Transaction,
        vout: u32,
        outputs: &[(ScriptBuf, u64)],
    ) -> Transaction {
        let unsigned = tx_spending(funding, vout, outputs);
        signed_by(&self.params, &[&self.ours], &[funding], unsigned)
    }

    pub(crate) fn total(&self) -> u64 {
        self.values.iter().sum()
    }

    pub(crate) fn ledger(&self) -> Ledger {
        let mut ledger = Ledger::new().known(&self.funding).confirmed(&self.payment, MINED_AT);
        for (vout, value) in (0..).zip(&self.values) {
            ledger = ledger.unspent(&self.payment, vout, *value, MINED_AT);
        }
        ledger
    }
}

#[derive(Debug, Default)]
pub(crate) struct Ledger {
    known: Vec<Transaction>,
    history: Vec<(Txid, i32)>,
    unspent: Vec<ListedUnspent>,
}

impl Ledger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn known(mut self, tx: &Transaction) -> Self {
        self.known.push(tx.clone());
        self
    }

    #[must_use]
    pub(crate) fn confirmed(mut self, tx: &Transaction, height: u32) -> Self {
        self.history.push((tx.compute_txid(), history_height(height)));
        self.known.push(tx.clone());
        self
    }

    #[must_use]
    pub(crate) fn unfetchable(mut self, tx: &Transaction, height: u32) -> Self {
        self.history.push((tx.compute_txid(), history_height(height)));
        self
    }

    /// Electrum's height 0 is a mempool entry whose inputs are all confirmed.
    #[must_use]
    pub(crate) fn mempool(mut self, tx: &Transaction) -> Self {
        self.history.push((tx.compute_txid(), 0));
        self.known.push(tx.clone());
        self
    }

    #[must_use]
    pub(crate) fn unspent(mut self, tx: &Transaction, vout: u32, value: u64, height: u32) -> Self {
        self.unspent.push((tx.compute_txid(), vout, value, height));
        self
    }

    #[must_use]
    pub(crate) fn unconfirmed(self, tx: &Transaction, vout: u32, value: u64) -> Self {
        self.unspent(tx, vout, value, 0)
    }

    pub(crate) fn serve(&self, harness: &Harness) {
        self.serve_on(&harness.chain);
    }

    pub(crate) fn serve_on(&self, chain: &FakeChain) {
        chain.tip(TIP, BLOCK_UNIX_SECONDS);
        chain.header(BLOCK_UNIX_SECONDS);
        chain.history(&self.history);
        chain.unspent(&self.unspent);
        chain.transactions(&self.known);
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ScriptLedger {
    known: Vec<Transaction>,
    histories: BTreeMap<ScriptBuf, Vec<(Txid, i32)>>,
    unspents: BTreeMap<ScriptBuf, Vec<ListedUnspent>>,
}

impl ScriptLedger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn known(mut self, tx: &Transaction) -> Self {
        self.known.push(tx.clone());
        self
    }

    #[must_use]
    pub(crate) fn confirmed(mut self, tx: &Transaction, height: u32, keys: &[&TestKey]) -> Self {
        for key in keys {
            self.histories
                .entry(key.script_pubkey())
                .or_default()
                .push((tx.compute_txid(), history_height(height)));
        }
        self.known.push(tx.clone());
        self
    }

    /// Electrum's height 0, as in [`Ledger::mempool`].
    #[must_use]
    pub(crate) fn pending(self, tx: &Transaction, keys: &[&TestKey]) -> Self {
        self.confirmed(tx, 0, keys)
    }

    #[must_use]
    pub(crate) fn unspent(mut self, tx: &Transaction, vout: u32, height: u32) -> Self {
        let txout = &tx.output[vout as usize];
        self.unspents.entry(txout.script_pubkey.clone()).or_default().push((
            tx.compute_txid(),
            vout,
            txout.value.to_sat(),
            height,
        ));
        self
    }

    /// Without it a client has to ask for every history again. Goes with [`Self::serve`].
    pub(crate) fn announce(&self, harness: &Harness, keys: &[&TestKey]) {
        harness.chain.statuses(&self.histories_of(keys));
    }

    fn histories_of(&self, keys: &[&TestKey]) -> Vec<(ScriptBuf, Vec<(Txid, i32)>)> {
        keys.iter()
            .map(|key| {
                let script = key.script_pubkey();
                let entries = self.histories.get(&script).cloned().unwrap_or_default();
                (script, entries)
            })
            .collect()
    }

    pub(crate) fn serve(&self, harness: &Harness, keys: &[&TestKey]) {
        harness.chain.tip(TIP, BLOCK_UNIX_SECONDS);
        harness.chain.header(BLOCK_UNIX_SECONDS);
        let unspents: Vec<(ScriptBuf, Vec<ListedUnspent>)> = keys
            .iter()
            .map(|key| {
                let script = key.script_pubkey();
                let entries = self.unspents.get(&script).cloned().unwrap_or_default();
                (script, entries)
            })
            .collect();
        harness.chain.histories(&self.histories_of(keys));
        harness.chain.unspents(&unspents);
        harness.chain.transactions(&self.known);
    }
}

/// Answers `Method::GetTransaction` for `known`, but for the transactions in `instead` as given.
pub(crate) fn serve_transactions(
    chain: &FakeChain,
    known: &[&Transaction],
    instead: &[(&Transaction, &str)],
) {
    let mut answers: BTreeMap<String, String> = known
        .iter()
        .map(|tx| (tx.compute_txid().to_string(), quoted(&hex::encode(serialize(*tx)))))
        .collect();
    let replaced = instead.iter();
    answers.extend(replaced.map(|(tx, json)| (tx.compute_txid().to_string(), (*json).to_owned())));
    chain.server.always(Method::GetTransaction, Answer::Keyed(answers));
}

pub(crate) async fn synced(setup: Setup, kind: ScriptKind, values: &[u64]) -> (Harness, Wallet) {
    let params = setup.params;
    let harness = Harness::new(setup);
    let wallet = Wallet::new(&params, kind, values);
    wallet.ledger().serve(&harness);
    harness.watch(&[wallet.address()]).await.expect("the wallet's address is watchable");
    harness.sync().await.expect("the first pass succeeds");
    harness.drain();
    (harness, wallet)
}

pub(crate) fn decode(raw: &[u8]) -> Transaction {
    deserialize(raw).expect("a signed transaction decodes")
}

fn history_height(height: u32) -> i32 {
    i32::try_from(height).expect("a block height fits in an i32")
}
