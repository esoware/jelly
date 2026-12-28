use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jelly_core::{Clock, is_too_young_to_lag};
use parking_lot::Mutex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use zcash_primitives::transaction::{Transaction, TxVersion, coinbase::is_coinbase};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId, MAIN_NETWORK, pow_target_spacing},
    value::{MAX_MONEY, Zatoshis},
};
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::address::{self, is_pay_to_pubkey, script};
use crate::config::branch_at;
use crate::error::ZcashError;
use crate::node::{ZcashNode, block_hash_of};
use crate::payload::{Utxo, hash_bytes, txid_text};
use crate::route::Route;
use crate::sign;
use crate::status::Status;
use crate::zat::{add, zatoshis};

const MAX_DECODED_TXS: usize = 5_000;
// Half of the 3,000 seconds a payment lives, which is 40 blocks of 75 seconds, or 120 of 25 since
// NU7. The lead allows for a local clock that runs behind.
const MAX_NODE_LAG_SECONDS: i64 = 1_500;
const MAX_NODE_LEAD_SECONDS: i64 = 120;
const MAX_HISTORY_PAGES: u32 = 10_000;
const MAX_UNSPENT_ROWS: usize = 100_000;

pub(crate) const NOT_UP_TO_DATE: ZcashError =
    ZcashError::Invalid("The Zcash endpoint is not up to date. Try again shortly.");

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
    unix_secs: i64,
}

impl Tip {
    fn read(block: &Value, height: u32) -> Result<Self, ZcashError> {
        let hash = block_hash_of(block).ok_or(ZcashError::Protocol)?;
        hash_bytes(hash)?;
        let unix_secs = block.get("time").and_then(Value::as_i64).ok_or(ZcashError::Protocol)?;
        Ok(Self { height, hash: hash.to_owned(), unix_secs })
    }

    fn age_secs(&self, clock: &dyn Clock) -> Result<i64, ZcashError> {
        Ok(clock.now_secs()?.saturating_sub(self.unix_secs))
    }

    pub(crate) fn fresh_age_secs(&self, clock: &dyn Clock) -> Result<Option<i64>, ZcashError> {
        let age_secs = self.age_secs(clock)?;
        let is_fresh = (-MAX_NODE_LEAD_SECONDS..=MAX_NODE_LAG_SECONDS).contains(&age_secs);
        Ok(is_fresh.then_some(age_secs))
    }

    pub(crate) fn disproves(&self, seen_height: u32, fresh_age_secs: i64) -> bool {
        let next_height = BlockHeight::from_u32(self.height + 1);
        let spacing_secs = pow_target_spacing(&MAIN_NETWORK, next_height).as_secs();
        is_too_young_to_lag(
            seen_height.saturating_sub(self.height),
            fresh_age_secs,
            u32::try_from(spacing_secs).expect("a block takes minutes at most"),
        )
    }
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

impl TxInfo {
    /// A block found since the pass read its tip is left to the next pass.
    pub(crate) fn up_to(mut self, tip_height: u32) -> Self {
        self.height = self.height.filter(|height| *height <= tip_height);
        self
    }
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
    pub(crate) total_pages: u32,
    pages_read: u32,
    pub(crate) balance_zat: u64,
    pub(crate) txids: Vec<String>,
}

impl History {
    fn read(answer: &Value, address: &str, page: u32) -> Result<Self, ZcashError> {
        let wire = AddressPage::deserialize(answer).map_err(|_| ZcashError::Protocol)?;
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
        Ok(Self {
            snapshot: Snapshot {
                balance: wire.balance,
                unconfirmed_balance: wire.unconfirmed_balance,
                txs: wire.txs,
                unconfirmed_txs: wire.unconfirmed_txs,
            },
            total_pages: wire.total_pages,
            pages_read: 1,
            balance_zat,
            txids: wire.txids,
        })
    }

    pub(crate) fn is_continued_from(&self, newest: &Self) -> bool {
        self.snapshot == newest.snapshot
            && self.total_pages == newest.total_pages
            && self.txids.starts_with(&newest.txids)
    }

    pub(crate) fn next_page(&self) -> Option<u32> {
        (self.pages_read < self.total_pages).then_some(self.pages_read + 1)
    }

    pub(crate) fn extend(&mut self, next: Self) -> Result<(), ZcashError> {
        if next.total_pages != self.total_pages || next.snapshot != self.snapshot {
            return Err(ZcashError::Protocol);
        }
        self.pages_read += 1;
        self.txids.extend(next.txids);
        Ok(())
    }

    pub(crate) fn check_count(&self) -> Result<(), ZcashError> {
        let unique: BTreeSet<&str> = self.txids.iter().map(String::as_str).collect();
        let Snapshot { txs, unconfirmed_txs, .. } = self.snapshot;
        let expected = txs.checked_add(unconfirmed_txs).ok_or(ZcashError::Protocol)?;
        if unique.len() != self.txids.len() || unique.len() as u64 != expected {
            return Err(ZcashError::Protocol);
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Unspent {
    pub(crate) txid: String,
    pub(crate) vout: u32,
    value: String,
    pub(crate) confirmations: u32,
}

impl Unspent {
    pub(crate) fn value_zat(&self) -> Result<u64, ZcashError> {
        decimal_zat(&self.value)
    }
}

#[derive(Debug)]
pub(crate) enum Paid {
    KeyHash(u64),
    PubKey(u64),
    Reward(u64),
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

struct TxRow {
    raw: Vec<u8>,
    height: Option<u32>,
    block_unix_secs: Option<i64>,
}

impl TxRow {
    fn read(result: &Value, txid: &str) -> Result<Self, ZcashError> {
        let raw = result.get("hex").and_then(Value::as_str).ok_or(ZcashError::Protocol)?;
        let raw = hex::decode(raw).map_err(|_| ZcashError::Protocol)?;
        if result.get("txid").and_then(Value::as_str) != Some(txid) {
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
        Ok(Self { raw, height, block_unix_secs })
    }
}

fn tx_info(result: &Value, txid: &str) -> Result<TxInfo, ZcashError> {
    let TxRow { raw, height, block_unix_secs } = TxRow::read(result, txid)?;
    let tx = sign::decode(&raw)?;
    if tx.txid().to_string() != txid {
        return Err(ZcashError::Protocol);
    }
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
                    [address] => address::validate(address).ok()?.into_value(),
                    _ => return None,
                };
                let value = zatoshis(decimal_zat(&row.value?).ok()?);
                spent.insert(point.clone(), TxOut::new(value, script(&owner)));
            }
        }
        Some((txid, Self { info, spent }))
    }
}

/// Whether an answer says what `route` asks for, so the pool can ask another endpoint. A transaction
/// this build can't decode is no fault of the endpoint.
pub(crate) fn is_readable(route: Route<'_>, answer: &Value) -> bool {
    match route {
        Route::Status => true,
        Route::BlockHash(_) => answer
            .get("blockHash")
            .and_then(Value::as_str)
            .is_some_and(|hash| hash_bytes(hash).is_ok()),
        Route::Block(height) => Tip::read(answer, height).is_ok(),
        Route::Tx(txid) => TxRow::read(answer, txid).is_ok_and(|row| {
            sign::decode(&row.raw).map_or(true, |tx| tx.txid().to_string() == txid)
        }),
        Route::Unspent(_) => Vec::<Unspent>::deserialize(answer).is_ok(),
        Route::History { address, page } => {
            History::read(answer, address, page).is_ok_and(|history| {
                let is_only_page = page == 1 && history.next_page().is_none();
                !is_only_page || history.check_count().is_ok()
            })
        }
        Route::HistoryTxs { .. } => TxsPage::deserialize(answer).is_ok(),
    }
}

impl ZcashClient {
    pub(crate) fn new(node: Arc<dyn ZcashNode>) -> Self {
        Self { node, decoded: Mutex::default() }
    }

    pub(crate) fn expect_height(&self, height: u32) {
        self.node.expect_height(height);
    }

    async fn status(&self) -> Result<Status, ZcashError> {
        Status::read(&self.node.get(Route::Status).await?)
    }

    async fn tip_at(&self, height: u32) -> Result<Tip, ZcashError> {
        Tip::read(&self.node.get(Route::Block(height)).await?, height)
    }

    /// Looks past an endpoint stuck on an old block, once for each endpoint. Settles for the newest
    /// block found, since every endpoint can be behind, or the local clock ahead.
    async fn newest(&self, clock: &dyn Clock) -> Result<(Status, Tip), ZcashError> {
        let status = self.status().await?;
        let tip = self.tip_at(status.height).await?;
        let mut newest = (status, tip);
        for _ in 0..self.node.endpoint_count() {
            let (_, tip) = &newest;
            if tip.age_secs(clock)? <= MAX_NODE_LAG_SECONDS {
                break;
            }
            self.node.expect_height(tip.height + 1);
            let status = self.status().await?;
            if status.height <= tip.height {
                break;
            }
            let Ok(tip) = self.tip_at(status.height).await else {
                break;
            };
            newest = (status, tip);
        }
        self.node.expect_height(newest.1.height);
        Ok(newest)
    }

    /// Reads stay available through a network upgrade this build can't sign for.
    pub(crate) async fn tip(&self, clock: &dyn Clock) -> Result<Tip, ZcashError> {
        self.newest(clock).await.map(|(_, tip)| tip)
    }

    pub(crate) async fn signing_tip(&self, clock: &dyn Clock) -> Result<SigningTip, ZcashError> {
        let (status, tip) = self.newest(clock).await?;
        if tip.fresh_age_secs(clock)?.is_none() {
            return Err(ZcashError::Invalid(
                "The newest Zcash block your endpoints report does not match this computer's \
                 clock. Check the clock, or try another endpoint.",
            ));
        }
        let Status { height, backend_height, next_branch } = status;
        let branch = branch_at(height + 1);
        let backend_branch = branch_at(backend_height + 1);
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
        Ok(SigningTip { height, branch })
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

    pub(crate) async fn read_tx(&self, txid: &str) -> Result<TxInfo, ZcashError> {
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

    pub(crate) async fn unspent(&self, address: &str) -> Result<Vec<Unspent>, ZcashError> {
        let rows: Vec<Unspent> = decode(self.node.get(Route::Unspent(address)).await?)?;
        if rows.len() > MAX_UNSPENT_ROWS {
            return Err(ZcashError::Protocol);
        }
        Ok(rows)
    }

    pub(crate) fn has_decoded(&self, txid: &str) -> bool {
        self.decoded.lock().contains_key(txid)
    }

    /// What the transaction that paid `coin` says of it, or `None` while that is unread.
    pub(crate) fn paid(&self, coin: &Utxo) -> Result<Option<Paid>, ZcashError> {
        let Some(funding) = self.decoded.lock().get(&coin.txid).cloned() else {
            return Ok(None);
        };
        let output = usize::try_from(coin.index)
            .ok()
            .and_then(|index| funding.legacy_outputs.get(index))
            .ok_or(ZcashError::Protocol)?;
        let is_key_hash = output.script_pubkey() == &script(&coin.address);
        if !is_key_hash && !is_pay_to_pubkey(output, &coin.address) {
            return Err(ZcashError::Protocol);
        }
        let value_zat = u64::from(output.value());
        Ok(Some(if funding.is_coinbase {
            Paid::Reward(value_zat)
        } else if is_key_hash {
            Paid::KeyHash(value_zat)
        } else {
            Paid::PubKey(value_zat)
        }))
    }

    pub(crate) async fn history_page(
        &self,
        address: &str,
        page: u32,
    ) -> Result<History, ZcashError> {
        History::read(&self.node.get(Route::History { address, page }).await?, address, page)
    }

    pub(crate) async fn is_unused(&self, address: &str) -> Result<bool, ZcashError> {
        let History { snapshot, txids, .. } = self.history_page(address, 1).await?;
        Ok(snapshot.txs == 0 && snapshot.unconfirmed_txs == 0 && txids.is_empty())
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

    pub(crate) async fn rebroadcast(&self, raw_hex: &str) -> Result<(), ZcashError> {
        self.node.rebroadcast(raw_hex).await.map(drop)
    }

    pub(crate) async fn broadcast(&self, raw_hex: &str, txid: &str) -> Result<(), ZcashError> {
        if self.node.broadcast(raw_hex).await? != txid {
            return Err(ZcashError::Protocol);
        }
        Ok(())
    }
}
