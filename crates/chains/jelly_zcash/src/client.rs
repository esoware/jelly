use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jelly_core::Clock;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use zcash_primitives::transaction::{Transaction, TxVersion, coinbase::is_coinbase};
use zcash_protocol::{
    consensus::BranchId,
    value::{MAX_MONEY, Zatoshis},
};
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::address::{CODEC, is_pay_to_pubkey, script};
use crate::config::{branch_at, is_mainnet_status};
use crate::error::ZcashError;
use crate::node::ZcashNode;
use crate::payload::{Utxo, hash_bytes, txid_text};
use crate::route::Route;
use crate::sign;
use crate::state::States;
use crate::zat::{add, zatoshis};

const MAX_INDEXER_LAG_BLOCKS: u32 = 10;
const MAX_DECODED_TXS: usize = 5_000;
const SINGLE_READS: usize = 2;
const MAX_FUNDING_PAGES: usize = 10;
// Zcash targets a block every 75 seconds, so an hour-old tip means a stale endpoint. The
// lead allows for a local clock that runs behind.
const MAX_NODE_LAG_SECONDS: i64 = 3_600;
const MAX_NODE_LEAD_SECONDS: i64 = 120;
const MAX_HISTORY_PAGES: u32 = 10_000;
const MAX_UNSPENT_ROWS: usize = 100_000;

pub(crate) type TxCache = BTreeMap<String, TxInfo>;

#[derive(Debug)]
pub(crate) struct ZcashClient {
    node: Arc<dyn ZcashNode>,
    /// Checked against their ids, so a coin's value comes from here without another read.
    decoded: Mutex<BTreeMap<String, Arc<Funding>>>,
}

#[derive(Debug)]
struct Funding {
    legacy_outputs: Vec<TxOut<Zatoshis>>,
    is_coinbase: bool,
}

impl Funding {
    fn of(tx: &Transaction) -> Arc<Self> {
        Arc::new(Self {
            legacy_outputs: tx.transparent_bundle().map_or_default(|bundle| bundle.vout().to_vec()),
            is_coinbase: is_coinbase(tx),
        })
    }
}

#[derive(Debug)]
pub(crate) struct Tip {
    pub(crate) height: u32,
    pub(crate) hash: String,
}

struct Status {
    tip: Tip,
    backend_height: u32,
    next_branch: Option<String>,
}

#[derive(Debug)]
pub(crate) struct SigningTip {
    pub(crate) height: u32,
    pub(crate) branch: BranchId,
}

#[derive(Debug, Clone)]
pub(crate) struct TxInfo {
    pub(crate) tx: Arc<Transaction>,
    pub(crate) height: Option<u32>,
    pub(crate) block_unix_secs: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddressPage {
    page: u32,
    total_pages: u32,
    address: String,
    balance: String,
    unconfirmed_balance: String,
    txs: u64,
    unconfirmed_txs: u64,
    #[serde(default)]
    txids: Vec<String>,
}

/// Every page of one unchanged history repeats these.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    balance: String,
    unconfirmed_balance: String,
    txs: u64,
    unconfirmed_txs: u64,
}

#[derive(Debug)]
pub(crate) struct History {
    snapshot: Snapshot,
    total_pages: u32,
    pub(crate) balance_zat: u64,
    pub(crate) txids: Vec<String>,
}

impl History {
    pub(crate) fn is_same_snapshot(&self, other: &Self) -> bool {
        self.snapshot == other.snapshot
    }
}

#[derive(Debug, Deserialize)]
struct Unspent {
    txid: String,
    vout: u32,
    value: String,
    confirmations: Option<u32>,
}

#[derive(Debug)]
pub(crate) struct Coins {
    pub(crate) spendable: Vec<Utxo>,
    /// Paid by someone else and still in the mempool, where the payment can expire.
    pub(crate) unconfirmed_zat: u64,
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ZcashError> {
    serde_json::from_value(value).map_err(|_| ZcashError::Protocol)
}

fn decimal_zat(text: &str) -> Result<u64, ZcashError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ZcashError::Protocol);
    }
    text.parse::<u64>().ok().filter(|value| *value <= MAX_MONEY).ok_or(ZcashError::Protocol)
}

fn tx_info(result: &Value, txid: &str) -> Result<TxInfo, ZcashError> {
    let raw = result.get("hex").and_then(Value::as_str).ok_or(ZcashError::Protocol)?;
    let tx = sign::decode(&hex::decode(raw).map_err(|_| ZcashError::Protocol)?)?;
    if tx.txid().to_string() != txid || result.get("txid").and_then(Value::as_str) != Some(txid) {
        return Err(ZcashError::Protocol);
    }
    let confirmations =
        result.get("confirmations").and_then(Value::as_u64).ok_or(ZcashError::Protocol)?;
    let height = if confirmations == 0 {
        None
    } else {
        Some(
            result
                .get("blockHeight")
                .and_then(Value::as_u64)
                .and_then(|height| u32::try_from(height).ok())
                .filter(|height| *height > 0)
                .ok_or(ZcashError::Protocol)?,
        )
    };
    let block_unix_secs =
        result.get("blockTime").and_then(Value::as_i64).filter(|unix_secs| *unix_secs > 0);
    Ok(TxInfo { tx: Arc::new(tx), height, block_unix_secs })
}

#[derive(Debug, Deserialize)]
struct TxsPage {
    #[serde(default)]
    transactions: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct InputRow {
    txid: Option<String>,
    /// Blockbook leaves out a zero.
    #[serde(default)]
    vout: u32,
    value: Option<String>,
    #[serde(default)]
    addresses: Vec<String>,
}

/// The raw bytes prove the transaction. What it spent is the endpoint's word, like the balance,
/// so only history uses it and a send never does.
#[derive(Debug)]
pub(crate) struct ListedTx {
    pub(crate) info: TxInfo,
    pub(crate) spent: BTreeMap<OutPoint, TxOut<Zatoshis>>,
}

impl ListedTx {
    /// `None` when the row doesn't say all that a record needs.
    fn read(row: &Value) -> Option<(String, Self)> {
        let txid = row.get("txid")?.as_str()?.to_owned();
        let info = tx_info(row, &txid).ok()?;
        let mut spent = BTreeMap::new();
        if !is_coinbase(&info.tx)
            && let Some(bundle) = info.tx.transparent_bundle()
        {
            let rows: Vec<InputRow> = serde_json::from_value(row.get("vin")?.clone()).ok()?;
            if rows.len() != bundle.vin().len() {
                return None;
            }
            for (input, row) in bundle.vin().iter().zip(rows) {
                let point = input.prevout();
                if row.txid? != txid_text(point) || row.vout != point.n() {
                    return None;
                }
                let owner = match row.addresses.as_slice() {
                    [address] => CODEC.validate(address).ok()?.into_value(),
                    _ => return None,
                };
                let value = zatoshis(decimal_zat(&row.value?).ok()?);
                spent.insert(point.clone(), TxOut::new(value, script(&owner)));
            }
        }
        Some((txid, Self { info, spent }))
    }
}

impl ZcashClient {
    pub(crate) fn new(node: Arc<dyn ZcashNode>) -> Self {
        Self { node, decoded: Mutex::default() }
    }

    /// Reads stay available through a network upgrade this build can't sign for.
    pub(crate) async fn tip(&self) -> Result<Tip, ZcashError> {
        Ok(self.status().await?.tip)
    }

    async fn status(&self) -> Result<Status, ZcashError> {
        let status = self.node.get(Route::Status).await?;
        if !is_mainnet_status(&status)
            || status.pointer("/blockbook/inSync").and_then(Value::as_bool) != Some(true)
            || status.pointer("/blockbook/initialSync").and_then(Value::as_bool) != Some(false)
            || status.pointer("/blockbook/inSyncMempool").and_then(Value::as_bool) != Some(true)
        {
            return Err(ZcashError::Invalid(
                "The Zcash endpoint is not synchronized. Try another endpoint.",
            ));
        }
        let height = status
            .pointer("/blockbook/bestHeight")
            .and_then(Value::as_u64)
            .and_then(|height| u32::try_from(height).ok())
            .ok_or(ZcashError::Protocol)?;
        let backend_height = status
            .pointer("/backend/blocks")
            .and_then(Value::as_u64)
            .and_then(|height| u32::try_from(height).ok())
            .ok_or(ZcashError::Protocol)?;
        if backend_height.checked_sub(height).is_none_or(|lag| lag > MAX_INDEXER_LAG_BLOCKS) {
            return Err(ZcashError::Invalid(
                "The Zcash indexer is catching up. Try again shortly.",
            ));
        }
        let hash = self.block_hash(height).await?;
        let next_branch = status
            .pointer("/backend/consensus/nextblock")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Status { tip: Tip { height, hash }, backend_height, next_branch })
    }

    pub(crate) async fn signing_tip(&self, clock: &dyn Clock) -> Result<SigningTip, ZcashError> {
        let Status { tip, backend_height, next_branch } = self.status().await?;
        let next_height = tip.height.checked_add(1).ok_or(ZcashError::Protocol)?;
        let branch = branch_at(next_height);
        let backend_next_height = backend_height.checked_add(1).ok_or(ZcashError::Protocol)?;
        let backend_branch = branch_at(backend_next_height);
        if next_branch != Some(format!("{:08x}", u32::from(backend_branch)))
            || !TxVersion::V5.valid_in_branch(branch)
        {
            return Err(ZcashError::Invalid(
                "This Zcash network upgrade is not supported. Update Jelly.",
            ));
        }
        if backend_branch != branch {
            return Err(ZcashError::Invalid(
                "The Zcash indexer is catching up with a network upgrade. Try again shortly.",
            ));
        }
        let block = self.node.get(Route::Block(tip.height)).await?;
        let block_unix_secs =
            block.get("time").and_then(Value::as_i64).ok_or(ZcashError::Protocol)?;
        let now_unix_secs = clock.now_secs()?;
        if block.get("hash").and_then(Value::as_str) != Some(tip.hash.as_str())
            || now_unix_secs.saturating_sub(block_unix_secs) > MAX_NODE_LAG_SECONDS
            || block_unix_secs.saturating_sub(now_unix_secs) > MAX_NODE_LEAD_SECONDS
        {
            return Err(ZcashError::Invalid(
                "The Zcash endpoint is not up to date. Try again shortly.",
            ));
        }
        Ok(SigningTip { height: tip.height, branch })
    }

    pub(crate) async fn block_hash(&self, height: u32) -> Result<String, ZcashError> {
        let result = self.node.get(Route::BlockHash(height)).await?;
        let hash = result.get("blockHash").and_then(Value::as_str).ok_or(ZcashError::Protocol)?;
        hash_bytes(hash)?;
        Ok(hash.to_owned())
    }

    pub(crate) async fn tx(&self, txid: &str, cache: &mut TxCache) -> Result<TxInfo, ZcashError> {
        if let Some(info) = cache.get(txid) {
            return Ok(info.clone());
        }
        let info = self.read_tx(txid).await?;
        cache.insert(txid.to_owned(), info.clone());
        Ok(info)
    }

    async fn read_tx(&self, txid: &str) -> Result<TxInfo, ZcashError> {
        hash_bytes(txid)?;
        let info = tx_info(&self.node.get(Route::Tx(txid)).await?, txid)?;
        self.remember([(txid, info.tx.as_ref())]);
        Ok(info)
    }

    fn remember<'a>(&self, txs: impl IntoIterator<Item = (&'a str, &'a Transaction)>) {
        let mut decoded = self.decoded.lock();
        if decoded.len() >= MAX_DECODED_TXS {
            decoded.clear();
        }
        decoded.extend(txs.into_iter().map(|(txid, tx)| (txid.to_owned(), Funding::of(tx))));
    }

    pub(crate) async fn coins(&self, address: &str, states: &States) -> Result<Coins, ZcashError> {
        let rows: Vec<Unspent> = decode(self.node.get(Route::Unspent(address)).await?)?;
        if rows.len() > MAX_UNSPENT_ROWS {
            return Err(ZcashError::Protocol);
        }
        let (unconfirmed, rows): (Vec<Unspent>, Vec<Unspent>) = rows
            .into_iter()
            .partition(|row| row.confirmations == Some(0) && !states.is_own_send(&row.txid));
        let mut unconfirmed_zat = 0;
        for row in unconfirmed {
            unconfirmed_zat = add(unconfirmed_zat, decimal_zat(&row.value)?)?;
        }
        let owned_script = script(address);
        // A page holds fifty transactions and a read takes two seconds, so past a few coins the
        // history's pages are quicker than one read per coin. What they miss is read on its own.
        for page in 1..=MAX_FUNDING_PAGES {
            let missing = {
                let decoded = self.decoded.lock();
                rows.iter().filter(|row| !decoded.contains_key(&row.txid)).count()
            };
            if missing <= SINGLE_READS
                || !self.history_txs(address, page).await.is_ok_and(|listed| !listed.is_empty())
            {
                break;
            }
        }
        let mut points = BTreeSet::new();
        let mut spendable = Vec::with_capacity(rows.len());
        for row in rows {
            if !points.insert((row.txid.clone(), row.vout)) {
                return Err(ZcashError::Protocol);
            }
            let decoded = self.decoded.lock().get(&row.txid).cloned();
            let funding = match decoded {
                Some(funding) => funding,
                None => Funding::of(&self.read_tx(&row.txid).await?.tx),
            };
            let output = usize::try_from(row.vout)
                .ok()
                .and_then(|index| funding.legacy_outputs.get(index))
                .ok_or(ZcashError::Protocol)?;
            let value_zat = decimal_zat(&row.value)?;
            let is_key_hash = output.script_pubkey() == &owned_script;
            if (!is_key_hash && !is_pay_to_pubkey(output, address))
                || u64::from(output.value()) != value_zat
            {
                return Err(ZcashError::Protocol);
            }
            // Zcash forbids transparent outputs in a transaction that spends a coinbase, and
            // every payment built here has one. A pay-to-pubkey output needs an unlocking
            // script this adapter never signs.
            if is_key_hash && !funding.is_coinbase && value_zat > 0 {
                spendable.push(Utxo {
                    txid: row.txid,
                    index: row.vout,
                    value_zat,
                    address: address.to_owned(),
                });
            }
        }
        Ok(Coins { spendable, unconfirmed_zat })
    }

    pub(crate) async fn history_page(
        &self,
        address: &str,
        page: u32,
    ) -> Result<History, ZcashError> {
        let wire: AddressPage = decode(self.node.get(Route::History { address, page }).await?)?;
        if wire.address != address || wire.page != page || wire.total_pages > MAX_HISTORY_PAGES {
            return Err(ZcashError::Protocol);
        }
        let confirmed_zat = decimal_zat(&wire.balance)?;
        let balance_zat = if let Some(negative) = wire.unconfirmed_balance.strip_prefix('-') {
            confirmed_zat.checked_sub(decimal_zat(negative)?).ok_or(ZcashError::Protocol)?
        } else {
            add(confirmed_zat, decimal_zat(&wire.unconfirmed_balance)?)?
        };
        for txid in &wire.txids {
            hash_bytes(txid)?;
        }
        Ok(History {
            snapshot: Snapshot {
                balance: wire.balance,
                unconfirmed_balance: wire.unconfirmed_balance,
                txs: wire.txs,
                unconfirmed_txs: wire.unconfirmed_txs,
            },
            total_pages: wire.total_pages,
            balance_zat,
            txids: wire.txids,
        })
    }

    pub(crate) async fn is_unused(&self, address: &str) -> Result<bool, ZcashError> {
        let History { snapshot, txids, .. } = self.history_page(address, 1).await?;
        Ok(snapshot.txs == 0 && snapshot.unconfirmed_txs == 0 && txids.is_empty())
    }

    pub(crate) async fn history(&self, address: &str) -> Result<History, ZcashError> {
        let mut merged = self.history_page(address, 1).await?;
        for page in 2..=merged.total_pages {
            let next = self.history_page(address, page).await?;
            if next.total_pages != merged.total_pages || !next.is_same_snapshot(&merged) {
                return Err(ZcashError::Protocol);
            }
            merged.txids.extend(next.txids);
        }
        let unique: BTreeSet<&str> = merged.txids.iter().map(String::as_str).collect();
        let snapshot = &merged.snapshot;
        let expected =
            snapshot.txs.checked_add(snapshot.unconfirmed_txs).ok_or(ZcashError::Protocol)?;
        if unique.len() != merged.txids.len() || unique.len() as u64 != expected {
            return Err(ZcashError::Protocol);
        }
        Ok(merged)
    }

    /// Leaves out every transaction it can't use, which the caller then reads on its own.
    pub(crate) async fn history_txs(
        &self,
        address: &str,
        page: usize,
    ) -> Result<BTreeMap<String, ListedTx>, ZcashError> {
        let wire: TxsPage = decode(self.node.get(Route::HistoryTxs { address, page }).await?)?;
        let rows: BTreeMap<String, ListedTx> =
            wire.transactions.iter().filter_map(ListedTx::read).collect();
        self.remember(rows.iter().map(|(txid, row)| (txid.as_str(), row.info.tx.as_ref())));
        Ok(rows)
    }

    pub(crate) async fn broadcast(&self, raw_hex: &str, txid: &str) -> Result<(), ZcashError> {
        if self.node.broadcast(raw_hex).await? != txid {
            return Err(ZcashError::Protocol);
        }
        Ok(())
    }
}
