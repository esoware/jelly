use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainId, Clock as _, CursorScope, CursorStore,
    EndpointAttempt, EndpointLabel, FailureKind, KeyMaterial, ReservationSlot, TxRequest,
    WatchedAddress,
    test_util::{FakeClock, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder},
};
use jelly_keypair::Secp256k1Key;
use jelly_net::NetError;
use jelly_zcash::{ENTRY, Route, ZcashAdapter, ZcashError, ZcashNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use zcash_primitives::transaction::{Authorized, Transaction, TransactionData, TxVersion};
use zcash_protocol::{
    TxId,
    consensus::{BlockHeight, BranchId, MAIN_NETWORK},
    value::Zatoshis,
};
use zcash_script::script::Code;
use zcash_transparent::{
    address::Script,
    bundle::{self, Bundle, OutPoint, TxIn, TxOut},
};

pub(crate) const CHAIN: ChainId = ChainId::Zcash;
/// Trust Wallet's Zcash key vector, whose P2PKH address is `OWNER`.
pub(crate) const SECRET: &str = "2d8f68944bdbfbc0769542fba8fc2d2a3de67393334471624364c7006da2aa54";
pub(crate) const OWNER: &str = "t1Wg9uPPAfwhBWeRjtDPa5ZHNzyBx9rJVKY";
pub(crate) const RECIPIENT: &str = "t1VmmGiyjVNeCjxDZzg7vZmd99WyzVby9yC";
/// The TEX address of the same key hash as `RECIPIENT`.
pub(crate) const TEX: &str = "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte";
/// Published in librustzcash's `test_vectors.rs`, with P2PKH and Sapling receivers.
pub(crate) const UNIFIED: &str = "u1l8xunezsvhq8fgzfl7404m450nwnd76zshscn6nfys7vyz2ywyh4cc5daaq0c7q2\
                                  su5lqfh23sp7fkf3kt27ve5948mzpfdvckzaect2jtte308mkwlycj2u0eac077wu\
                                  70vqcetkxf";
pub(crate) const SCRIPT_HASH: &str = "t3RD6RFKhWSotNbPEY4Vw7Ku9QCfKkzrbBL";
pub(crate) const HEIGHT: u32 = 3_514_158;

pub(crate) fn key() -> KeyMaterial {
    ENTRY.import_key(SECRET, None).expect("the fixture key imports").material
}

fn spending(inputs: Vec<OutPoint>, script: Vec<u8>, value_zat: u64) -> Transaction {
    TransactionData::<Authorized>::from_parts(
        TxVersion::V5,
        BranchId::for_height(&MAIN_NETWORK, BlockHeight::from_u32(HEIGHT)),
        0,
        BlockHeight::from_u32(HEIGHT + 40),
        Some(Bundle::from_legacy_parts(
            inputs
                .into_iter()
                .map(|input| TxIn::from_parts(input, Script(Code(vec![0, 0])), u32::MAX))
                .collect(),
            vec![TxOut::new(
                Zatoshis::from_u64(value_zat).expect("a fixture value is within the supply"),
                Script(Code(script)),
            )],
            bundle::Authorized,
        )),
        None,
        None,
        None,
    )
    .expect("a transparent fixture has no shielded balance")
    .freeze()
    .expect("a fixture transaction is valid")
}

pub(crate) fn transaction(input: OutPoint, address: &str, value_zat: u64) -> Transaction {
    consolidation(vec![input], address, value_zat)
}

pub(crate) fn consolidation(inputs: Vec<OutPoint>, address: &str, value_zat: u64) -> Transaction {
    let script = ENTRY.script_pubkey(address).expect("a fixture address has a script");
    spending(inputs, script, value_zat)
}

pub(crate) fn pay_to_owner_pubkey(input: OutPoint, value_zat: u64) -> Transaction {
    let pubkey = Secp256k1Key::try_from(&key())
        .expect("the fixture key is a secp256k1 key")
        .public_compressed();
    let mut script = vec![33];
    script.extend_from_slice(&pubkey);
    script.push(0xac);
    spending(vec![input], script, value_zat)
}

pub(crate) fn document(tx: &Transaction, height: Option<u32>) -> Value {
    let mut raw = Vec::new();
    tx.write(&mut raw).expect("a transaction writes to a vector");
    json!({"txid":tx.txid().to_string(),"hex":hex::encode(raw),"blockHeight":height,
        "confirmations":u32::from(height.is_some()),"blockTime":1_791_729_061})
}

/// The document with the inputs Blockbook adds to it.
fn listed(transactions: &BTreeMap<String, Value>, txid: &str) -> Value {
    let mut row = transactions[txid].clone();
    let decoded = |row: &Value| {
        let raw = hex::decode(row["hex"].as_str()?).ok()?;
        Transaction::read(raw.as_slice(), BranchId::Sprout).ok()
    };
    let inputs: Vec<Value> = decoded(&row)
        .iter()
        .flat_map(|tx| tx.transparent_bundle().into_iter().flat_map(Bundle::vin))
        .filter_map(|input| {
            let point = input.prevout();
            let parent = TxId::from_bytes(*point.hash()).to_string();
            let tx = decoded(transactions.get(&parent)?)?;
            let output = tx.transparent_bundle()?.output(point.n())?.legacy()?;
            let owner = ENTRY.address_of(&output.script_pubkey().0.0)?;
            Some(json!({"txid":parent,"vout":point.n(),"addresses":[owner],
                "value":u64::from(output.value()).to_string()}))
        })
        .collect();
    row["vin"] = Value::Array(inputs);
    row
}

#[derive(Debug)]
pub(crate) struct State {
    pub(crate) height: u32,
    pub(crate) backend_lead_blocks: u32,
    /// How much the height grows with each status.
    pub(crate) rising_blocks: u32,
    pub(crate) hash: String,
    pub(crate) branch: Option<String>,
    pub(crate) is_synced: bool,
    pub(crate) block_age_secs: i64,
    pub(crate) coins: Value,
    /// Coins of addresses other than the owner's.
    pub(crate) address_coins: BTreeMap<String, Value>,
    pub(crate) transactions: BTreeMap<String, Value>,
    pub(crate) history: Vec<String>,
    /// Histories of addresses other than the owner's.
    pub(crate) address_history: BTreeMap<String, Vec<String>>,
    /// The address whose history the endpoints answer with a refusal.
    pub(crate) refused_address: Option<String>,
    pub(crate) balance: String,
    pub(crate) unconfirmed_balance: String,
    pub(crate) has_submission_error: bool,
    pub(crate) has_wrong_txid: bool,
    pub(crate) is_rate_limited: bool,
    pub(crate) page_size: usize,
    pub(crate) missing_history_count: usize,
    pub(crate) submissions: Vec<String>,
    pub(crate) history_pages: Vec<u32>,
    /// Whether a history page can carry whole transactions.
    pub(crate) has_history_txs: bool,
    pub(crate) single_reads: usize,
    pub(crate) block_hash_reads: usize,
    pub(crate) reads: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) state: Mutex<State>,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
    pub(crate) funding: Transaction,
}

impl Node {
    pub(crate) fn new() -> Arc<Self> {
        let parent = transaction(OutPoint::NULL, RECIPIENT, 1_010_000);
        let funding = transaction(OutPoint::new(*parent.txid().as_ref(), 0), OWNER, 1_000_000);
        let txid = funding.txid().to_string();
        Arc::new(Self {
            state: Mutex::new(State {
                height: HEIGHT,
                backend_lead_blocks: 0,
                rising_blocks: 0,
                hash: "ab".repeat(32),
                branch: None,
                is_synced: true,
                block_age_secs: 0,
                coins: json!([{"txid":txid,"vout":0,"value":"1000000","confirmations":6}]),
                address_coins: BTreeMap::new(),
                transactions: BTreeMap::from([
                    (parent.txid().to_string(), document(&parent, Some(HEIGHT - 10))),
                    (txid.clone(), document(&funding, Some(HEIGHT - 5))),
                ]),
                history: vec![txid],
                address_history: BTreeMap::new(),
                refused_address: None,
                balance: String::from("1000000"),
                unconfirmed_balance: String::from("0"),
                has_submission_error: false,
                has_wrong_txid: false,
                is_rate_limited: false,
                page_size: 1_000,
                missing_history_count: 0,
                submissions: Vec::new(),
                history_pages: Vec::new(),
                has_history_txs: true,
                single_reads: 0,
                block_hash_reads: 0,
                reads: Vec::new(),
            }),
            clock: Arc::new(FakeClock::default()),
            cursors: Arc::new(MemoryCursorStore::new()),
            funding,
        })
    }

    pub(crate) fn adapter_over(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> ZcashAdapter {
        ZcashAdapter::new(Arc::<Self>::clone(self), cursors, Arc::<FakeClock>::clone(&self.clock))
    }

    pub(crate) async fn adapter(self: &Arc<Self>) -> ZcashAdapter {
        let adapter = self.adapter_over(Arc::<MemoryCursorStore>::clone(&self.cursors));
        adapter.set_watch_set(&[watched()]).await.expect("the owner is watchable");
        adapter
    }

    pub(crate) fn outlast_kept_answers(&self) {
        self.clock.advance(Duration::from_secs(60));
    }
}

#[async_trait]
impl ZcashNode for Node {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let mut state = self.state.lock();
        state.reads.push(format!("{route:?}"));
        match route {
            Route::Status => {
                state.height += state.rising_blocks;
                let branch = state.branch.clone().unwrap_or_else(|| {
                    format!(
                        "{:08x}",
                        u32::from(BranchId::for_height(
                            &MAIN_NETWORK,
                            BlockHeight::from_u32(state.height + 1)
                        ))
                    )
                });
                Ok(
                    json!({"blockbook":{"coin":"Zcash","bestHeight":state.height,"inSync":state.is_synced,"initialSync":false,"inSyncMempool":true},
                    "backend":{"chain":"main","blocks":state.height + state.backend_lead_blocks,"bestBlockHash":state.hash,"consensus":{"nextblock":branch}}}),
                )
            }
            Route::BlockHash(_) => {
                state.block_hash_reads += 1;
                Ok(json!({"blockHash":state.hash}))
            }
            Route::Block(_) => Ok(
                json!({"hash":state.hash,"time":self.clock.now_secs().expect("the fake clock reads") - state.block_age_secs}),
            ),
            Route::Unspent(address) if address == OWNER => Ok(state.coins.clone()),
            Route::Unspent(address) => Ok(state
                .address_coins
                .get(address)
                .cloned()
                .unwrap_or_else(|| panic!("no coins are scripted for {address}"))),
            Route::Tx(txid) => {
                state.single_reads += 1;
                state.transactions.get(txid).cloned().ok_or(ZcashError::Protocol)
            }
            Route::HistoryTxs { .. } if !state.has_history_txs => Err(ZcashError::Protocol),
            Route::HistoryTxs { address, page } => {
                let rows: Vec<Value> = state
                    .address_history
                    .get(address)
                    .unwrap_or(&state.history)
                    .iter()
                    .skip((page - 1) * 50)
                    .take(50)
                    .map(|txid| listed(&state.transactions, txid))
                    .collect();
                Ok(json!({"page":page,"transactions":rows}))
            }
            Route::History { address, .. } if state.refused_address.as_deref() == Some(address) => {
                let endpoint = EndpointLabel::new("https", "blockbook.example", None);
                Err(NetError::protocol(&endpoint, "refused").into())
            }
            Route::History { address, page } => {
                state.history_pages.push(page);
                let history = state.address_history.get(address).unwrap_or(&state.history);
                let start = (page as usize - 1) * state.page_size;
                let ids: Vec<&String> = history.iter().skip(start).take(state.page_size).collect();
                Ok(
                    json!({"page":page,"totalPages":history.len().div_ceil(state.page_size).max(1),"address":address,
                    "balance":state.balance,"unconfirmedBalance":state.unconfirmed_balance,"txs":history.len() + state.missing_history_count,
                    "unconfirmedTxs":0,"txids":ids}),
                )
            }
        }
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        let saved = self
            .cursors
            .load_reservation(CursorScope::Address(1), ReservationSlot::ZcashSends)
            .await?
            .ok_or(ZcashError::Protocol)?;
        if !saved.with_bytes(|bytes| String::from_utf8_lossy(bytes).contains(raw_hex)) {
            return Err(ZcashError::Protocol);
        }
        let raw = hex::decode(raw_hex).map_err(|_| ZcashError::Protocol)?;
        let tx = Transaction::read(raw.as_slice(), BranchId::Sprout)
            .map_err(|_| ZcashError::Protocol)?;
        let mut state = self.state.lock();
        if state.is_rate_limited {
            let endpoint = EndpointLabel::new("https", "blockbook.example", None);
            let attempt = EndpointAttempt::new(endpoint, FailureKind::RateLimited, "rate limited");
            return Err(ZcashError::Net(NetError::AllFailed {
                chain: CHAIN,
                operation: "Zcash broadcast",
                attempts: vec![attempt],
                has_sent: false,
            }));
        }
        state.submissions.push(raw_hex.to_owned());
        if state.has_submission_error {
            return Err(ZcashError::Protocol);
        }
        if state.has_wrong_txid { Ok("00".repeat(32)) } else { Ok(tx.txid().to_string()) }
    }
}

pub(crate) fn watched() -> WatchedAddress {
    WatchedAddressBuilder::new(1, CHAIN, OWNER).build()
}

pub(crate) fn request() -> TxRequest {
    TxRequestBuilder::new(1, RECIPIENT, AssetId::Native(CHAIN), Amount::from_base_units(500_000))
        .build()
}
