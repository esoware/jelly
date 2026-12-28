//! A script matches a `Route` and an optional needle in the request. The longest needle wins,
//! and queued answers go out in order, then the last one repeats.

use jelly_core::test_util::JsonChange;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainId, ChainSyncProgress, Clock as _, CustomToken,
    Deadline, FailureKind, KeyKind, KeyMaterial, Token, TokenId, TxDetail, TxPreview, TxRecord,
    TxRequest, TxWarningKind, WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
        endpoint, key_material_of,
    },
};
use jelly_net::NetError;
use jelly_tron::{
    Answered, Request, Route, TronAdapter, TronConfig, TronError, TronNode,
    test_util::{OWNER, RECIPIENT, TRX_OWNER, account_resource},
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;

pub(crate) const FRESH: &str = "TEpPGH6bFVgD7J4tnGfFqAstxTS3e6bPiF";
/// The account `token_page1.json` was recorded for.
pub(crate) const TOKEN_HISTORY: &str = "TBdQCi6AvGhCNk17Pmhqx9eoXMRFqEBiqo";

pub(crate) const USDT_ORIGIN: &str = "THPvaUhoh2Qn2y9THCZML3H815hhFhn5YC";

const BODY_BYTES: usize = 21;

/// Encoded by `bs58`, not by the code under test.
pub(crate) fn canonical(value: &str) -> String {
    let body: [u8; BODY_BYTES] =
        hex::decode(value).expect("a hex body").try_into().expect("a 21-byte body");
    bs58::encode(body).with_check().into_string()
}

/// Decoded by `bs58`, not by the code under test.
pub(crate) fn body_of(address: &str) -> [u8; BODY_BYTES] {
    let decoded = bs58::decode(address).with_check(None).into_vec().expect("a T address");
    decoded.try_into().expect("a 21-byte body")
}

/// Read by hand, since the crate's decoder is under test.
pub(crate) fn transfer_arguments(calldata: &[u8]) -> ([u8; BODY_BYTES], u128) {
    let mut body = [0x41; BODY_BYTES];
    body[1..].copy_from_slice(&calldata[16..36]);
    let amount = u128::from_be_bytes(calldata[52..68].try_into().expect("sixteen bytes"));
    (body, amount)
}

pub(crate) const TRX: AssetId = AssetId::Native(ChainId::Tron);
pub(crate) const USDT_ASSET: AssetId = AssetId::Token(Token::Listed(TokenId::UsdtTrc20));

pub(crate) const HISTORY_SWEEP: Duration = Duration::from_secs(600);

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/", $name, ".json"))
    };
}
pub(crate) use fixture;

pub(crate) fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

pub(crate) fn number(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

#[derive(Debug, Deserialize)]
pub(crate) struct Recorded {
    pub(crate) raw_data_hex: String,
    #[serde(rename = "txID")]
    pub(crate) txid: String,
    pub(crate) raw_data: RecordedRaw,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedRaw {
    pub(crate) expiration: i64,
    pub(crate) timestamp: i64,
    pub(crate) fee_limit: i64,
    pub(crate) contract: [RecordedContract; 1],
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedContract {
    pub(crate) parameter: RecordedParameter,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedParameter {
    pub(crate) value: RecordedValue,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedValue {
    pub(crate) owner_address: String,
    pub(crate) data: Option<String>,
}

pub(crate) fn recorded(fixture: &str) -> Recorded {
    serde_json::from_str(fixture).expect("a recorded transaction")
}

impl Recorded {
    pub(crate) const fn value(&self) -> &RecordedValue {
        let [contract] = &self.raw_data.contract;
        &contract.parameter.value
    }

    pub(crate) fn window(&self) -> Duration {
        let millis = self.raw_data.expiration - self.raw_data.timestamp;
        Duration::from_millis(u64::try_from(millis).expect("an expiration after the timestamp"))
    }
}

pub(crate) fn key_material(secret: [u8; 32]) -> KeyMaterial {
    key_material_of(KeyKind::Secp256k1, secret.to_vec())
}

pub(crate) fn watched(id: i64, address: &str) -> WatchedAddress {
    WatchedAddressBuilder::new(id, ChainId::Tron, address).build()
}

pub(crate) fn request(asset: AssetId, to: &str, amount: u128) -> TxRequest {
    TxRequestBuilder::new(1, to, asset, Amount::from_base_units(amount)).build()
}

pub(crate) fn send_max(asset: AssetId, to: &str) -> TxRequest {
    TxRequestBuilder::new(1, to, asset, Amount::ZERO).send_max().build()
}

#[derive(Debug, Clone)]
pub(crate) enum Answer {
    Body(String),
    Status(u16),
    Transport,
    /// No endpoint is up.
    Unreachable,
    /// The bytes left, and no answer came back.
    Lost,
}

impl Answer {
    pub(crate) fn body(text: &str) -> Self {
        Self::Body(text.to_owned())
    }

    fn reply(self, route: Route) -> Result<Answered, TronError> {
        match self {
            Self::Body(text) => Ok(Answered::new(endpoint(), route, text)),
            Self::Status(status) => {
                Err(TronError::Net(NetError::Status { endpoint: endpoint(), status }))
            }
            Self::Transport => Err(TronError::Net(NetError::endpoint(
                &endpoint(),
                FailureKind::Connect,
                io::Error::other("refused"),
            ))),
            Self::Unreachable => {
                Err(TronError::Net(NetError::NoEndpoints { chain: ChainId::Tron }))
            }
            Self::Lost => Err(TronError::Net(NetError::Timeout {
                endpoint: endpoint(),
                elapsed_millis: 15_000,
            })),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Call {
    pub(crate) route: Route,
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) body: Option<String>,
}

#[derive(Debug)]
struct Script {
    route: Route,
    needle: String,
    queue: VecDeque<Answer>,
}

#[derive(Debug, Default)]
struct State {
    scripts: Vec<Script>,
    calls: Vec<Call>,
    change: Option<JsonChange>,
}

#[derive(Debug, Default)]
pub(crate) struct FakeNode {
    state: Mutex<State>,
}

impl FakeNode {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn on(self: &Arc<Self>, route: Route, answer: Answer) -> Arc<Self> {
        self.on_matching(route, "", answer)
    }

    pub(crate) fn always(self: &Arc<Self>, route: Route, answer: Answer) -> Arc<Self> {
        self.state.lock().scripts.retain(|script| script.route != route);
        self.on(route, answer)
    }

    pub(crate) fn on_matching(
        self: &Arc<Self>,
        route: Route,
        needle: &str,
        answer: Answer,
    ) -> Arc<Self> {
        let mut state = self.state.lock();
        match state
            .scripts
            .iter_mut()
            .find(|script| script.route == route && script.needle == needle)
        {
            Some(script) => script.queue.push_back(answer),
            None => state.scripts.push(Script {
                route,
                needle: needle.to_owned(),
                queue: VecDeque::from([answer]),
            }),
        }
        drop(state);
        Arc::clone(self)
    }

    pub(crate) fn change_answer(&self, change: JsonChange) {
        self.state.lock().change = Some(change);
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.state.lock().calls.clone()
    }

    pub(crate) fn count(&self, route: Route) -> usize {
        self.calls().iter().filter(|call| call.route == route).count()
    }

    pub(crate) fn last_body(&self, route: Route) -> Option<String> {
        let call = self.calls().into_iter().rfind(|call| call.route == route)?;
        call.body
    }

    pub(crate) fn forget_calls(&self) {
        self.state.lock().calls.clear();
    }

    /// An unscripted request panics, since an error could pass for the failure a test expects.
    fn dispatch(&self, request: &Request) -> Answer {
        let route = request.route();
        let haystack = format!(
            "{} {} {}",
            request.path(),
            request.query(),
            request.body().unwrap_or_default()
        );
        let mut state = self.state.lock();
        state.calls.push(Call {
            route,
            path: request.path().to_owned(),
            query: request.query().to_owned(),
            body: request.body().map(ToOwned::to_owned),
        });
        let script = state
            .scripts
            .iter_mut()
            .filter(|script| script.route == route && haystack.contains(&script.needle))
            .max_by_key(|script| script.needle.len())
            .unwrap_or_else(|| panic!("no script for {route} at {}", request.path()));
        let answer = if script.queue.len() > 1 {
            script.queue.pop_front()
        } else {
            script.queue.front().cloned()
        };
        let answer = answer.expect("every script holds an answer");
        if let Answer::Body(text) = &answer
            && state.change.is_some()
        {
            let answer = serde_json::from_str(text).expect("a scripted answer is json");
            return Answer::Body(JsonChange::answer(&mut state.change, answer).to_string());
        }
        answer
    }
}

#[async_trait]
impl TronNode for FakeNode {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        self.dispatch(request).reply(request.route())
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        match self.dispatch(preferred).reply(preferred.route()) {
            Err(TronError::Net(NetError::Status { status: 404 | 405, .. })) => {
                self.dispatch(fallback).reply(fallback.route())
            }
            other => other,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Harness {
    pub(crate) fake: Arc<FakeNode>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) adapter: TronAdapter,
}

impl Harness {
    pub(crate) fn new(fake: &Arc<FakeNode>) -> Self {
        Self::with(fake, TronConfig::default())
    }

    pub(crate) fn with(fake: &Arc<FakeNode>, config: TronConfig) -> Self {
        Self::carrying(&[], fake, config, Arc::new(MemoryCursorStore::new()))
    }

    pub(crate) fn carrying(
        tokens: &[CustomToken],
        fake: &Arc<FakeNode>,
        config: TronConfig,
        cursors: Arc<MemoryCursorStore>,
    ) -> Self {
        let clock = Arc::new(clock_at_head());
        let adapter = TronAdapter::new(
            Arc::<FakeNode>::clone(fake),
            Arc::<MemoryCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&clock),
            tokens,
        )
        .config(config);
        Self { fake: Arc::clone(fake), cursors, clock, adapter }
    }

    pub(crate) fn deadline(&self) -> Deadline {
        self.clock.deadline_in(Duration::from_secs(30))
    }
}

pub(crate) async fn ready(fake: &Arc<FakeNode>) -> Harness {
    let harness = Harness::new(fake);
    harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.expect("the watch set is admitted");
    harness
}

pub(crate) async fn watching_owner(fake: &Arc<FakeNode>, config: TronConfig) -> Harness {
    let harness = Harness::with(fake, config);
    harness
        .adapter
        .set_watch_set(&[watched(4, TRX_OWNER)])
        .await
        .expect("the watch set is admitted");
    harness
}

pub(crate) fn account(address: &str, balance_sun: u64) -> Answer {
    Answer::Body(format!(
        r#"{{"address":"{address}","balance":{balance_sun},"create_time":1542274980000}}"#
    ))
}

pub(crate) fn resources(free_used: u64, staked_limit: u64, energy_limit: u64) -> Answer {
    Answer::Body(account_resource(free_used, staked_limit, energy_limit))
}

pub(crate) fn contract(origin: &str, user_percent: u64) -> Answer {
    Answer::Body(format!(
        r#"{{"origin_address":"{origin}","consume_user_resource_percent":{user_percent},
            "origin_energy_limit":10000000}}"#
    ))
}

pub(crate) fn base(fake: &Arc<FakeNode>) -> Arc<FakeNode> {
    fake.on(Route::NowBlock, Answer::body(fixture!("now_block")))
        .on(Route::ChainParameters, Answer::body(fixture!("chain_parameters")))
        .on(Route::AccountResource, Answer::body(fixture!("account_resource")))
        .on(Route::Contract, contract(USDT_ORIGIN, 30))
        .on_matching(Route::AccountResource, USDT_ORIGIN, resources(0, 0, 0))
}

pub(crate) fn funded(balance: u64) -> Arc<FakeNode> {
    let fake = FakeNode::new();
    base(&fake)
        .on_matching(Route::Account, OWNER, account(OWNER, balance))
        .on_matching(Route::Account, RECIPIENT, account(RECIPIENT, 5_000_000))
        .on_matching(
            Route::ConstantContract,
            "balanceOf(address)",
            Answer::body(fixture!("constant_balance_of")),
        )
        .on_matching(
            Route::ConstantContract,
            "transfer(address,uint256)",
            Answer::body(fixture!("constant_transfer")),
        )
}

pub(crate) fn sender() -> Arc<FakeNode> {
    quiet_history(&funded(100_000_000)).on(Route::BroadcastHex, Answer::body(r#"{"result":true}"#))
}

pub(crate) fn quiet_history(fake: &Arc<FakeNode>) -> Arc<FakeNode> {
    fake.on(Route::NativeHistory, Answer::body(fixture!("page_empty")))
        .on(Route::TokenHistory, Answer::body(fixture!("page_empty")))
        .on(Route::InternalHistory, Answer::body(fixture!("page_empty")))
}

pub(crate) fn balances_only(address: &str) -> Arc<FakeNode> {
    let fake = FakeNode::new();
    base(&fake)
        .on_matching(Route::Account, address, account(address, 7_000_000))
        .on_matching(
            Route::ConstantContract,
            "balanceOf(address)",
            Answer::body(fixture!("constant_balance_of")),
        )
        .on(Route::InternalHistory, Answer::body(fixture!("page_empty")))
}

pub(crate) async fn pass(harness: &Harness, sink: &FakeEventSink) -> ChainSyncProgress {
    harness.adapter.sync(harness.deadline(), sink).await.expect("the pass completes")
}

/// The time of the block `now_block.json` holds.
pub(crate) const HEAD_MILLIS: i64 = 1_786_585_806_000;

pub(crate) const fn clock_at_head() -> FakeClock {
    FakeClock::new(HEAD_MILLIS.unsigned_abs())
}

/// Moves the clock on with the head [`head_after`] answers.
pub(crate) fn set_clock_after(clock: &FakeClock, secs: i64) {
    clock.set_unix_millis((HEAD_MILLIS + secs * 1_000).unsigned_abs());
}

/// The tip `now_block.json` holds, some seconds on.
pub(crate) fn head_json(secs: i64) -> String {
    format!(
        r#"{{"blockID":"000000000515a651af7c721ebc0c55d84f973b989508d8f40ba10affa980fd3e",
            "block_header":{{"raw_data":{{"number":{},"timestamp":{}}}}}}}"#,
        85_304_913 + secs / 3,
        HEAD_MILLIS + secs * 1_000
    )
}

pub(crate) fn head_after(secs: i64) -> Answer {
    Answer::Body(head_json(secs))
}

pub(crate) fn word(value: u128) -> String {
    format!("{value:064x}")
}

/// What a constant call answers.
pub(crate) fn returned(hex: &str) -> Answer {
    Answer::body(&format!(r#"{{"result":{{"result":true}},"constant_result":["{hex}"]}}"#))
}

/// A recorded page as the last one of its list.
pub(crate) fn last_page(recorded: &str) -> Answer {
    let mut page: Value = serde_json::from_str(recorded).expect("a recorded page");
    page["meta"].as_object_mut().expect("its meta").remove("fingerprint").expect("a fingerprint");
    Answer::Body(page.to_string())
}

pub(crate) fn history_page(rows: &[&str], fingerprint: Option<&str>) -> Answer {
    let next =
        fingerprint.map_or_else(String::new, |cursor| format!(r#""fingerprint":"{cursor}""#));
    Answer::body(&format!(r#"{{"data":[{}],"meta":{{{next}}}}}"#, rows.join(",")))
}

pub(crate) fn txids(reported: &[TxRecord]) -> Vec<&str> {
    reported.iter().map(|record| record.txid.value()).collect()
}

/// The block the engine keeps for a transaction.
pub(crate) fn block_kept(events: &[WalletEvent], txid: &str) -> Option<u64> {
    let mut kept = None;
    for event in events {
        if let WalletEvent::TxDetected(record) = event
            && record.txid.value() == txid
        {
            kept = record.height.value().or(kept);
        } else if let WalletEvent::TxDropped(dropped) = event
            && dropped.value() == txid
        {
            kept = None;
        }
    }
    kept
}

pub(crate) fn transfer_row(
    txid: &str,
    timestamp_millis: i64,
    from_hex: &str,
    to_hex: &str,
    sun: u64,
) -> String {
    format!(
        r#"{{"txID":"{txid}","blockNumber":85304900,"block_timestamp":{timestamp_millis},
            "ret":[{{"contractRet":"SUCCESS","fee":0}}],
            "raw_data":{{"contract":[{{"type":"TransferContract","parameter":{{"value":{{
              "amount":{sun},"owner_address":"{from_hex}","to_address":"{to_hex}"}}}}}}]}}}}"#
    )
}

pub(crate) fn detail<'a>(rows: &'a [TxDetail], label: &str) -> Option<&'a str> {
    rows.iter().find(|row| row.label == label).map(|row| row.value.as_str())
}

pub(crate) fn warned(preview: &TxPreview, kind: TxWarningKind) -> bool {
    preview.warnings.iter().any(|warning| warning.kind == kind)
}
