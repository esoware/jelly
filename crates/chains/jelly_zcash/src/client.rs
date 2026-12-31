use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jelly_core::{Clock, ClockError, Deadline, HeldSend, is_too_young_to_lag};
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use zcash_primitives::transaction::{Transaction, TxVersion, coinbase::is_coinbase};
use zcash_protocol::{
    consensus::{BlockHeight, BranchId, MAIN_NETWORK, pow_target_spacing},
    value::{MAX_MONEY, Zatoshis},
};
use zcash_script::script::Code;
use zcash_transparent::{
    address::Script,
    bundle::{OutPoint, TxOut},
};

use crate::address::{is_pay_to_pubkey, script, script_pubkey};
use crate::config::branch_at;
use crate::error::ZcashError;
use crate::node::ZcashNode;
use crate::payload::{Utxo, hash_bytes, txid_text};
use crate::route::Route;
use crate::sign;
use crate::state::States;
use crate::status::Status;
use crate::zat::{add, zatoshis};

const MAX_DECODED_TXS: usize = 5_000;
const SINGLE_READS: usize = 2;
const MAX_FUNDING_PAGES: usize = 10;
// Half of the 3,000 seconds a payment lives, which is 40 blocks of 75 seconds, or 120 of 25 since
// NU7. The lead allows for a local clock that runs behind.
const MAX_NODE_LAG_SECONDS: i64 = 1_500;
const MAX_NODE_LEAD_SECONDS: i64 = 120;
const MAX_HISTORY_PAGES: u32 = 10_000;
const MAX_UNSPENT_ROWS: usize = 100_000;
const TIP_KEPT_SECS: u32 = 60;
const COINS_KEPT_SECS: u32 = 30;

pub(crate) const NOT_UP_TO_DATE: ZcashError =
    ZcashError::Invalid("The Zcash endpoint is not up to date. Try again shortly.");

pub(crate) type TxCache = BTreeMap<String, TxInfo>;

#[derive(Debug)]
pub(crate) struct ZcashClient {
    node: Arc<dyn ZcashNode>,
    /// Checked against their ids, so a coin's value comes from here without another read.
    decoded: Mutex<BTreeMap<String, Arc<Funding>>>,
    /// Rises when a pass finds an endpoint off, and nothing kept from before that is used again.
    generation: AtomicU64,
    kept_tip: AsyncMutex<Option<Kept<Tip>>>,
    kept_coins: AsyncMutex<KeptCoins>,
}

/// Reads are two seconds apart, so a quote and the review after it share what they read.
#[derive(Debug)]
struct Kept<T> {
    value: T,
    until: Deadline,
    /// macOS and Linux stop the monotonic clock in a suspend.
    until_unix_secs: i64,
}

impl<T> Kept<T> {
    fn new(value: T, lasts_secs: u32, clock: &dyn Clock) -> Result<Self, ClockError> {
        let until = clock.deadline_in(Duration::from_secs(u64::from(lasts_secs)));
        let until_unix_secs = clock.now_secs()?.saturating_add(i64::from(lasts_secs));
        Ok(Self { value, until, until_unix_secs })
    }

    fn is_fresh(&self, clock: &dyn Clock) -> Result<bool, ClockError> {
        Ok(!self.until.is_expired(clock) && clock.now_secs()? < self.until_unix_secs)
    }
}

/// With their confirmations.
type CoinRows = Arc<[(u32, Utxo)]>;

#[derive(Debug, Default)]
struct KeptCoins {
    /// Of the tip all the rows were read after.
    generation: u64,
    /// By address.
    rows: BTreeMap<String, Kept<CoinRows>>,
    /// Of the newest history page, by address. Once it changes, the rows are out of date.
    snapshots: BTreeMap<String, Snapshot>,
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

#[derive(Debug, Clone)]
pub(crate) struct Tip {
    pub(crate) height: u32,
    pub(crate) hash: String,
    unix_secs: i64,
    backend_height: u32,
    next_branch: Option<String>,
    /// From before the read.
    generation: u64,
}

impl Tip {
    pub(crate) fn fresh_age_secs(&self, clock: &dyn Clock) -> Result<Option<i64>, ZcashError> {
        let age_secs = clock.now_secs()?.saturating_sub(self.unix_secs);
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

    fn for_signing(&self, clock: &dyn Clock) -> Result<SigningTip, ZcashError> {
        if self.fresh_age_secs(clock)?.is_none() {
            return Err(ZcashError::Invalid(
                "The newest Zcash block does not match this computer's clock. Check the clock, or \
                 try another endpoint.",
            ));
        }
        let branch = branch_at(self.height + 1);
        let backend_branch = branch_at(self.backend_height + 1);
        if self.next_branch != Some(format!("{:08x}", u32::from(backend_branch)))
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
        Ok(SigningTip { height: self.height, branch, generation: self.generation })
    }
}

#[derive(Debug)]
pub(crate) struct SigningTip {
    pub(crate) height: u32,
    pub(crate) branch: BranchId,
    generation: u64,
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
struct Unspent {
    txid: String,
    vout: u32,
    value: String,
    confirmations: u32,
}

#[derive(Debug)]
pub(crate) struct Coins {
    /// With their confirmations. `drop_unspendable` finds those no payment can spend.
    pub(crate) listed: Vec<(u32, Utxo)>,
    /// Paid by someone else and still in the mempool, where the payment can expire.
    pub(crate) unconfirmed_zat: u64,
}

fn decode<'de, T: Deserialize<'de>>(answer: impl Deserializer<'de>) -> Result<T, ZcashError> {
    T::deserialize(answer).map_err(|_| ZcashError::Protocol)
}

/// Another endpoint can do better than one that leaves out what was asked for.
pub(crate) fn is_answered(route: Route<'_>, answer: &Value) -> bool {
    match route {
        Route::Status | Route::HistoryTxs { .. } => true,
        Route::BlockHash(_) => answer["blockHash"].is_string(),
        Route::Block(_) => answer["hash"].is_string() && answer["time"].is_i64(),
        Route::Tx(_) => answer["hex"].is_string(),
        Route::Unspent(_) => decode::<Vec<Unspent>>(answer).is_ok(),
        Route::History { address, page } => {
            ZcashClient::read_history(answer, address, page).is_ok()
        }
    }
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
struct InputRow<'a> {
    txid: Option<&'a str>,
    /// Blockbook leaves out a zero.
    #[serde(default)]
    vout: u32,
    value: Option<&'a str>,
    #[serde(borrow, default)]
    addresses: Vec<&'a str>,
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
            let rows: Vec<InputRow<'_>> = decode(row.get("vin")?).ok()?;
            if rows.len() != bundle.vin().len() {
                return None;
            }
            for (input, row) in bundle.vin().iter().zip(rows) {
                let point = input.prevout();
                if row.txid? != txid_text(point) || row.vout != point.n() {
                    return None;
                }
                let owner = match row.addresses.as_slice() {
                    [address] => Script(Code(script_pubkey(address)?)),
                    _ => return None,
                };
                let value = zatoshis(decimal_zat(row.value?).ok()?);
                spent.insert(point.clone(), TxOut::new(value, owner));
            }
        }
        Some((txid, Self { info, spent }))
    }
}

impl ZcashClient {
    pub(crate) fn new(node: Arc<dyn ZcashNode>) -> Self {
        Self {
            node,
            decoded: Mutex::default(),
            generation: AtomicU64::default(),
            kept_tip: AsyncMutex::default(),
            kept_coins: AsyncMutex::default(),
        }
    }

    /// A pass calls this once an endpoint was off, so what is kept of its answers goes too. Not
    /// async, since a payment drops a waiting pass and is then built on what is kept.
    pub(crate) fn expect_height(&self, height: u32) {
        self.node.expect_height(height);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) async fn forget_coins(&self) {
        self.kept_coins.lock().await.rows.clear();
    }

    async fn status(&self) -> Result<Status, ZcashError> {
        Status::read(&self.node.get(Route::Status).await?)
    }

    async fn tip_of(&self, status: Status, generation: u64) -> Result<Tip, ZcashError> {
        let Status { height, backend_height, next_branch } = status;
        let block = self.node.get(Route::Block(height)).await?;
        let hash = block.get("hash").and_then(Value::as_str).ok_or(ZcashError::Protocol)?;
        hash_bytes(hash)?;
        let unix_secs = block.get("time").and_then(Value::as_i64).ok_or(ZcashError::Protocol)?;
        Ok(Tip {
            height,
            hash: hash.to_owned(),
            unix_secs,
            backend_height,
            next_branch,
            generation,
        })
    }

    pub(crate) async fn tip(&self, clock: &dyn Clock) -> Result<Tip, ZcashError> {
        let mut kept = self.kept_tip.lock().await;
        self.read_tip(&mut kept, clock).await
    }

    /// Looks past endpoints stuck on an old block, three at most. Settles for the newest one found,
    /// since the chain can have stalled, or the local clock be wrong. Reads stay available through a
    /// network upgrade this build can't sign for.
    async fn read_tip(
        &self,
        kept: &mut Option<Kept<Tip>>,
        clock: &dyn Clock,
    ) -> Result<Tip, ZcashError> {
        let generation = self.generation.load(Ordering::Acquire);
        let mut tip = self.tip_of(self.status().await?, generation).await?;
        for _ in 0..3 {
            if tip.fresh_age_secs(clock)?.is_some() {
                break;
            }
            self.node.expect_height(tip.height + 1);
            let next = self.status().await?;
            if next.height <= tip.height {
                break;
            }
            tip = self.tip_of(next, generation).await?;
        }
        *kept = Some(Kept::new(tip.clone(), TIP_KEPT_SECS, clock)?);
        Ok(tip)
    }

    pub(crate) async fn signing_tip(&self, clock: &dyn Clock) -> Result<SigningTip, ZcashError> {
        self.tip(clock).await?.for_signing(clock)
    }

    /// For what `broadcast` checks against a new tip. A refusal never rests on a kept one.
    pub(crate) async fn recent_signing_tip(
        &self,
        clock: &dyn Clock,
    ) -> Result<SigningTip, ZcashError> {
        let mut kept = self.kept_tip.lock().await;
        if let Some(recent) = kept.as_ref()
            && recent.value.generation == self.generation.load(Ordering::Acquire)
            && recent.is_fresh(clock)?
            && let Ok(tip) = recent.value.for_signing(clock)
        {
            return Ok(tip);
        }
        self.read_tip(&mut kept, clock).await?.for_signing(clock)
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

    async fn unspent(
        &self,
        address: &str,
        tip: &SigningTip,
        states: &States,
        clock: &dyn Clock,
    ) -> Result<CoinRows, ZcashError> {
        // The change of a payment shows as soon as an endpoint lists it.
        let is_paying = || {
            let held = states.sends.all();
            held.iter()
                .flat_map(|send| &send.payment.sources)
                .any(|source| source.address == address)
        };
        let mut kept = self.kept_coins.lock().await;
        if kept.generation != tip.generation {
            kept.rows.clear();
            kept.generation = tip.generation;
        }
        if let Some(recent) = kept.rows.get(address)
            && recent.is_fresh(clock)?
            && !is_paying()
        {
            return Ok(Arc::clone(&recent.value));
        }
        kept.rows.remove(address);
        let listed: Vec<Unspent> = decode(self.node.get(Route::Unspent(address)).await?)?;
        if listed.len() > MAX_UNSPENT_ROWS {
            return Err(ZcashError::Protocol);
        }
        let points: BTreeSet<(&str, u32)> =
            listed.iter().map(|row| (row.txid.as_str(), row.vout)).collect();
        if points.len() != listed.len() {
            return Err(ZcashError::Protocol);
        }
        let rows = listed.into_iter().map(|Unspent { txid, vout: index, value, confirmations }| {
            let value_zat = decimal_zat(&value)?;
            Ok((confirmations, Utxo { txid, index, value_zat, address: address.to_owned() }))
        });
        let rows = rows.collect::<Result<CoinRows, ZcashError>>()?;
        if !is_paying() {
            let recent = Kept::new(Arc::clone(&rows), COINS_KEPT_SECS, clock)?;
            kept.rows.insert(address.to_owned(), recent);
        }
        Ok(rows)
    }

    pub(crate) async fn coins(
        &self,
        address: &str,
        tip: &SigningTip,
        states: &States,
        clock: &dyn Clock,
    ) -> Result<Coins, ZcashError> {
        let rows = self.unspent(address, tip, states, clock).await?;
        let held = states.sends.all();
        let own: BTreeSet<&str> =
            held.iter().filter_map(HeldSend::signed).map(|signed| signed.txid.value()).collect();
        let inputs = held.iter().flat_map(|send| &send.payment.inputs);
        let reserved: BTreeSet<(&str, u32)> =
            inputs.map(|coin| (coin.txid.as_str(), coin.index)).collect();
        let mut listed = Vec::with_capacity(rows.len());
        let mut unconfirmed_zat = 0;
        for (confirmations, coin) in &*rows {
            let txid = coin.txid.as_str();
            if *confirmations == 0 && !own.contains(txid) {
                unconfirmed_zat = add(unconfirmed_zat, coin.value_zat)?;
            } else if coin.value_zat > 0 && !reserved.contains(&(txid, coin.index)) {
                listed.push((*confirmations, coin.clone()));
            }
        }
        Ok(Coins { listed, unconfirmed_zat })
    }

    /// Drops the coins no payment can spend, and returns their value.
    pub(crate) async fn drop_unspendable(&self, coins: &mut Vec<&Utxo>) -> Result<u64, ZcashError> {
        let mut scripts = BTreeMap::new();
        for coin in coins.iter() {
            scripts.entry(coin.address.as_str()).or_insert_with(|| script(&coin.address));
        }
        // A page holds fifty transactions and a read takes two seconds, so past a few coins the
        // history's pages are quicker than one read per coin. What they miss is read on its own.
        for &address in scripts.keys() {
            for page in 1..=MAX_FUNDING_PAGES {
                let missing = {
                    let decoded = self.decoded.lock();
                    let listed = coins.iter().filter(|coin| coin.address == address);
                    listed.filter(|coin| !decoded.contains_key(&coin.txid)).count()
                };
                if missing <= SINGLE_READS
                    || !self.history_txs(address, page).await.is_ok_and(|listed| !listed.is_empty())
                {
                    break;
                }
            }
        }
        let mut unspendable_zat = 0;
        for coin in take(coins) {
            let decoded = self.decoded.lock().get(&coin.txid).cloned();
            let funding = match decoded {
                Some(funding) => funding,
                None => Funding::of(&self.read_tx(&coin.txid).await?.tx),
            };
            let output = usize::try_from(coin.index)
                .ok()
                .and_then(|index| funding.legacy_outputs.get(index))
                .ok_or(ZcashError::Protocol)?;
            let is_key_hash = output.script_pubkey() == &scripts[coin.address.as_str()];
            if (!is_key_hash && !is_pay_to_pubkey(output, &coin.address))
                || u64::from(output.value()) != coin.value_zat
            {
                return Err(ZcashError::Protocol);
            }
            // Zcash forbids transparent outputs in a transaction that spends a coinbase, and
            // every payment built here has one. A pay-to-pubkey output needs an unlocking
            // script this adapter never signs.
            if is_key_hash && !funding.is_coinbase {
                coins.push(coin);
            } else {
                unspendable_zat = add(unspendable_zat, coin.value_zat)?;
            }
        }
        Ok(unspendable_zat)
    }

    pub(crate) async fn history_page(
        &self,
        address: &str,
        page: u32,
    ) -> Result<History, ZcashError> {
        let answer = self.node.get(Route::History { address, page }).await?;
        let history = Self::read_history(answer, address, page)?;
        if page == 1 {
            let mut kept = self.kept_coins.lock().await;
            if kept.snapshots.get(address) != Some(&history.snapshot) {
                kept.rows.remove(address);
                kept.snapshots.insert(address.to_owned(), history.snapshot.clone());
            }
        }
        Ok(history)
    }

    fn read_history<'de>(
        answer: impl Deserializer<'de>,
        address: &str,
        page: u32,
    ) -> Result<History, ZcashError> {
        let wire: AddressPage = decode(answer)?;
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
        let history = History {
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
        };
        if history.next_page().is_none() {
            history.check_count()?;
        }
        Ok(history)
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

    pub(crate) async fn broadcast(&self, raw_hex: &str, txid: &str) -> Result<(), ZcashError> {
        if self.node.broadcast(raw_hex).await? != txid {
            return Err(ZcashError::Protocol);
        }
        Ok(())
    }
}
