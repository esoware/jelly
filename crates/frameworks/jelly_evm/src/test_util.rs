use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alloy::primitives::Address;
use async_trait::async_trait;
use jelly_core::{
    BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, Clock, Deadline,
    KeyService, SecretText, SystemClock,
    test_util::{FakeEventSink, MemoryPinStore, WatchedAddressBuilder, build_request, endpoint},
};
use jelly_net::{
    NetError, Network,
    test_util::{LoopbackHttp, ServedRequest},
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::address::EvmCodec;
use crate::entry::EvmEntry;
use crate::error::EvmError;
use crate::etherscan;
use crate::history::{HistoryApi, HistoryPage, InternalRow, NativeRow, TokenRow};
use crate::params::EvmParams;

/// The address the all-abandon test phrase derives at `m/44'/60'/0'/0/0`.
pub const PAYEE: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";

#[derive(Debug, Deserialize)]
pub struct Vectors {
    pub phrase: String,
    pub secret_path: String,
    pub secret: String,
    pub derived: Vec<Derived>,
}

#[derive(Debug, Deserialize)]
pub struct Derived {
    pub path: String,
    pub address: String,
}

pub fn build_request_with_key(chain: ChainId, etherscan_key: &str) -> BuildRequest {
    BuildRequest {
        api_keys: BTreeMap::from([(
            KeyService::Etherscan,
            SecretText::new(etherscan_key.to_owned()),
        )]),
        ..build_request(&[chain])
    }
}

#[derive(Debug, Default)]
pub struct FakeHistory {
    native: Mutex<Vec<NativeRow>>,
    tokens: Mutex<Vec<TokenRow>>,
    internal: Mutex<Vec<InternalRow>>,
    is_truncated: AtomicBool,
    is_failing: AtomicBool,
    refusal: Mutex<Option<String>>,
    reads: Mutex<Vec<(Address, u64)>>,
    internal_reads: Mutex<Vec<(Address, u64)>>,
}

impl FakeHistory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn serve(&self, native_body: &str, token_body: &str) {
        *self.native.lock() = etherscan::read_page(native_body).expect("a native page").rows;
        *self.tokens.lock() = etherscan::read_page(token_body).expect("a token page").rows;
    }

    pub fn serve_internal(&self, body: &str) {
        *self.internal.lock() = etherscan::read_page(body).expect("an internal page").rows;
    }

    pub fn truncate(&self) -> &Self {
        self.is_truncated.store(true, Ordering::SeqCst);
        self
    }

    pub fn fail(&self) -> &Self {
        self.is_failing.store(true, Ordering::SeqCst);
        self
    }

    pub fn refuse(&self, body: &str) -> &Self {
        *self.refusal.lock() = Some(body.to_owned());
        self
    }

    pub fn reads(&self) -> Vec<(Address, u64)> {
        self.reads.lock().clone()
    }

    pub fn internal_reads(&self) -> Vec<(Address, u64)> {
        self.internal_reads.lock().clone()
    }

    fn read(&self, owner: Address, start_block: u64) -> Result<(), EvmError> {
        self.reads.lock().push((owner, start_block));
        self.answer()
    }

    fn answer(&self) -> Result<(), EvmError> {
        if self.is_failing.load(Ordering::SeqCst) {
            return Err(EvmError::Net(NetError::protocol(&endpoint(), "down")));
        }
        if let Some(body) = self.refusal.lock().as_deref() {
            return Err(etherscan::read_page::<NativeRow>(body).expect_err("a refusal body"));
        }
        Ok(())
    }

    fn page<T>(&self, rows: Vec<T>) -> HistoryPage<T> {
        if self.is_truncated.load(Ordering::SeqCst) {
            HistoryPage::truncated(rows)
        } else {
            HistoryPage::complete(rows)
        }
    }
}

#[async_trait]
impl HistoryApi for FakeHistory {
    async fn native(
        &self,
        address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<NativeRow>, EvmError> {
        self.read(address, start_block)?;
        Ok(self.page(self.native.lock().clone()))
    }

    async fn tokens(
        &self,
        address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<TokenRow>, EvmError> {
        self.read(address, start_block)?;
        Ok(self.page(self.tokens.lock().clone()))
    }

    async fn internal(
        &self,
        address: Address,
        start_block: u64,
        _deadline: Deadline,
        _clock: &dyn Clock,
    ) -> Result<HistoryPage<InternalRow>, EvmError> {
        self.internal_reads.lock().push((address, start_block));
        self.answer()?;
        Ok(HistoryPage::complete(self.internal.lock().clone()))
    }
}

/// A native payment, spelled as a history service spells it.
#[derive(Debug, Clone, Copy)]
pub struct ListedPayment {
    pub txid: &'static str,
    pub block: u64,
    pub timestamp: &'static str,
    pub from: &'static str,
    pub to: &'static str,
    pub value: &'static str,
    pub gas_price: &'static str,
}

impl ListedPayment {
    /// Answers as Routescan does, which leaves out what is below `startblock`.
    fn history(&self, request: &ServedRequest) -> Value {
        let param = |name: &str| {
            request
                .head
                .split(['?', '&', ' '])
                .find_map(|pair| pair.strip_prefix(name))
                .expect("every history request names it")
        };
        let start: u64 = param("startblock=").parse().expect("a block height");
        if param("action=") != "txlist" || start > self.block {
            return json!([]);
        }
        json!([{
            "blockNumber": self.block.to_string(),
            "timeStamp": self.timestamp,
            "hash": self.txid,
            "from": self.from,
            "to": self.to,
            "value": self.value,
            "gasUsed": "21000",
            "gasPrice": self.gas_price,
            "isError": "0",
        }])
    }
}

fn node_answer(call: &Value, chain_id: u64, tip: u64) -> Value {
    let result = match call["method"].as_str().expect("a method name") {
        "eth_chainId" => format!("{chain_id:#x}"),
        "eth_blockNumber" => format!("{tip:#x}"),
        // No Multicall3, so the balances come in a batch.
        "eth_call" => "0x".to_owned(),
        _ => "0x1".to_owned(),
    };
    json!({ "jsonrpc": "2.0", "id": call["id"], "result": result })
}

/// Syncs `payment.to` once, on a network at `tip` whose history service lists only `payment`.
pub async fn assert_one_pass_lists(
    spec: &'static ChainSpec,
    params: &'static EvmParams,
    build: impl AsyncFn(&Network, &BuildRequest) -> Result<Arc<dyn ChainAdapter>, BuildError>,
    tip: u64,
    payment: ListedPayment,
) {
    let rpc = LoopbackHttp::start(move |request| {
        let asked: Value = serde_json::from_str(&request.body).expect("a json-rpc request");
        let answer = |call: &Value| node_answer(call, params.chain_id, tip);
        let body: Value = asked
            .as_array()
            .map_or_else(|| answer(&asked), |calls| calls.iter().map(answer).collect());
        ("200 OK", body.to_string())
    })
    .await
    .expect("a loopback node");
    let history = LoopbackHttp::start(move |request| {
        let rows = payment.history(request);
        ("200 OK", json!({ "status": "1", "message": "OK", "result": rows }).to_string())
    })
    .await
    .expect("a loopback history service");
    let endpoints = json!({
        "chain": spec.chain,
        "endpoints": [
            { "url": rpc.url(), "transport": "http_jsonrpc" },
            { "url": history.url(), "transport": "history_api" },
        ],
    });
    let entry: &dyn ChainEntry = Box::leak(Box::new(EvmEntry {
        spec,
        params,
        codec: Box::leak(Box::new(EvmCodec::new(spec.chain))),
        default_endpoints: endpoints.to_string().leak(),
    }));
    let network = Network::start(
        Arc::new(SystemClock),
        Arc::new(MemoryPinStore::new()),
        None,
        Box::leak(Box::new([entry])),
    )
    .expect("a network with no proxy starts");
    let request = build_request_with_key(spec.chain, "");
    let adapter = build(&network, &request).await.expect("the adapter builds");
    let watched = WatchedAddressBuilder::new(1, spec.chain, payment.to).build();
    adapter.set_watch_set(&[watched]).await.expect("the payee is watched");

    let events = FakeEventSink::new();
    let deadline = SystemClock.deadline_in(Duration::from_secs(30));
    let progress = adapter.sync(deadline, &events).await.expect("a pass");

    assert!(progress.is_history_complete, "one pass should read the whole history: {progress:?}");
    let txids: Vec<String> =
        events.records().iter().map(|record| record.txid.value().to_owned()).collect();
    assert_eq!(txids, [payment.txid], "the history should hold the payment the service lists");
}
