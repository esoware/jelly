use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, ChainSyncProgress, Clock as _,
    CustomToken, Deadline, EndpointAttempt, FailureKind, FeeSelection, KeyKind, KeyMaterial,
    SignedTx, Token, TokenId, TxDetail, TxRecord, TxRequest, TxWarning, TxWarningKind, WalletEvent,
    WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
        balances, endpoint, key_material,
    },
};
use jelly_net::NetError;
use jelly_solana::{
    Answered, BroadcastReply, Method, RpcCall, SolanaAdapter, SolanaConfig, SolanaError,
    SolanaNode,
    test_util::{TokenState, token_account_data},
};
use parking_lot::Mutex;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use solana_pubkey::Pubkey;
use solana_transaction::versioned::VersionedTransaction;

pub(crate) const OWNER: &str = "GmaDrppBC7P5ARKV8g3djiwP89vz1jLK23V2GBjuAEGB";
pub(crate) const OWNER_SEED: u8 = 7;
pub(crate) const PEER: &str = "5tzFkiKscXHK5ZXCGbXZxdw7gTjjD1mBwuoFbhUvuAi9";
/// The address the recorded mainnet fixtures belong to.
pub(crate) const RECORDED: &str = "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM";
pub(crate) const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
pub(crate) const BLOCKHASH: &str = "HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA";

/// A program-derived address, off the curve.
pub(crate) const DERIVED: &str = "FGETo8T8wMcN2wCjav8VK6eh3dLk63evNDPxzLSJra8B";

// Spelled here rather than taken from the code under test.
pub(crate) const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";
pub(crate) const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub(crate) const ASSOCIATED_TOKEN_PROGRAM: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";
pub(crate) const COMPUTE_BUDGET_PROGRAM: &str = "ComputeBudget111111111111111111111111111111";

pub(crate) const MAX_TRANSACTION_BYTES: usize = 1_232;

pub(crate) const SLOT: u64 = 438_929_791;
pub(crate) const BLOCK_HEIGHT: u64 = 416_000_000;
pub(crate) const EXPIRY_HEIGHT: u64 = BLOCK_HEIGHT + 150;
pub(crate) const BALANCE_LAMPORTS: u64 = 5_000_000_000;
pub(crate) const BASE_FEE_LAMPORTS: u64 = 5_000;

/// In the order the adapter reports them.
pub(crate) const SOLANA_TOKEN_IDS: [TokenId; 12] = [
    TokenId::LinkSpl,
    TokenId::WbtcSpl,
    TokenId::EnaSpl,
    TokenId::PumpSpl,
    TokenId::JupSpl,
    TokenId::UsdtSpl,
    TokenId::UsdcSpl,
    TokenId::UsdsSpl,
    TokenId::UsdgSpl,
    TokenId::PyusdSpl,
    TokenId::XautSpl,
    TokenId::PaxgSpl,
];

pub(crate) const ACCOUNTS_PER_OWNER: usize = SOLANA_TOKEN_IDS.len() + 1;

// Recorded mainnet answers.
pub(crate) const BALANCE_BODY: &str = include_str!("../../fixtures/get_balance.json");
/// [`RECORDED`]'s associated USDC account, read by address.
pub(crate) const TOKEN_ACCOUNT_USDC: &str = include_str!("../../fixtures/token_account_usdc.json");
pub(crate) const TX_NATIVE_TRANSFER: &str = include_str!("../../fixtures/tx_native_transfer.json");
pub(crate) const TX_SPL_TRANSFER: &str = include_str!("../../fixtures/tx_spl_transfer.json");
pub(crate) const TX_USDC_TRANSFER: &str = include_str!("../../fixtures/tx_usdc_transfer.json");
/// A USDT send that also paid the rent of the recipient's new token account.
pub(crate) const TX_USDT_TRANSFER_NEW_ACCOUNT: &str =
    include_str!("../../fixtures/tx_usdt_transfer_new_account.json");
pub(crate) const TX_V1_NATIVE_TRANSFER: &str =
    include_str!("../../fixtures/tx_v1_native_transfer.json");
pub(crate) const TX_V1_USDC_TRANSFER: &str =
    include_str!("../../fixtures/tx_v1_usdc_transfer.json");
pub(crate) const TX_V1_FAILED: &str = include_str!("../../fixtures/tx_v1_failed.json");

pub(crate) const VECTORS: &str = include_str!("../../vectors/instructions.json");

#[derive(Debug, Clone)]
pub(crate) enum Answer {
    Result(String),
    Error {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    Unreachable,
    /// The bytes left, and no answer came back.
    Lost,
}

impl Answer {
    pub(crate) fn ok(value: &Value) -> Self {
        Self::Result(value.to_string())
    }

    pub(crate) fn raw(json: &str) -> Self {
        Self::Result(json.to_owned())
    }

    pub(crate) fn refused(code: i64, message: &str) -> Self {
        Self::Error { code, message: message.to_owned(), data: None }
    }

    pub(crate) fn preflight(error: &Value, logs: &[&str]) -> Self {
        Self::Error {
            code: -32002,
            message: String::from("Transaction simulation failed"),
            data: Some(json!({ "err": error, "logs": logs })),
        }
    }

    fn body(&self) -> String {
        match *self {
            Self::Result(ref json) => format!(r#"{{"jsonrpc":"2.0","id":1,"result":{json}}}"#),
            Self::Error { code, ref message, ref data } => {
                let mut error = json!({ "code": code, "message": message });
                if let Some(data) = data {
                    error["data"] = data.clone();
                }
                json!({ "jsonrpc": "2.0", "id": 1, "error": error }).to_string()
            }
            Self::Unreachable | Self::Lost => unreachable!("no body came back"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Call {
    pub(crate) method: Method,
    pub(crate) params: String,
}

impl Call {
    pub(crate) fn first(&self) -> String {
        let params: Value = serde_json::from_str(&self.params).expect("rpc parameters are json");
        params[0].as_str().expect("the first parameter is text").to_owned()
    }

    pub(crate) fn contains(&self, needle: &str) -> bool {
        self.params.contains(needle)
    }
}

#[derive(Debug, Default, Clone)]
struct Ledger {
    rows: Vec<(String, u64)>,
    is_pruned: bool,
    is_limited_to_one_page: bool,
    unknown_anchors: HashSet<String>,
}

impl Ledger {
    fn seed(&mut self, count: usize, prefix: &str, above_slot: u64) {
        let top = self.rows.first().map_or(0, |(_, slot)| *slot).max(above_slot);
        let mut fresh: Vec<(String, u64)> = (0..count)
            .map(|index| (format!("{prefix}{index:05}"), top + (count - index) as u64))
            .collect();
        fresh.append(&mut self.rows);
        self.rows = fresh;
    }

    fn page(&self, params: &Value, is_archive: bool) -> Result<Value, SolanaError> {
        let config = &params[1];
        let limit = config["limit"].as_u64().expect("a page names its limit");
        let before = config["before"].as_str();
        let until = config["until"].as_str();
        if self.is_limited_to_one_page && before.is_some() {
            let limit = EndpointAttempt::new(endpoint(), FailureKind::RateLimited, "rate limited");
            return Err(SolanaError::Net(NetError::AllFailed {
                chain: ChainId::Solana,
                operation: Method::GetSignaturesForAddress.as_str(),
                attempts: vec![limit],
                has_sent: false,
            }));
        }
        let is_known = |signature: &str| {
            !self.unknown_anchors.contains(signature)
                && self.rows.iter().any(|(known, _)| known == signature)
        };
        if before.is_some_and(|before| !is_known(before)) {
            // What `PooledNode` makes of Agave's -32020.
            return Ok(Value::Null);
        }
        let start = before.map_or(0, |marker| {
            let at = self.rows.iter().position(|(signature, _)| signature == marker);
            at.expect("the anchor is in the ledger") + 1
        });
        let mut entries = Vec::new();
        let kept = if self.is_pruned && !is_archive { 0 } else { self.rows.len() };
        for (signature, slot) in self.rows[..kept].iter().skip(start) {
            if Some(signature.as_str()) == until || entries.len() as u64 >= limit {
                break;
            }
            entries
                .push(json!({ "signature": signature, "slot": slot, "blockTime": 1_700_000_000 }));
        }
        Ok(Value::Array(entries))
    }
}

/// An answer keyed to an account or signature wins over the standing one.
#[derive(Debug, Default)]
pub(crate) struct FakeNode {
    keyed: Mutex<HashMap<(Method, String), Answer>>,
    standing: Mutex<HashMap<Method, Answer>>,
    ledgers: Mutex<HashMap<String, Ledger>>,
    calls: Mutex<Vec<Call>>,
    documents: Mutex<Vec<usize>>,
    archived: Mutex<Option<Answer>>,
    archive_lacks: Mutex<HashSet<String>>,
    archive_documents: Mutex<Vec<Vec<Method>>>,
    archive_listed: Mutex<Vec<String>>,
    slot: AtomicU64,
    block_height: AtomicU64,
    /// Up to where the nodes that list signatures have their history, if not up to the tip.
    history_slot: Mutex<Option<u64>>,
}

impl FakeNode {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Answers a pass needs when no fixture address has history or token accounts.
    pub(crate) fn quiet(&self) -> &Self {
        self.set_slot(SLOT);
        self.set_block_height(BLOCK_HEIGHT);
        self.always(Method::GetBalance, Answer::ok(&contextual(&json!(BALANCE_LAMPORTS))));
        self.always(Method::GetSignaturesForAddress, Answer::ok(&json!([])));
        for owner in [OWNER, RECORDED, PEER] {
            for token in SOLANA_TOKEN_IDS {
                let account = token_account_address(owner, token);
                self.at(Method::GetAccountInfo, &account, Answer::ok(&missing_account()));
            }
        }
        self
    }

    /// Adds what a build or a quote reads.
    pub(crate) fn priced(&self) -> &Self {
        self.quiet();
        self.always(
            Method::GetLatestBlockhash,
            Answer::ok(&contextual(&json!({
                "blockhash": BLOCKHASH,
                "lastValidBlockHeight": EXPIRY_HEIGHT,
            }))),
        );
        self.always(Method::GetAccountInfo, Answer::ok(&system_account()));
        self.always(Method::GetMinimumBalanceForRentExemption, Answer::ok(&json!(890_880)));
        self.always(
            Method::GetRecentPrioritizationFees,
            Answer::ok(&json!([{ "slot": SLOT, "prioritizationFee": 18_255 }])),
        );
        self.always(Method::SimulateTransaction, Answer::ok(&simulation(450)));
        self.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
        self
    }

    pub(crate) fn set_slot(&self, slot: u64) -> &Self {
        self.slot.store(slot, Ordering::SeqCst);
        self
    }

    pub(crate) fn set_block_height(&self, block_height: u64) -> &Self {
        self.block_height.store(block_height, Ordering::SeqCst);
        self
    }

    pub(crate) fn reach(&self, history_slot: u64) -> &Self {
        *self.history_slot.lock() = Some(history_slot);
        self
    }

    pub(crate) fn always(&self, method: Method, answer: Answer) -> &Self {
        self.standing.lock().insert(method, answer);
        self
    }

    pub(crate) fn at(&self, method: Method, key: &str, answer: Answer) -> &Self {
        self.keyed.lock().insert((method, key.to_owned()), answer);
        self
    }

    pub(crate) fn seed_signatures(&self, address: &str, count: usize) -> &Self {
        self.ledgers.lock().entry(address.to_owned()).or_default().seed(count, "sig", 0);
        self
    }

    /// Even an address with no other history gets these in later slots than any it had elsewhere.
    pub(crate) fn prepend_signatures(&self, address: &str, count: usize) -> &Self {
        self.ledgers.lock().entry(address.to_owned()).or_default().seed(count, "new", 1_000);
        self
    }

    /// Puts an address's newest signature in the tip's slot, where a node may not have rooted it.
    pub(crate) fn land_newest_at_tip(&self, address: &str) -> &Self {
        if let Some((_, slot)) =
            self.ledgers.lock().entry(address.to_owned()).or_default().rows.first_mut()
        {
            *slot = SLOT;
        }
        self
    }

    /// Leaves none of an address's signatures on the ordinary nodes, which answer `null` for a
    /// transaction. The archive answers one with `transaction`.
    pub(crate) fn prune(&self, address: &str, transaction: Answer) -> &Self {
        self.ledgers.lock().entry(address.to_owned()).or_default().is_pruned = true;
        self.archive_answers(transaction);
        self.always(Method::GetTransaction, Answer::ok(&Value::Null))
    }

    pub(crate) fn limit_to_one_page(&self, address: &str) -> &Self {
        self.ledgers.lock().entry(address.to_owned()).or_default().is_limited_to_one_page = true;
        self
    }

    /// Makes the ordinary nodes report a pruned ledger too.
    pub(crate) fn archive_answers(&self, transaction: Answer) -> &Self {
        *self.archived.lock() = Some(transaction);
        self
    }

    /// Makes the archive answer `null` for one transaction it lists, as Agave does when its long-term
    /// storage fails to look one up.
    pub(crate) fn archive_lacks(&self, signature: &str, is_lacking: bool) -> &Self {
        let mut lacking = self.archive_lacks.lock();
        if is_lacking {
            lacking.insert(signature.to_owned());
        } else {
            lacking.remove(signature);
        }
        self
    }

    /// Makes every node answer as if it had never seen the signature a page is to start below.
    pub(crate) fn lose_anchor(&self, address: &str, signature: &str, is_lost: bool) -> &Self {
        let mut ledgers = self.ledgers.lock();
        let unknown = &mut ledgers.entry(address.to_owned()).or_default().unknown_anchors;
        if is_lost {
            unknown.insert(signature.to_owned());
        } else {
            unknown.remove(signature);
        }
        self
    }

    pub(crate) fn archive_calls(&self) -> usize {
        self.archive_documents.lock().len()
    }

    pub(crate) fn archive_methods(&self) -> Vec<Method> {
        self.archive_documents.lock().concat()
    }

    /// Every signature an archive page listed, in order.
    pub(crate) fn archive_listed(&self) -> Vec<String> {
        self.archive_listed.lock().clone()
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    pub(crate) fn calls_to(&self, method: Method) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.method == method).collect()
    }

    pub(crate) fn first_params(&self, method: Method) -> Vec<String> {
        self.calls_to(method).iter().map(Call::first).collect()
    }

    /// The account sizes a rent minimum was asked for, in order.
    pub(crate) fn first_rent_sizes(&self) -> Vec<u64> {
        let calls = self.calls_to(Method::GetMinimumBalanceForRentExemption);
        let size = |call: &Call| {
            let params: Value =
                serde_json::from_str(&call.params).expect("rpc parameters are json");
            params[0].as_u64().expect("an account size")
        };
        calls.iter().map(size).collect()
    }

    pub(crate) fn count(&self, method: Method) -> usize {
        self.calls_to(method).len()
    }

    pub(crate) fn forget_calls(&self) {
        self.calls.lock().clear();
        self.documents.lock().clear();
    }

    /// How many calls each document carried, in order.
    pub(crate) fn documents(&self) -> Vec<usize> {
        self.documents.lock().clone()
    }

    fn selector(call: &RpcCall) -> Option<String> {
        let params: Value =
            serde_json::from_str(call.params().get()).expect("rpc parameters are json");
        match params.get(0)? {
            Value::String(text) => Some(text.clone()),
            Value::Array(items) => Some(items.first()?.as_str()?.to_owned()),
            Value::Number(number) => Some(number.to_string()),
            Value::Null | Value::Bool(_) | Value::Object(_) => None,
        }
    }

    fn take(&self, call: &RpcCall) -> Answer {
        let method = call.method();
        if let Some(selector) = Self::selector(call) {
            let keyed = self.keyed.lock().get(&(method, selector)).cloned();
            if let Some(keyed) = keyed {
                return keyed;
            }
        }
        let standing = self.standing.lock().get(&method).cloned();
        standing.unwrap_or_else(|| panic!("the scripted node has no answer for {method}"))
    }

    fn answer(&self, call: &RpcCall, is_archive: bool) -> Result<Box<RawValue>, SolanaError> {
        if call.method() == Method::GetFirstAvailableBlock {
            let is_pruned = !is_archive && self.archived.lock().is_some();
            let first_slot = if is_pruned { SLOT - 568_000 } else { 0 };
            return Ok(raw(&first_slot.to_string()));
        }
        self.calls
            .lock()
            .push(Call { method: call.method(), params: call.params().get().to_owned() });

        if let Some(reached) = *self.history_slot.lock()
            && call.method() == Method::GetSignaturesForAddress
            && let Ok(Value::Array(params)) = serde_json::from_str(call.params().get())
            && params[1]["minContextSlot"].as_u64().is_some_and(|wanted| wanted > reached)
        {
            return Err(SolanaError::from_net(
                call.method(),
                NetError::Rpc {
                    endpoint: endpoint(),
                    code: -32016,
                    message: String::from("Minimum context slot has not been reached"),
                },
            ));
        }

        if call.method() == Method::GetSignaturesForAddress
            && let Some(address) = Self::selector(call)
            && let Some(ledger) = self.ledgers.lock().get(&address).cloned()
        {
            let params: Value =
                serde_json::from_str(call.params().get()).expect("rpc parameters are json");
            let page = ledger.page(&params, is_archive)?;
            if is_archive {
                let listed = page.as_array().into_iter().flatten();
                self.archive_listed
                    .lock()
                    .extend(listed.filter_map(|row| row["signature"].as_str()).map(str::to_owned));
            }
            return Ok(raw(&page.to_string()));
        }

        let block_height = self.block_height.load(Ordering::SeqCst);
        if call.method() == Method::GetBlockHeight {
            return Ok(raw(&block_height.to_string()));
        }
        if call.method() == Method::GetEpochInfo {
            let slot = self.slot.load(Ordering::SeqCst);
            let info = json!({ "absoluteSlot": slot, "blockHeight": block_height });
            return Ok(raw(&info.to_string()));
        }

        let archived = self
            .archived
            .lock()
            .clone()
            .filter(|_| is_archive && call.method() == Method::GetTransaction)
            .map(|answer| {
                let selector = Self::selector(call).unwrap_or_default();
                let is_lacking = self.archive_lacks.lock().contains(&selector);
                if is_lacking { Answer::ok(&Value::Null) } else { answer }
            });
        match archived.unwrap_or_else(|| self.take(call)) {
            Answer::Result(json) => match Self::unsupported_version(call, &json) {
                None => Ok(raw(&json)),
                Some(version) => Err(SolanaError::from_net(
                    call.method(),
                    NetError::Rpc {
                        endpoint: endpoint(),
                        code: -32015,
                        message: format!(
                            "Transaction version ({version}) is not supported by the requesting \
                             client."
                        ),
                    },
                )),
            },
            Answer::Error { code, message, .. } => Err(SolanaError::from_net(
                call.method(),
                NetError::Rpc { endpoint: endpoint(), code, message },
            )),
            Answer::Unreachable => Err(SolanaError::from_net(
                call.method(),
                NetError::NoEndpoints { chain: ChainId::Solana },
            )),
            Answer::Lost => Err(SolanaError::from_net(
                call.method(),
                NetError::Timeout { endpoint: endpoint(), elapsed_millis: 15_000 },
            )),
        }
    }

    fn unsupported_version(call: &RpcCall, json: &str) -> Option<u64> {
        if call.method() != Method::GetTransaction {
            return None;
        }
        let version = serde_json::from_str::<Value>(json).ok()?.get("version")?.as_u64()?;
        let params: Value =
            serde_json::from_str(call.params().get()).expect("rpc parameters are json");
        let cap = params
            .get(1)
            .and_then(|config| config.get("maxSupportedTransactionVersion"))
            .and_then(Value::as_u64);
        cap.is_none_or(|cap| version > cap).then_some(version)
    }
}

fn raw(json: &str) -> Box<RawValue> {
    RawValue::from_string(json.to_owned()).expect("the scripted answer is json")
}

#[async_trait]
impl SolanaNode for FakeNode {
    async fn call(&self, call: &RpcCall) -> Result<Answered, SolanaError> {
        self.documents.lock().push(1);
        Ok(Answered::new(endpoint(), vec![self.answer(call, false)?]))
    }

    async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        self.documents.lock().push(calls.len());
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            results.push(self.answer(call, false)?);
        }
        Ok(Answered::new(endpoint(), results))
    }

    async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
        self.archive_documents.lock().push(calls.iter().map(RpcCall::method).collect());
        if matches!(*self.archived.lock(), Some(Answer::Unreachable)) {
            return Err(SolanaError::from_net(
                calls[0].method(),
                NetError::NoEndpoints { chain: ChainId::Solana },
            ));
        }
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            results.push(self.answer(call, true)?);
        }
        Ok(Answered::new(endpoint(), results))
    }

    async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, SolanaError> {
        self.documents.lock().push(1);
        self.calls
            .lock()
            .push(Call { method: call.method(), params: call.params().get().to_owned() });
        let answer = self.take(call);
        if matches!(answer, Answer::Unreachable) {
            return Err(SolanaError::from_net(
                Method::SendTransaction,
                NetError::NoEndpoints { chain: ChainId::Solana },
            ));
        }
        if matches!(answer, Answer::Lost) {
            return Err(SolanaError::from_net(
                Method::SendTransaction,
                NetError::Timeout { endpoint: endpoint(), elapsed_millis: 15_000 },
            ));
        }
        BroadcastReply::read(&endpoint(), &answer.body())
    }
}

#[derive(Debug)]
pub(crate) struct Harness {
    pub(crate) adapter: SolanaAdapter,
    pub(crate) node: Arc<FakeNode>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) events: FakeEventSink,
}

impl Harness {
    pub(crate) fn with(config: SolanaConfig) -> Self {
        Self::over(config, Arc::new(MemoryCursorStore::new()))
    }

    pub(crate) fn over(config: SolanaConfig, cursors: Arc<MemoryCursorStore>) -> Self {
        Self::carrying(&[], config, cursors)
    }

    pub(crate) fn carrying(
        tokens: &[CustomToken],
        config: SolanaConfig,
        cursors: Arc<MemoryCursorStore>,
    ) -> Self {
        let clock = Arc::new(FakeClock::default());
        let node = FakeNode::new();
        let adapter = SolanaAdapter::builder(
            Arc::<FakeNode>::clone(&node),
            Arc::<MemoryCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&clock),
        )
        .config(config)
        .tokens(tokens.to_vec())
        .build();
        Self { adapter, node, cursors, clock, events: FakeEventSink::new() }
    }

    pub(crate) fn new() -> Self {
        Self::with(SolanaConfig::default())
    }

    pub(crate) async fn priced() -> Self {
        let harness = Self::new();
        harness.node.priced();
        harness.watch_owner().await.expect("the fixture wallet is watched");
        harness
    }

    pub(crate) fn deadline(&self) -> Deadline {
        self.clock.deadline_in(Duration::from_secs(60))
    }

    pub(crate) async fn watch(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        self.adapter.set_watch_set(addresses).await
    }

    pub(crate) async fn watch_owner(&self) -> Result<(), ChainError> {
        self.watch(&[watched(7, OWNER)]).await
    }

    pub(crate) async fn sync(&self) -> Result<ChainSyncProgress, ChainError> {
        self.adapter.sync(self.deadline(), &self.events).await
    }

    pub(crate) fn drain(&self) -> Vec<WalletEvent> {
        self.events.drain()
    }

    pub(crate) fn records(&self) -> Vec<TxRecord> {
        self.events.records()
    }

    pub(crate) fn balances(&self) -> Vec<(i64, AssetId, Amount)> {
        balances(&self.drain())
    }
}

/// Derived here rather than taken from the code under test.
pub(crate) fn token_account_address(owner: &str, token: TokenId) -> String {
    associated_address(owner, token.contract(), token_program(token))
}

pub(crate) fn associated_address(owner: &str, mint: &str, program: Pubkey) -> String {
    let owner = pubkey(owner);
    let mint = pubkey(mint);
    let (address, _bump) = Pubkey::find_program_address(
        &[owner.as_ref(), program.as_ref(), mint.as_ref()],
        &pubkey(ASSOCIATED_TOKEN_PROGRAM),
    );
    address.to_string()
}

pub(crate) fn pubkey(address: &str) -> Pubkey {
    address.parse().expect("a fixture address is base58")
}

fn token_program(token: TokenId) -> Pubkey {
    if is_token_2022(token) { spl_token_2022_interface::ID } else { pubkey(TOKEN_PROGRAM) }
}

pub(crate) const fn is_token_2022(token: TokenId) -> bool {
    matches!(token, TokenId::PumpSpl | TokenId::UsdgSpl | TokenId::PyusdSpl | TokenId::PaxgSpl)
}

pub(crate) fn watched(id: i64, address: &str) -> WatchedAddress {
    WatchedAddressBuilder::new(id, ChainId::Solana, address).build()
}

pub(crate) fn owner_key() -> KeyMaterial {
    key_material(KeyKind::Ed25519Seed, OWNER_SEED)
}

pub(crate) fn other_key() -> KeyMaterial {
    key_material(KeyKind::Ed25519Seed, 9)
}

pub(crate) const fn native() -> AssetId {
    AssetId::Native(ChainId::Solana)
}

pub(crate) const fn usdc() -> AssetId {
    AssetId::Token(Token::Listed(TokenId::UsdcSpl))
}

pub(crate) fn request(to: &str, asset: AssetId, amount: u64) -> TxRequest {
    TxRequestBuilder::new(7, to, asset, Amount::from(amount)).build()
}

pub(crate) fn send_max(to: &str, asset: AssetId) -> TxRequest {
    TxRequestBuilder::new(7, to, asset, Amount::from_base_units(1)).send_max().build()
}

pub(crate) fn with_chosen_fee(
    to: &str,
    asset: AssetId,
    amount: u64,
    priority_lamports: u64,
) -> TxRequest {
    let mut request = request(to, asset, amount);
    request.fee = FeeSelection::Solana { priority_fee_lamports: priority_lamports.to_string() };
    request
}

pub(crate) fn contextual(value: &Value) -> Value {
    json!({ "context": { "slot": SLOT }, "value": value })
}

pub(crate) fn system_account() -> Value {
    wallet_account(BALANCE_LAMPORTS)
}

pub(crate) fn wallet_account(lamports: u64) -> Value {
    contextual(&json!({
        "owner": SYSTEM_PROGRAM,
        "lamports": lamports,
        "data": ["", "base64"],
    }))
}

pub(crate) fn token_program_account() -> Value {
    token_account(RECORDED, USDC_MINT, 0)
}

pub(crate) fn missing_account() -> Value {
    contextual(&Value::Null)
}

pub(crate) fn simulation(units: u64) -> Value {
    contextual(&json!({ "err": Value::Null, "unitsConsumed": units, "logs": [] }))
}

pub(crate) fn token_account(owner: &str, mint: &str, amount: u64) -> Value {
    token_account_in(owner, mint, amount, TokenState::default())
}

pub(crate) fn token_account_in(owner: &str, mint: &str, amount: u64, state: TokenState) -> Value {
    let token = SOLANA_TOKEN_IDS
        .into_iter()
        .find(|token| token.contract() == mint)
        .expect("a mint this build carries");
    let program = token_program(token);
    held_account(owner, mint, program, amount, state)
}

pub(crate) fn held_account(
    owner: &str,
    mint: &str,
    program: Pubkey,
    amount: u64,
    state: TokenState,
) -> Value {
    let data = token_account_data(&program, &pubkey(mint), &pubkey(owner), amount, state);
    contextual(&json!({
        "lamports": 2_039_280,
        "data": [BASE64.encode(&data), "base64"],
        "owner": program.to_string(),
        "executable": false,
        "space": data.len(),
    }))
}

pub(crate) fn stock_usdc(node: &FakeNode, amount: u64, should_create: bool) {
    stock_token(node, TokenId::UsdcSpl, amount, should_create);
}

pub(crate) fn stock_token(node: &FakeNode, token: TokenId, amount: u64, should_create: bool) {
    let source = token_account_address(OWNER, token);
    let destination = token_account_address(PEER, token);
    node.at(
        Method::GetAccountInfo,
        &source,
        Answer::ok(&token_account(OWNER, token.contract(), amount)),
    );
    node.at(
        Method::GetAccountInfo,
        &destination,
        if should_create {
            Answer::ok(&missing_account())
        } else {
            Answer::ok(&token_account(PEER, token.contract(), 0))
        },
    );
    if is_token_2022(token) {
        let mint = recorded_mint(token.coin().as_str());
        node.at(Method::GetAccountInfo, token.contract(), Answer::ok(&mint));
    }
}

pub(crate) fn recorded_mint(name: &str) -> Value {
    let recorded: Value = serde_json::from_str(include_str!("../../fixtures/mints.json"))
        .expect("the recorded mints are json");
    let mut mint = recorded.get(name).expect("a recorded mint").clone();
    // The recordings leave the balance out.
    mint["lamports"] = json!(1);
    contextual(&mint)
}

pub(crate) fn statuses(rows: &[Option<(u64, &str, bool)>]) -> Value {
    let value: Vec<Value> = rows
        .iter()
        .map(|row| match *row {
            None => Value::Null,
            Some((slot, level, is_failed)) => json!({
                "slot": slot,
                "confirmations": Value::Null,
                "confirmationStatus": level,
                "err": if is_failed { json!({"InstructionError": [0, {"Custom": 1}]}) } else { Value::Null },
            }),
        })
        .collect();
    contextual(&Value::Array(value))
}

pub(crate) fn detail(details: &[TxDetail], label: &str) -> Option<String> {
    details.iter().find(|row| row.label == label).map(|row| row.value.clone())
}

pub(crate) fn warns(warnings: &[TxWarning], kind: TxWarningKind) -> bool {
    warnings.iter().any(|warning| warning.kind == kind)
}

/// Parses the wire bytes with wincode rather than the encoder under test.
pub(crate) async fn signed(harness: &Harness, request: &TxRequest) -> VersionedTransaction {
    let unsigned = harness.adapter.build_tx(request).await.expect("the request builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).expect("the owner signs");
    wire(&signed)
}

pub(crate) async fn sent(harness: &Harness, request: &TxRequest) -> SignedTx {
    let unsigned = harness.adapter.build_tx(request).await.expect("the request builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[owner_key()]).expect("the owner signs");
    harness.node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
    harness.adapter.broadcast(&signed).await.expect("the node takes the bytes");
    signed
}

pub(crate) fn wire(signed: &SignedTx) -> VersionedTransaction {
    wincode::deserialize_exact(signed.raw.as_bytes()).expect("the wire bytes are a transaction")
}

pub(crate) fn instructions(transaction: &VersionedTransaction) -> Vec<(String, String)> {
    let keys = transaction.message.static_account_keys();
    transaction
        .message
        .instructions()
        .iter()
        .map(|instruction| {
            let program = keys[usize::from(instruction.program_id_index)];
            (program.to_string(), hex::encode(&instruction.data))
        })
        .collect()
}

pub(crate) fn accounts_of(transaction: &VersionedTransaction, index: usize) -> Vec<String> {
    let keys = transaction.message.static_account_keys();
    transaction.message.instructions()[index]
        .accounts
        .iter()
        .map(|at| keys[usize::from(*at)].to_string())
        .collect()
}

pub(crate) fn vector(path: &[&str]) -> String {
    let root: Value = serde_json::from_str(VECTORS).expect("the vector file is json");
    let mut node = &root;
    for key in path {
        node = node.get(key).expect("the vector file has the path");
    }
    node.as_str().map_or_else(|| node.to_string(), str::to_owned)
}

pub(crate) fn vector_number(path: &[&str]) -> u64 {
    vector(path).parse().expect("the vector is a number")
}
