use std::collections::{HashMap, VecDeque};
use std::fs;
use std::iter::repeat_n;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use alloy::hex;
use alloy::primitives::{U256, keccak256};
use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainEntry, ChainError, ChainId, ChainSyncProgress, Clock,
    CursorBytes, CursorScope, CursorStore as _, CustomToken, Deadline, FeeQuote, FeeSelection,
    KeyKind, KeyMaterial, ReservationSlot, ScanStream, SignedTx, Token, TokenId, Transport,
    TxDetail, TxRecord, TxRequest, UnsignedTx, WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
        endpoint, key_material_of,
    },
};
use jelly_evm::{
    Answered, EvmAdapter, EvmConfig, EvmError, EvmNode, EvmParams, HistoryApi, Method, RpcCall,
    test_util::FakeHistory,
};
use jelly_net::{HttpEndpoint, NetError, Pool, test_util};
use parking_lot::Mutex;
use serde_json::value::RawValue;
use tokio::time::sleep;

pub(crate) const ETHEREUM: &EvmParams = &jelly_ethereum::PARAMS;
pub(crate) const ARBITRUM: &EvmParams = &jelly_arbitrum::PARAMS;
pub(crate) const BASE: &EvmParams = &jelly_base::PARAMS;
pub(crate) const OPTIMISM: &EvmParams = &jelly_optimism::PARAMS;
pub(crate) const BSC: &EvmParams = &jelly_bsc::PARAMS;
pub(crate) const POLYGON: &EvmParams = &jelly_polygon::PARAMS;
pub(crate) const AVALANCHE: &EvmParams = &jelly_avalanche::PARAMS;
/// Keeps a fixture receipt from retiring its send in the pass that sees it.
pub(crate) static DEEP_ETHEREUM: EvmParams = EvmParams { confirmations_target: 1_000, ..*ETHEREUM };
pub(crate) const NETWORKS: [&EvmParams; 7] =
    [ETHEREUM, ARBITRUM, BASE, OPTIMISM, BSC, POLYGON, AVALANCHE];
/// In `NETWORKS` order.
pub(crate) const ENTRIES: [&dyn ChainEntry; 7] = [
    jelly_ethereum::ENTRY,
    jelly_arbitrum::ENTRY,
    jelly_base::ENTRY,
    jelly_optimism::ENTRY,
    jelly_bsc::ENTRY,
    jelly_polygon::ENTRY,
    jelly_avalanche::ENTRY,
];

pub(crate) const OWNER: &str = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045";
pub(crate) const PEER: &str = "0x5041ed759Dd4aFc3a72b8192C143F72f4724081A";
pub(crate) const SECOND: &str = "0x2bDE5dE9c6cc98380ECD3c7D0aF62592707Ae78D";
pub(crate) const USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
pub(crate) const USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";

pub(crate) const TEST_KEY: &str =
    "8f2a55949038a9610f50fb23b5883af3b4ecb3c3bb792cbcefbd1542c692be63";
/// The address `TEST_KEY` owns.
pub(crate) const SIGNER: &str = "0xFE3B557E8Fb62b89F4916B721be55cEb828dBd73";
pub(crate) const OTHER_KEY: &str =
    "4646464646464646464646464646464646464646464646464646464646464646";

/// Base's oracle quote for a 120-byte transaction.
pub(crate) const L1_FEE_WEI: u128 = 973_558_459;

pub(crate) const GWEI: u128 = 1_000_000_000;
pub(crate) const ETH: u128 = 1_000_000_000_000_000_000;

/// Past the confirmation target of every fixture receipt.
pub(crate) const TIP: u64 = 18_000_100;
pub(crate) const TIP_HEX: &str = "\"0x112a8e4\"";

pub(crate) fn key_material(hex_key: &str) -> KeyMaterial {
    key_material_of(KeyKind::Secp256k1, hex::decode(hex_key).expect("a hex key"))
}

pub(crate) fn watched(id: i64, chain: ChainId, text: &str) -> WatchedAddress {
    WatchedAddressBuilder::new(id, chain, text).build()
}

pub(crate) fn request(to: &str, asset: AssetId, amount: u128) -> TxRequest {
    TxRequestBuilder::new(7, to, asset, Amount::from_base_units(amount)).build()
}

pub(crate) fn pinned(
    to: &str,
    asset: AssetId,
    amount: u128,
    cap: u128,
    tip: u128,
    gas: u64,
) -> TxRequest {
    TxRequestBuilder::new(7, to, asset, Amount::from_base_units(amount))
        .fee(evm_fee(Some(gas), Some(cap), Some(tip)))
        .build()
}

pub(crate) fn payment(to: &str, nonce: u64) -> TxRequest {
    TxRequestBuilder::new(7, to, ETHEREUM.native(), Amount::from_base_units(ETH))
        .fee(evm_fee(Some(21_000), Some(30 * GWEI), Some(GWEI)))
        .nonce(nonce)
        .build()
}

pub(crate) fn evm_fee(gas: Option<u64>, cap: Option<u128>, tip: Option<u128>) -> FeeSelection {
    FeeSelection::Evm {
        gas_limit: gas.map(|value| value.to_string()),
        max_fee_per_gas: cap.map(|value| value.to_string()),
        max_priority_fee_per_gas: tip.map(|value| value.to_string()),
    }
}

pub(crate) fn custom_fee(quote: &FeeQuote) -> (u64, u128, u128) {
    let Some(FeeSelection::Evm {
        gas_limit: Some(ref gas_limit),
        max_fee_per_gas: Some(ref max_fee_per_gas),
        max_priority_fee_per_gas: Some(ref max_priority_fee_per_gas),
    }) = quote.custom
    else {
        panic!("an evm quote names a whole evm custom fee: {:?}", quote.custom);
    };
    (
        gas_limit.parse().expect("a decimal gas limit"),
        max_fee_per_gas.parse().expect("a decimal cap"),
        max_priority_fee_per_gas.parse().expect("a decimal tip"),
    )
}

pub(crate) fn quantity(value: u128) -> String {
    format!("\"0x{value:x}\"")
}

pub(crate) fn fixture(file: &str, key: &str) -> String {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    let text = fs::read_to_string(&path).expect("the fixture file reads");
    let body: serde_json::Value = serde_json::from_str(&text).expect("the fixture is json");
    body.get(key).unwrap_or_else(|| panic!("{file} has no {key}")).to_string()
}

const ASKED_TXID: &str = "asked txid";

pub(crate) fn receipt(key: &str) -> String {
    let mut body: serde_json::Value =
        serde_json::from_str(&fixture("get_receipt.json", key)).expect("a json receipt");
    body["transactionHash"] = serde_json::json!(ASKED_TXID);
    body.to_string()
}

pub(crate) fn word(value: u128) -> String {
    format!("\"0x{}\"", hex::encode(U256::from(value).to_be_bytes::<32>()))
}

pub(crate) const SHEET_ENTRIES: usize = ETHEREUM.tokens.len() + 1;

pub(crate) const fn sheet(native: u128) -> [Option<u128>; SHEET_ENTRIES] {
    let mut balances = [Some(0); SHEET_ENTRIES];
    balances[0] = Some(native);
    balances
}

pub(crate) fn sheets_on(network: &EvmParams, addresses: usize, native: u128) -> Vec<Option<u128>> {
    let mut one = vec![Some(0); network.tokens.len()];
    one.insert(0, Some(native));
    one.repeat(addresses)
}

pub(crate) fn sheet_index(network: &EvmParams, token: TokenId) -> usize {
    network.tokens.iter().position(|carried| *carried == token).expect("a carried token") + 1
}

pub(crate) fn receipt_for(txid: &str, block: u64) -> String {
    format!(
        r#"{{"transactionHash":"{txid}","status":"0x1","gasUsed":"0x5208",
            "effectiveGasPrice":"0x4a817c800","blockNumber":"{block:#x}",
            "blockHash":"0xaa00000000000000000000000000000000000000000000000000000000000002"}}"#
    )
}

/// `None` is a failed entry.
pub(crate) fn aggregate(values: &[Option<u128>]) -> String {
    let rows: Vec<(bool, Vec<u8>)> = values
        .iter()
        .map(|value| match *value {
            Some(amount) => (true, U256::from(amount).to_be_bytes::<32>().to_vec()),
            None => (false, Vec::new()),
        })
        .collect();
    aggregate_rows(&rows)
}

pub(crate) fn aggregate_rows(rows: &[(bool, Vec<u8>)]) -> String {
    format!("\"0x{}\"", hex::encode(encode_call3_results(rows)))
}

/// How the contract of a token the user added answers before each send of it.
pub(crate) fn token_facts(decimals: u8) -> Answer {
    let word = |value: u8| (true, pad(U256::from(value)));
    let mute = (false, Vec::new());
    Answer::ok(&aggregate_rows(&[word(decimals), word(0), mute.clone(), mute]))
}

/// Encoded by hand because the crate's decoder is under test.
fn encode_call3_results(rows: &[(bool, Vec<u8>)]) -> Vec<u8> {
    let mut encoded = pad(U256::from(32u64));
    encoded.extend(pad(U256::from(rows.len())));
    let mut bodies: Vec<Vec<u8>> = Vec::with_capacity(rows.len());
    for (success, data) in rows {
        let mut body = pad(U256::from(u8::from(*success)));
        body.extend(pad(U256::from(64u64)));
        body.extend(pad(U256::from(data.len())));
        body.extend(data.iter().copied());
        let padding = data.len().next_multiple_of(32) - data.len();
        body.extend(repeat_n(0u8, padding));
        bodies.push(body);
    }
    let mut offset = rows.len() * 32;
    for body in &bodies {
        encoded.extend(pad(U256::from(offset)));
        offset += body.len();
    }
    for body in bodies {
        encoded.extend(body);
    }
    encoded
}

fn pad(value: U256) -> Vec<u8> {
    value.to_be_bytes::<32>().to_vec()
}

#[derive(Debug, Clone)]
pub(crate) enum Answer {
    Result(String),
    Error {
        code: i64,
        message: String,
    },
    Unreachable,
    /// No endpoint was offered the call.
    Unsent,
}

impl Answer {
    pub(crate) fn ok(json: &str) -> Self {
        Self::Result(json.to_owned())
    }

    pub(crate) fn refused(message: &str) -> Self {
        Self::Error { code: -32000, message: message.to_owned() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Call {
    pub(crate) method: Method,
    pub(crate) params: String,
}

#[derive(Debug, Default)]
pub(crate) struct FakeNode {
    queued: Mutex<HashMap<Method, VecDeque<Answer>>>,
    standing: Mutex<HashMap<Method, Answer>>,
    calls: Mutex<Vec<Call>>,
    batches: AtomicUsize,
    delay: Mutex<Option<Duration>>,
    /// An OP Stack network's, zero on each of them today.
    operator_wei_per_gas: Mutex<u128>,
}

impl FakeNode {
    pub(crate) fn new() -> Arc<Self> {
        let node = Arc::new(Self::default());
        node.always(Method::GetTransactionCount, Answer::ok(&quantity(0)));
        node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
        node.always(Method::GetBlockByNumber, Answer::ok("null"));
        node.always(Method::GetTransactionReceipt, Answer::ok("null"));
        node
    }

    pub(crate) fn on(&self, method: Method, answer: Answer) -> &Self {
        self.queued.lock().entry(method).or_default().push_back(answer);
        self
    }

    pub(crate) fn always(&self, method: Method, answer: Answer) -> &Self {
        self.standing.lock().insert(method, answer);
        self
    }

    pub(crate) fn charge_operator_fee(&self, wei_per_gas: u128) {
        *self.operator_wei_per_gas.lock() = wei_per_gas;
    }

    pub(crate) fn quiet(&self, balances: &[Option<u128>]) -> &Self {
        self.always(Method::BlockNumber, Answer::ok(TIP_HEX));
        self.always(Method::Call, Answer::ok(&aggregate(balances)));
        self.always(Method::GetLogs, Answer::ok("[]"));
        self
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    pub(crate) fn calls_to(&self, method: Method) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.method == method).collect()
    }

    pub(crate) fn batch_count(&self) -> usize {
        self.batches.load(Ordering::SeqCst)
    }

    pub(crate) fn forget_calls(&self) {
        self.calls.lock().clear();
    }

    pub(crate) fn slow_by(&self, delay: Duration) -> &Self {
        *self.delay.lock() = Some(delay);
        self
    }

    async fn wait(&self) {
        let delay = *self.delay.lock();
        if let Some(delay) = delay {
            sleep(delay).await;
        }
    }

    fn take(&self, method: Method) -> Answer {
        let queued = self.queued.lock().get_mut(&method).and_then(VecDeque::pop_front);
        queued
            .or_else(|| self.standing.lock().get(&method).cloned())
            .unwrap_or_else(|| panic!("the fake node has no answer for {method}"))
    }

    fn answer(&self, call: &RpcCall) -> Result<Box<RawValue>, EvmError> {
        self.calls
            .lock()
            .push(Call { method: call.method(), params: call.params().get().to_owned() });
        if let Some((_, argument)) = call.params().get().split_once(&operator_fee_selector()) {
            let gas = u128::from_str_radix(&argument[..64], 16).expect("a gas amount");
            return Ok(raw(&word(gas * *self.operator_wei_per_gas.lock())));
        }
        match self.take(call.method()) {
            Answer::Result(json) if json.contains(ASKED_TXID) => {
                let [asked]: [String; 1] =
                    serde_json::from_str(call.params().get()).expect("one transaction id");
                Ok(raw(&json.replace(ASKED_TXID, &asked)))
            }
            Answer::Result(json) => Ok(raw(&json)),
            Answer::Error { code, message } => Err(EvmError::from_net(
                call.method(),
                NetError::Rpc { endpoint: endpoint(), code, message },
            )),
            Answer::Unreachable => Err(EvmError::from_net(
                call.method(),
                NetError::AllFailed {
                    chain: ChainId::Ethereum,
                    operation: "a scripted call",
                    attempts: Vec::new(),
                    has_sent: true,
                },
            )),
            Answer::Unsent => Err(EvmError::from_net(
                call.method(),
                NetError::NoEndpoints { chain: ChainId::Ethereum },
            )),
        }
    }
}

pub(crate) fn operator_fee_selector() -> String {
    format!("0x{}", hex::encode(&keccak256("getOperatorFee(uint256)")[..4]))
}

fn raw(json: &str) -> Box<RawValue> {
    RawValue::from_string(json.to_owned()).expect("a scripted answer is json")
}

#[derive(Debug)]
pub(crate) struct SlowCalls {
    inner: Arc<FakeNode>,
    clock: Arc<FakeClock>,
    method: Method,
    delay: Duration,
}

impl SlowCalls {
    pub(crate) fn new(
        inner: Arc<FakeNode>,
        clock: &Arc<FakeClock>,
        method: Method,
        delay: Duration,
    ) -> Arc<Self> {
        Arc::new(Self { inner, clock: Arc::clone(clock), method, delay })
    }

    async fn wait(&self, calls: &[RpcCall]) {
        if calls.iter().any(|call| call.method() == self.method) {
            sleep(self.delay).await;
            self.clock.advance(self.delay);
        }
    }
}

#[async_trait]
impl EvmNode for SlowCalls {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.wait(from_ref(call)).await;
        self.inner.call(call).await
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        self.wait(calls).await;
        self.inner.batch(calls).await
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.inner.broadcast(call).await
    }
}

#[async_trait]
impl EvmNode for FakeNode {
    async fn call(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.wait().await;
        Ok(Answered::new(endpoint(), vec![self.answer(call)?]))
    }

    /// Has every block a log query asks about, whatever heights are scripted for other reads.
    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, EvmError> {
        self.wait().await;
        self.batches.fetch_add(1, Ordering::SeqCst);
        let window_end = calls.iter().find(|call| call.method() == Method::GetLogs).map(|call| {
            let filter: serde_json::Value =
                serde_json::from_str(call.params().get()).expect("a log filter is json");
            raw(&filter[0]["toBlock"].to_string())
        });
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            results.push(match &window_end {
                Some(height) if call.method() == Method::BlockNumber => height.clone(),
                Some(_) | None => self.answer(call)?,
            });
        }
        Ok(Answered::new(endpoint(), results))
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<Answered, EvmError> {
        self.wait().await;
        Ok(Answered::new(endpoint(), vec![self.answer(call)?]))
    }
}

#[derive(Debug)]
pub(crate) struct Setup {
    pub(crate) params: &'static EvmParams,
    pub(crate) config: EvmConfig,
    pub(crate) history: Option<Arc<FakeHistory>>,
}

impl Default for Setup {
    fn default() -> Self {
        Self::on(ETHEREUM)
    }
}

impl Setup {
    pub(crate) fn on(params: &'static EvmParams) -> Self {
        Self { params, config: EvmConfig::default(), history: None }
    }

    pub(crate) fn with_history(history: Arc<FakeHistory>) -> Self {
        Self { history: Some(history), ..Self::default() }
    }

    /// Keeps a scripted call count fixed.
    #[must_use]
    pub(crate) const fn one_window(mut self) -> Self {
        self.config.max_forward_windows = 1;
        self.config.max_backfill_windows = 0;
        self
    }
}

#[derive(Debug)]
pub(crate) struct Harness {
    chain: ChainId,
    pub(crate) adapter: EvmAdapter,
    pub(crate) node: Arc<FakeNode>,
    pub(crate) history: Option<Arc<FakeHistory>>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) events: FakeEventSink,
}

impl Harness {
    pub(crate) fn new(setup: Setup) -> Self {
        let clock = Arc::new(FakeClock::default());
        let as_clock: Arc<dyn Clock> = Arc::<FakeClock>::clone(&clock);
        let node = FakeNode::new();
        node.always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")));
        let cursors = Arc::new(MemoryCursorStore::new());
        let mut builder = EvmAdapter::builder(
            setup.params,
            Arc::<FakeNode>::clone(&node),
            Arc::<MemoryCursorStore>::clone(&cursors),
            as_clock,
        )
        .config(setup.config);
        if let Some(history) = setup.history.clone() {
            let api: Arc<dyn HistoryApi> = history;
            builder = builder.history(api);
        }
        Self {
            chain: setup.params.chain,
            adapter: builder.build(),
            node,
            history: setup.history,
            cursors,
            clock,
            events: FakeEventSink::new(),
        }
    }

    /// The adapter the engine builds after the user changes their tokens, over the same cursors.
    pub(crate) fn carrying(self, tokens: &[CustomToken]) -> Self {
        let mut builder = EvmAdapter::builder(
            ETHEREUM,
            Arc::<FakeNode>::clone(&self.node),
            Arc::<MemoryCursorStore>::clone(&self.cursors),
            Arc::<FakeClock>::clone(&self.clock),
        )
        .tokens(tokens.to_vec());
        if let Some(history) = self.history.clone() {
            builder = builder.history(history);
        }
        Self { adapter: builder.build(), ..self }
    }

    pub(crate) async fn rebuilt_with(self, tokens: &[CustomToken]) -> Self {
        let harness = self.carrying(tokens);
        harness.watch_owner().await.expect("the owner is watched");
        harness
    }

    pub(crate) fn ethereum() -> Self {
        Self::new(Setup::default())
    }

    pub(crate) fn deadline(&self) -> Deadline {
        self.clock.deadline_in(Duration::from_secs(60))
    }

    pub(crate) async fn watch(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        self.adapter.set_watch_set(addresses).await
    }

    pub(crate) async fn watch_owner(&self) -> Result<(), ChainError> {
        self.watch(&[watched(7, self.chain, OWNER)]).await
    }

    pub(crate) async fn sync(&self) -> Result<ChainSyncProgress, ChainError> {
        self.adapter.sync(self.deadline(), &self.events).await
    }

    pub(crate) async fn sync_expired(&self) -> Result<ChainSyncProgress, ChainError> {
        self.adapter.sync(Deadline::EXPIRED, &self.events).await
    }

    pub(crate) fn drain(&self) -> Vec<WalletEvent> {
        self.events.drain()
    }

    pub(crate) async fn signer(setup: Setup, nonce: u64) -> Self {
        let harness = Self::new(setup);
        harness.watch(&[watched(7, harness.chain, SIGNER)]).await.expect("the signer is watched");
        harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(u128::from(nonce))));
        harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
        harness
    }

    pub(crate) async fn sent() -> Self {
        Self::sent_with(Setup::default().one_window()).await
    }

    pub(crate) async fn sent_with(setup: Setup) -> Self {
        let harness = Self::signer(setup, 12).await;
        harness.send(&payment(PEER, 12)).await;
        harness.node.forget_calls();
        harness.drain();
        harness
    }

    pub(crate) async fn send(&self, request: &TxRequest) -> SignedTx {
        let unsigned = self.adapter.build_tx(request).await.expect("the send builds");
        self.send_built(&unsigned).await
    }

    pub(crate) async fn send_built(&self, unsigned: &UnsignedTx) -> SignedTx {
        let signed =
            self.adapter.sign_tx(unsigned, &[key_material(TEST_KEY)]).expect("the send signs");
        self.node
            .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
        self.adapter.broadcast(&signed).await.expect("the send goes out");
        signed
    }

    pub(crate) async fn stored_sent_set(&self) -> Option<CursorBytes> {
        self.cursors
            .load_reservation(CursorScope::Address(7), ReservationSlot::EvmNonces)
            .await
            .expect("the memory store reads")
    }

    pub(crate) async fn seed_sent_set(&self, set: CursorBytes) {
        self.cursors
            .reserve(CursorScope::Address(7), ReservationSlot::EvmNonces, set)
            .await
            .expect("the memory store writes");
    }

    pub(crate) async fn stored_txids(&self) -> Vec<String> {
        let stored = self.stored_sent_set().await.expect("a stored set");
        let set: serde_json::Value =
            stored.with_bytes(|bytes| serde_json::from_slice(bytes)).expect("a json sent set");
        set["entries"]
            .as_array()
            .expect("stored entries")
            .iter()
            .map(|entry| entry["txid"].as_str().expect("a stored txid").to_owned())
            .collect()
    }

    pub(crate) async fn stored_cursor(&self) -> serde_json::Value {
        let stored = self
            .cursors
            .load_scan(CursorScope::Address(7), ScanStream::EvmLogScan)
            .await
            .expect("the memory store reads")
            .expect("a stored cursor");
        stored.with_bytes(|bytes| serde_json::from_slice(bytes)).expect("a json cursor")
    }

    pub(crate) fn records(&self) -> Vec<TxRecord> {
        self.events.records()
    }
}

pub(crate) fn detail(details: &[TxDetail], label: &str) -> String {
    details
        .iter()
        .find(|row| row.label == label)
        .unwrap_or_else(|| panic!("no detail row {label}: {details:?}"))
        .value
        .clone()
}

pub(crate) const fn usdt() -> AssetId {
    AssetId::Token(Token::Listed(TokenId::UsdtErc20))
}

pub(crate) fn http_pool(chain: ChainId, urls: &[&str]) -> Arc<Pool<HttpEndpoint>> {
    test_util::http_pool(chain, Transport::HttpJsonrpc, Arc::new(FakeClock::default()), urls)
}
