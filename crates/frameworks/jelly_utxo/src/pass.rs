use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bitcoin::{OutPoint, ScriptBuf, Transaction, Txid, block};
use jelly_core::{
    Amount, AssetId, ChainSyncProgress, EventSink, TxOutcome, TxRecord, WalletEvent, confirmations,
};
use jelly_electrum::{
    ElectrumClient, ElectrumError, HistoryDigest, HistoryEntry, ServedTx, Unspent,
};

use crate::cursor::{CursorPending, CursorUtxo, SyncCursor};
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::prevout::PrevoutMap;
use crate::record::{Confirmed, Viewpoint, tx_record};
use crate::script::SpendableScript;
use crate::unsettled::Unsettled;
use crate::unspent::{Funding, RefusedUnspent, verified_unspents};
use crate::utxo::{Utxo, sum, value_of};

#[derive(Debug, Clone)]
pub(crate) struct WatchedScript<'a> {
    pub(crate) address_id: i64,
    pub(crate) script: &'a SpendableScript,
    pub(crate) cursor: Option<SyncCursor>,
    /// Decoded by an earlier pass this session.
    pub(crate) pending: Arc<[PendingTx]>,
}

impl WatchedScript<'_> {
    fn verified(&self) -> &[CursorUtxo] {
        self.cursor.as_ref().map_or(&[][..], SyncCursor::coins)
    }
}

/// Kept between passes. A replacement has to outbid every descendant it evicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingTx {
    pub(crate) txid: Txid,
    pub(crate) spends: Vec<OutPoint>,
    pub(crate) record: TxRecord,
    /// The whole transaction's, whoever paid it.
    pub(crate) fee: Option<Amount>,
}

impl From<&PendingTx> for CursorPending {
    fn from(tx: &PendingTx) -> Self {
        Self {
            txid: tx.txid,
            direction: tx.record.direction,
            spends: tx.spends.clone(),
            fee: tx.fee,
            height: None,
        }
    }
}

impl PendingTx {
    fn confirmed(&self, at: Confirmed, tip_height: u32) -> TxRecord {
        let record = &self.record;
        let mut builder = TxRecord::builder(
            record.asset,
            record.address_id,
            record.txid.clone(),
            record.direction,
            record.amount,
        )
        .outcome(record.outcome)
        .detection(record.detection)
        .whole()
        .confirmed_at(u64::from(at.height), at.unix_seconds, u64::from(tip_height));
        if let Some(fee) = record.fee {
            builder = builder.fee(fee);
        }
        if let Some(counterparty) = record.counterparty.clone() {
            builder = builder.counterparty(counterparty);
        }
        builder.build()
    }
}

#[derive(Debug, Clone, Copy)]
enum Step<'a> {
    Decode,
    Confirm(&'a PendingTx),
    Pending(&'a PendingTx),
    Unchanged,
}

/// A replacement has to know every pending transaction it evicts, so an undecoded
/// mempool entry gets downloaded even when the cursor saw it.
fn step<'a>(entry: &'a WatchedScript<'_>, item: &HistoryEntry) -> Step<'a> {
    let is_committed = entry
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.pending().iter().any(|pending| pending.txid == item.txid));
    let decoded = entry.pending.iter().find(|tx| tx.txid == item.txid && is_committed);
    let Some(height) = item.confirmation.height() else {
        return decoded.map_or(Step::Decode, Step::Pending);
    };
    if entry.cursor.as_ref().is_some_and(|cursor| cursor.is_seen_at(item.txid, height)) {
        return Step::Unchanged;
    }
    decoded.map_or(Step::Decode, Step::Confirm)
}

#[derive(Debug, Clone)]
pub(crate) struct AddressPass {
    /// Its place in the watch.
    pub(crate) index: usize,
    pub(crate) address_id: i64,
    pub(crate) coins: Vec<Utxo>,
    pub(crate) records: Vec<TxRecord>,
    /// Mined at the last read and in no block now.
    pub(crate) dropped: Vec<Txid>,
    pub(crate) cursor: SyncCursor,
    pub(crate) is_unchanged: bool,
    pub(crate) refused: Vec<RefusedUnspent>,
    pub(crate) pending: Vec<PendingTx>,
}

#[derive(Debug, Clone)]
pub(crate) struct PassOutcome {
    pub(crate) tip_height: u32,
    /// Leaves out an address the server refused that no pass has read.
    pub(crate) addresses: Vec<AddressPass>,
    /// Nothing the server listed is left to decode.
    pub(crate) is_caught_up: bool,
    has_refused: bool,
}

impl PassOutcome {
    /// The engine publishes this. Adapters emit only intermediate progress.
    pub(crate) fn progress(&self, params: &UtxoParams) -> ChainSyncProgress {
        let is_complete = self.is_caught_up && !self.has_refused;
        ChainSyncProgress::at_tip(params.chain, u64::from(self.tip_height), is_complete)
    }

    pub(crate) fn live_outpoints(&self) -> Vec<OutPoint> {
        self.addresses.iter().flat_map(|address| address.coins.iter().map(Utxo::outpoint)).collect()
    }
}

/// One server answers all of it, so the histories and the coins describe the same chain.
#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) tip_height: u32,
    pub(crate) histories: Vec<Vec<HistoryEntry>>,
    /// Keyed by watch index. An address changed exactly when it has an entry here.
    unspents: BTreeMap<usize, Vec<Unspent>>,
    /// Addresses the server won't answer for, whose histories are what their cursors read.
    pub(crate) refused: BTreeSet<usize>,
    /// For each address, its transactions and the wallet's other addresses in them.
    shared: Vec<BTreeSet<(Txid, i64)>>,
}

impl Snapshot {
    pub(crate) async fn fetch(
        client: &ElectrumClient,
        watched: &[WatchedScript<'_>],
    ) -> Result<Self, UtxoError> {
        let tip_height = client.tip_height().await?;
        let scripts: Vec<ScriptBuf> =
            watched.iter().map(|entry| entry.script.script_pubkey().to_owned()).collect();
        let known =
            |index: usize| watched[index].cursor.as_ref().map_or_default(SyncCursor::history);
        let served = served_each(&scripts, async |batch| client.histories(&batch).await).await?;
        if let Some(error) = served.refusal
            && served.answers.iter().all(Option::is_none)
        {
            return Err(error.into());
        }
        let mut refused: BTreeSet<usize> = BTreeSet::new();
        let mut histories: Vec<Vec<HistoryEntry>> = Vec::with_capacity(watched.len());
        for (index, history) in served.answers.into_iter().enumerate() {
            histories.push(history.unwrap_or_else(|| {
                refused.insert(index);
                known(index)
            }));
        }
        let shared = shared_among(watched, &histories);

        // A replacement has to know every pending transaction it evicts.
        let changed: Vec<usize> = watched
            .iter()
            .enumerate()
            .filter(|(index, _)| !refused.contains(index))
            .filter(|(index, entry)| {
                let history = &histories[*index];
                let is_current = entry.cursor.as_ref().is_some_and(|cursor| {
                    cursor.matches(HistoryDigest::of(history))
                        && cursor.reshared(history, &shared[*index]).is_empty()
                });
                !is_current
                    || history.iter().any(|item| {
                        !item.confirmation.is_confirmed()
                            && !entry.pending.iter().any(|tx| tx.txid == item.txid)
                    })
            })
            .map(|(index, _)| index)
            .collect();

        // Unspents go before transactions, so a coin funded after the history read still
        // gets verified this pass.
        let changed_scripts: Vec<ScriptBuf> =
            changed.iter().map(|&index| watched[index].script.script_pubkey().to_owned()).collect();
        let served =
            served_each(&changed_scripts, async |batch| client.unspents(&batch).await).await?;
        let mut unspents = BTreeMap::new();
        for (index, listed) in changed.into_iter().zip(served.answers) {
            if let Some(listed) = listed {
                unspents.insert(index, listed);
            } else {
                refused.insert(index);
                histories[index] = known(index);
            }
        }
        if let Some(error) = served.refusal
            && refused.len() == watched.len()
        {
            return Err(error.into());
        }
        Ok(Self { tip_height, histories, unspents, refused, shared })
    }

    /// Call before the first round. An address the user added or deleted changes who paid what in
    /// the transactions it shares with the others.
    pub(crate) fn forget_reshared(&self, watched: &mut [WatchedScript<'_>]) {
        let listed = self.histories.iter().zip(&self.shared);
        for (entry, (history, shared)) in watched.iter_mut().zip(listed) {
            if let Some(cursor) = &mut entry.cursor {
                let reshared = cursor.reshared(history, shared);
                if !reshared.is_empty() {
                    cursor.forget(&reshared);
                }
            }
        }
    }

    /// Every unverified coin comes first, since a balance and a send need them all, then up to
    /// `limit` of the newest undecoded history.
    pub(crate) fn next_round(&self, watched: &[WatchedScript<'_>], limit: usize) -> Round {
        let mut txids: BTreeSet<Txid> = BTreeSet::new();
        let mut undecoded: BTreeMap<Txid, Option<u32>> = BTreeMap::new();
        for (&index, listed) in &self.unspents {
            let entry = &watched[index];
            let verified: HashSet<OutPoint> =
                entry.verified().iter().map(|coin| coin.outpoint).collect();
            txids.extend(
                listed
                    .iter()
                    .filter(|unspent| !verified.contains(&unspent.outpoint))
                    .map(|unspent| unspent.outpoint.txid),
            );
            for item in &self.histories[index] {
                if matches!(step(entry, item), Step::Decode) {
                    undecoded.insert(item.txid, item.confirmation.height());
                }
            }
        }
        let mut newest_first: Vec<(Txid, Option<u32>)> =
            undecoded.into_iter().filter(|(txid, _)| !txids.contains(txid)).collect();
        newest_first.sort_by_key(|&(txid, height)| (height.is_some(), Reverse(height), txid));
        let mut newest_first = newest_first.into_iter().map(|(txid, _)| txid);
        txids.extend(newest_first.by_ref().take(limit));
        let later = newest_first.collect();

        let mut heights: BTreeSet<u32> = BTreeSet::new();
        for &index in self.unspents.keys() {
            let entry = &watched[index];
            for item in &self.histories[index] {
                match step(entry, item) {
                    Step::Decode if !txids.contains(&item.txid) => {}
                    Step::Decode | Step::Confirm(_) => heights.extend(item.confirmation.height()),
                    Step::Pending(_) | Step::Unchanged => {}
                }
            }
        }
        Round { txids, heights, later }
    }
}

struct Served<T> {
    /// `None` for each address the server refused.
    answers: Vec<Option<T>>,
    refusal: Option<ElectrumError>,
}

/// `ElectrumX` and Blockstream's electrs refuse an address with a long history, and one refusal
/// fails a whole batch. This halves a refused batch until only those addresses are left without
/// an answer.
async fn served_each<T, Fut>(
    scripts: &[ScriptBuf],
    ask: impl Fn(Vec<ScriptBuf>) -> Fut,
) -> Result<Served<T>, ElectrumError>
where
    Fut: Future<Output = Result<Vec<T>, ElectrumError>>,
{
    let mut answers = Vec::with_capacity(scripts.len());
    let mut refusal = None;
    let mut batches = vec![scripts];
    while let Some(batch) = batches.pop() {
        match ask(batch.to_vec()).await {
            Ok(served) => answers.extend(served.into_iter().map(Some)),
            Err(error @ ElectrumError::Rpc { .. }) => {
                if batch.len() > 1 {
                    let (head, tail) = batch.split_at(batch.len() / 2);
                    batches.extend([tail, head]);
                } else {
                    answers.push(None);
                    refusal = Some(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(Served { answers, refusal })
}

fn shared_among(
    watched: &[WatchedScript<'_>],
    histories: &[Vec<HistoryEntry>],
) -> Vec<BTreeSet<(Txid, i64)>> {
    let mut holders: BTreeMap<Txid, Vec<usize>> = BTreeMap::new();
    for (index, history) in histories.iter().enumerate() {
        for item in history {
            holders.entry(item.txid).or_default().push(index);
        }
    }
    let mut shared = vec![BTreeSet::new(); histories.len()];
    for (txid, indexes) in holders {
        for &index in &indexes {
            let others = indexes.iter().filter(|other| **other != index);
            shared[index].extend(others.map(|&other| (txid, watched[other].address_id)));
        }
    }
    shared
}

#[derive(Debug)]
pub(crate) struct Round {
    txids: BTreeSet<Txid>,
    pub(crate) heights: BTreeSet<u32>,
    /// Undecoded history left for the next rounds.
    later: BTreeSet<Txid>,
}

/// Outlives a pass cut short, so the next one fetches only what is missing. Each transaction
/// was checked against its id, so any server may serve any of them.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    txs: BTreeMap<Txid, Transaction>,
    hogexes: BTreeSet<Txid>,
    pub(crate) headers: BTreeMap<u32, block::Header>,
}

impl Fetched {
    pub(crate) fn add(&mut self, served: Vec<ServedTx>) {
        for ServedTx { tx, is_hogex } in served {
            let txid = tx.compute_txid();
            if is_hogex {
                self.hogexes.insert(txid);
            }
            self.txs.insert(txid, tx);
        }
    }

    pub(crate) fn lacking<'a>(&self, txids: impl IntoIterator<Item = &'a Txid>) -> Vec<Txid> {
        txids.into_iter().filter(|txid| !self.txs.contains_key(*txid)).copied().collect()
    }

    pub(crate) fn missing(&self, round: &Round) -> Vec<Txid> {
        self.lacking(&round.txids)
    }

    /// Call once nothing of the round itself is missing.
    pub(crate) fn missing_parents(&self, round: &Round) -> Vec<Txid> {
        let parents: BTreeSet<Txid> = round
            .txids
            .iter()
            .filter_map(|txid| self.txs.get(txid))
            .filter(|tx| !tx.is_coinbase())
            .flat_map(|tx| tx.input.iter().map(|txin| txin.previous_output.txid))
            .filter(|parent| !self.txs.contains_key(parent))
            .collect();
        parents.into_iter().collect()
    }

    /// Rounds go newest first, so a round's parents are often history a later one decodes.
    pub(crate) fn keep_later(&mut self, round: &Round) {
        self.txs.retain(|txid, _| round.later.contains(txid));
        self.hogexes.retain(|txid| round.later.contains(txid));
        self.headers.clear();
    }
}

/// A pure function of its arguments, so a failed round leaves stored cursors intact and a
/// reorg needs no special case.
pub(crate) fn reconcile(
    params: &UtxoParams,
    watched: &[WatchedScript<'_>],
    snapshot: &Snapshot,
    round: &Round,
    fetched: &Fetched,
    events: &dyn EventSink,
) -> PassOutcome {
    let mut addresses = Vec::with_capacity(watched.len());
    let prevouts = PrevoutMap::index(fetched.txs.values());
    let replaced = replaced_pending(watched, &snapshot.histories, round, &fetched.txs);
    let heights = heights_of(&snapshot.histories);
    let funding = Funding {
        params,
        txs: &fetched.txs,
        hogexes: &fetched.hogexes,
        prevouts: &prevouts,
        own_scripts: watched.iter().map(|entry| entry.script.script_pubkey()).collect(),
    };
    let read = Read {
        tip_height: snapshot.tip_height,
        round,
        headers: &fetched.headers,
        funding: &funding,
        replaced: &replaced,
        heights: &heights,
    };
    if !watched.is_empty() {
        let tip = u64::from(snapshot.tip_height);
        let progress = ChainSyncProgress::at_tip(params.chain, tip, false);
        events.try_emit(WalletEvent::SyncProgress(progress));
    }
    for ((index, entry), history) in watched.iter().enumerate().zip(&snapshot.histories) {
        // An address without a cursor always counts as changed, unless the server refused it.
        match (snapshot.unspents.get(&index), entry.cursor.as_ref()) {
            (Some(listed), _) => {
                let mut address = refreshed(params, index, entry, history, listed, &read);
                address.cursor.share(&snapshot.shared[index]);
                addresses.push(address);
            }
            (None, Some(cursor)) => {
                addresses.push(restored(params, index, entry, cursor, history, &replaced));
            }
            (None, None) => {}
        }
    }

    let is_caught_up = addresses
        .iter()
        .filter(|address| !snapshot.refused.contains(&address.index))
        .all(|address| !address.cursor.is_partial());
    PassOutcome {
        tip_height: snapshot.tip_height,
        addresses,
        is_caught_up,
        has_refused: !snapshot.refused.is_empty(),
    }
}

/// A replacement can leave an address out, so its history never moves for the original it still
/// has to settle.
fn restored(
    params: &UtxoParams,
    index: usize,
    entry: &WatchedScript<'_>,
    cursor: &SyncCursor,
    history: &[HistoryEntry],
    replaced: &BTreeSet<Txid>,
) -> AddressPass {
    // A pass cut short after advancing the cursor can leave a pending transaction the
    // history no longer holds.
    let pending = entry
        .pending
        .iter()
        .filter(|tx| {
            history.iter().any(|item| item.txid == tx.txid && !item.confirmation.is_confirmed())
        })
        .cloned()
        .collect();
    let records: Vec<TxRecord> = cursor
        .pending()
        .iter()
        .filter(|tx| replaced.contains(&tx.txid))
        .map(|tx| settled(params, entry.address_id, tx))
        .collect();
    let is_unchanged = records.is_empty();
    let mut cursor = cursor.clone();
    cursor.settle(replaced);
    AddressPass {
        index,
        address_id: entry.address_id,
        coins: cursor.restore(entry.script),
        records,
        dropped: Vec::new(),
        cursor,
        is_unchanged,
        refused: Vec::new(),
        pending,
    }
}

fn heights_of(histories: &[Vec<HistoryEntry>]) -> HashMap<Txid, Option<u32>> {
    let mut heights: HashMap<Txid, Option<u32>> = HashMap::new();
    for item in histories.iter().flatten() {
        let height = item.confirmation.height();
        let known = heights.entry(item.txid).or_insert(height);
        if known.is_none() {
            *known = height;
        }
    }
    heights
}

struct Read<'a> {
    tip_height: u32,
    round: &'a Round,
    headers: &'a BTreeMap<u32, block::Header>,
    funding: &'a Funding<'a>,
    replaced: &'a BTreeSet<Txid>,
    heights: &'a HashMap<Txid, Option<u32>>,
}

/// A pending transaction gone from the history but not seen replaced stays remembered.
/// A server that never had it, or lacks its replacement, lists neither.
///
/// One mined lately is remembered too, since a reorganization can make it pending again.
fn refreshed(
    params: &UtxoParams,
    index: usize,
    entry: &WatchedScript<'_>,
    history: &[HistoryEntry],
    listed: &[Unspent],
    read: &Read<'_>,
) -> AddressPass {
    let Read { tip_height, round, headers, funding, replaced, heights } = *read;
    let (coins, refused) = verified_unspents(listed, entry.script, entry.verified(), funding);

    let viewpoint = Viewpoint {
        address_id: entry.address_id,
        script_pubkey: entry.script.script_pubkey(),
        own_scripts: &funding.own_scripts,
        heights,
    };
    let mut records = Vec::new();
    let mut pending = Vec::new();
    let mut remembered: Vec<CursorPending> = Vec::new();
    let mut read_history = Vec::with_capacity(history.len());
    for item in history {
        let confirmed = item.confirmation.height().map(|height| Confirmed {
            height,
            unix_seconds: headers.get(&height).map(|header| i64::from(header.time)),
        });
        match step(entry, item) {
            Step::Unchanged => {
                let known = entry.cursor.iter().flat_map(SyncCursor::pending);
                remembered.extend(known.filter(|tx| tx.txid == item.txid).cloned());
            }
            Step::Pending(tx) => {
                remembered.push(CursorPending::from(tx));
                pending.push(tx.clone());
            }
            Step::Confirm(tx) => {
                if let Some(at) = confirmed {
                    records.push(tx.confirmed(at, tip_height));
                    remembered.push(CursorPending { height: Some(at.height), ..tx.into() });
                }
            }
            Step::Decode if !round.txids.contains(&item.txid) => continue,
            Step::Decode => {
                let tx = &funding.txs[&item.txid];
                let (record, fee) =
                    tx_record(params, &viewpoint, tx, funding.prevouts, confirmed, tip_height);
                let decoded = PendingTx {
                    txid: item.txid,
                    spends: spends_of(tx),
                    record: record.clone(),
                    fee,
                };
                remembered.push(CursorPending {
                    height: item.confirmation.height(),
                    ..CursorPending::from(&decoded)
                });
                if confirmed.is_none() {
                    pending.push(decoded);
                }
                records.push(record);
            }
        }
        read_history.push(*item);
    }
    remembered.retain(|tx| {
        let depth = confirmations(tx.height.map(u64::from), u64::from(tip_height));
        depth < params.confirmation_watch_depth
    });
    for left in left_pending(entry) {
        if replaced.contains(&left.txid) {
            records.push(settled(params, entry.address_id, &left));
        } else if !read_history.iter().any(|item| item.txid == left.txid) {
            remembered.push(CursorPending { height: None, ..left });
        }
    }
    let dropped = entry
        .cursor
        .iter()
        .flat_map(SyncCursor::mined)
        .map(|(txid, _)| txid)
        .filter(|txid| !heights.contains_key(txid))
        .collect();

    let cursor = if read_history.len() == history.len() {
        // Without the digest the next pass asks for the coins again, in case that server states
        // the refused ones right.
        let digest = if refused.is_empty() { HistoryDigest::of(history) } else { None };
        SyncCursor::new(digest, &coins, history, remembered)
    } else {
        SyncCursor::partial(&coins, &read_history, remembered)
    };
    AddressPass {
        index,
        address_id: entry.address_id,
        coins,
        records,
        dropped,
        cursor,
        is_unchanged: false,
        refused,
        pending,
    }
}

/// Takes both sources. Only the cursor survives a restart, and a pass cut short after
/// advancing the cursor leaves it ahead of this session.
fn left_pending(entry: &WatchedScript<'_>) -> Vec<CursorPending> {
    let mut left: BTreeMap<Txid, CursorPending> =
        entry.cursor.iter().flat_map(SyncCursor::pending).map(|tx| (tx.txid, tx.clone())).collect();
    for tx in entry.pending.iter() {
        left.insert(tx.txid, CursorPending::from(tx));
    }
    left.into_values().collect()
}

struct Rival {
    spends: Vec<OutPoint>,
    is_mined: bool,
    fee: Option<Amount>,
}

impl Rival {
    /// BIP-125 lets only a transaction that pays more replace another, so in a mempool the one
    /// that pays less is on a server that never took the other.
    fn beats(&self, tx: &CursorPending) -> bool {
        self.spends.iter().any(|outpoint| tx.spends.contains(outpoint))
            && (self.is_mined || self.fee.zip(tx.fee).is_some_and(|(paid, evicted)| paid > evicted))
    }
}

/// Only a transaction gone from every history counts. A server that still lists one
/// hasn't seen it replaced.
fn replaced_pending(
    watched: &[WatchedScript<'_>],
    histories: &[Vec<HistoryEntry>],
    round: &Round,
    txs: &BTreeMap<Txid, Transaction>,
) -> BTreeSet<Txid> {
    let heights = heights_of(histories);
    let is_mined = |txid: &Txid| heights.get(txid).is_some_and(Option::is_some);
    let mut gone = Unsettled::default();
    let mut rivals: Vec<Rival> = Vec::new();
    for tx in watched.iter().flat_map(left_pending) {
        if heights.contains_key(&tx.txid) {
            rivals.push(Rival { spends: tx.spends, is_mined: is_mined(&tx.txid), fee: tx.fee });
        } else {
            gone.extend([&tx]);
        }
    }
    let read = txs.iter().filter(|(txid, _)| round.txids.contains(*txid) && !gone.contains(txid));
    rivals.extend(read.map(|(txid, tx)| Rival {
        spends: spends_of(tx),
        is_mined: is_mined(txid),
        fee: fee_of(tx, txs),
    }));
    let replaced = gone
        .iter()
        .filter(|tx| rivals.iter().any(|rival| rival.beats(tx)))
        .map(|tx| tx.txid)
        .collect();
    gone.with_descendants(replaced)
}

fn spends_of(tx: &Transaction) -> Vec<OutPoint> {
    tx.input.iter().map(|txin| txin.previous_output).collect()
}

fn fee_of(tx: &Transaction, txs: &BTreeMap<Txid, Transaction>) -> Option<Amount> {
    let spent: Vec<Amount> = tx
        .input
        .iter()
        .map(|txin| {
            let OutPoint { txid, vout } = txin.previous_output;
            txs.get(&txid)?.output.get(vout as usize).map(value_of)
        })
        .collect::<Option<_>>()?;
    sum(spent).checked_sub(sum(tx.output.iter().map(value_of)))
}

/// A cursor keeps no counterparty, so this names none and the stored row keeps its own.
fn settled(params: &UtxoParams, address_id: i64, tx: &CursorPending) -> TxRecord {
    TxRecord::builder(
        AssetId::Native(params.chain),
        address_id,
        params.txid(tx.txid),
        tx.direction,
        Amount::ZERO,
    )
    .outcome(TxOutcome::Replaced)
    .fee(Amount::ZERO)
    .build()
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use bitcoin::consensus::serialize;
    use jelly_core::{ScriptKind, TxDirection, TxId, test_util::FakeEventSink};
    use jelly_electrum::{Confirmation, Method, test_util::Answer};

    use super::*;
    use crate::fixtures::{FUNDED_SAT, RECEIVED_SAT, Received, received};
    use crate::test_util::{
        BITCOIN, BLOCK_UNIX_SECONDS, FakeChain, MINED_AT, TIP, TestKey, test_key, tx_paying,
        tx_spending, units,
    };

    const SENT_SAT: u64 = 50_000;
    const CHANGE_SAT: u64 = 120_000;
    const RETURNED_SAT: u64 = 110_000;

    struct Chain {
        ours: TestKey,
        theirs: TestKey,
        funding: Transaction,
        payment: Transaction,
        fake: FakeChain,
    }

    fn chain() -> Chain {
        let Received { ours, theirs, funding, payment } = received();
        let fake = FakeChain::new();
        fake.tip(TIP, BLOCK_UNIX_SECONDS);
        fake.header(BLOCK_UNIX_SECONDS);
        fake.history(&[(payment.compute_txid(), i32::try_from(MINED_AT).expect("a height fits"))]);
        fake.unspent(&[(payment.compute_txid(), 0, RECEIVED_SAT, MINED_AT)]);
        Chain { ours, theirs, funding, payment, fake }
    }

    impl Chain {
        fn serve_two_rounds(&self) {
            self.fake.queue_transactions(from_ref(&self.payment));
            self.fake.queue_transactions(from_ref(&self.funding));
        }

        fn watched(&self, cursor: Option<SyncCursor>) -> Vec<WatchedScript<'_>> {
            vec![WatchedScript {
                address_id: 7,
                script: self.ours.script(),
                cursor,
                pending: Arc::default(),
            }]
        }

        async fn client(&self) -> ElectrumClient {
            self.fake.server.serves_bitcoin();
            self.fake.server.client().await.expect("the fake serves bitcoin")
        }
    }

    async fn run(
        params: &UtxoParams,
        client: &ElectrumClient,
        watched: &[WatchedScript<'_>],
        events: &dyn EventSink,
    ) -> Result<PassOutcome, UtxoError> {
        let snapshot = Snapshot::fetch(client, watched).await?;
        let mut watched = watched.to_vec();
        snapshot.forget_reshared(&mut watched);
        let watched = watched.as_slice();
        let round = snapshot.next_round(watched, usize::MAX);
        let mut fetched = Fetched::default();
        fetched.add(client.txs(&fetched.missing(&round)).await?);
        fetched.add(client.txs(&fetched.missing_parents(&round)).await?);
        let heights: Vec<u32> = round.heights.iter().copied().collect();
        let headers = client.block_headers(&heights).await?;
        fetched.headers.extend(heights.into_iter().zip(headers));
        Ok(reconcile(params, watched, &snapshot, &round, &fetched, events))
    }

    #[tokio::test]
    async fn one_pass_reads_the_balance_the_unspent_set_and_the_history() {
        let chain = chain();
        chain.serve_two_rounds();
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let outcome = run(&BITCOIN, &client, &chain.watched(None), &events).await.unwrap();

        assert_eq!(outcome.tip_height, TIP);
        assert_eq!(outcome.addresses.len(), 1);
        let address = &outcome.addresses[0];
        assert_eq!(address.address_id, 7);
        assert!(!address.is_unchanged);
        assert_eq!(Utxo::total(&address.coins), units(RECEIVED_SAT));
        assert_eq!(address.coins.len(), 1);
        let coin = &address.coins[0];
        assert_eq!(coin.value(), units(RECEIVED_SAT));
        assert_eq!(ScriptKind::from(coin.kind()), ScriptKind::P2wpkh);
        assert_eq!(coin.height(), Some(MINED_AT));

        assert_eq!(address.records.len(), 1);
        let record = &address.records[0];
        assert_eq!(record.txid.value(), chain.payment.compute_txid().to_string());
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.amount, units(RECEIVED_SAT));
        assert_eq!(record.fee, None, "the sender paid the fee");
        assert_eq!(record.counterparty.as_deref(), Some(chain.theirs.address()));
        assert_eq!(record.height, Some(u64::from(MINED_AT)));
        assert_eq!(record.timestamp, Some(i64::from(BLOCK_UNIX_SECONDS)));
        assert_eq!(record.confirmations, confirmations(Some(u64::from(MINED_AT)), u64::from(TIP)));

        assert!(address.refused.is_empty(), "{:?}", address.refused);
        assert!(address.cursor.digest().is_some());
        assert_eq!(address.cursor.balance(), units(RECEIVED_SAT));
        assert_eq!(outcome.live_outpoints(), vec![coin.outpoint()]);
    }

    #[tokio::test]
    async fn a_pass_emits_progress_and_never_the_terminal_state() {
        let chain = chain();
        let others =
            [test_key(&BITCOIN, ScriptKind::P2wpkh, 3), test_key(&BITCOIN, ScriptKind::P2wpkh, 4)];
        chain.serve_two_rounds();
        let client = chain.client().await;
        let events = FakeEventSink::new();

        let mut watched = chain.watched(None);
        for (address_id, key) in (20..).zip(&others) {
            watched.push(WatchedScript {
                address_id,
                script: key.script(),
                cursor: None,
                pending: Arc::default(),
            });
        }
        let outcome = run(&BITCOIN, &client, &watched, &events).await.unwrap();

        let in_flight = ChainSyncProgress::at_tip(BITCOIN.chain, u64::from(TIP), false);
        assert_eq!(
            events.drain(),
            vec![WalletEvent::SyncProgress(in_flight)],
            "one report for every address, with the tip and nothing yet synced"
        );
        assert!(outcome.progress(&BITCOIN).is_history_complete);
        assert_eq!(outcome.progress(&BITCOIN).synced_height, Some(u64::from(TIP)));
    }

    #[tokio::test]
    async fn an_unchanged_history_restores_from_the_cursor_without_refetching() {
        let chain = chain();
        chain.serve_two_rounds();
        let cursor = {
            let client = chain.client().await;
            let events = FakeEventSink::new();
            let outcome = run(&BITCOIN, &client, &chain.watched(None), &events).await.unwrap();
            outcome.addresses[0].cursor.clone()
        };

        let client = chain.client().await;
        let events = FakeEventSink::new();
        let before = chain.fake.server.calls().len();
        let outcome =
            run(&BITCOIN, &client, &chain.watched(Some(cursor.clone())), &events).await.unwrap();

        let address = &outcome.addresses[0];
        assert!(address.is_unchanged);
        assert!(address.records.is_empty(), "nothing was refetched, so nothing was reclassified");
        assert_eq!(Utxo::total(&address.coins), units(RECEIVED_SAT));
        assert_eq!(address.coins.len(), 1);
        assert_eq!(address.cursor, cursor);

        let after: Vec<Method> =
            chain.fake.server.calls().into_iter().skip(before).map(|call| call.method).collect();
        assert!(
            !after
                .iter()
                .any(|method| matches!(method, Method::GetTransaction | Method::ListUnspent)),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn a_mempool_entry_this_session_has_not_decoded_is_fetched_though_the_digest_matches() {
        let chain = chain();
        let txid = chain.payment.compute_txid();
        chain.fake.history(&[(txid, 0)]);
        chain.fake.unspent(&[(txid, 0, RECEIVED_SAT, 0)]);
        chain.serve_two_rounds();
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let first = run(&BITCOIN, &client, &chain.watched(None), &events).await.unwrap();
        let decoded = first.addresses[0].clone();
        assert_eq!(decoded.pending.iter().map(|tx| tx.txid).collect::<Vec<Txid>>(), vec![txid]);

        let known: Vec<WatchedScript<'_>> = chain
            .watched(Some(decoded.cursor.clone()))
            .into_iter()
            .map(|entry| WatchedScript { pending: decoded.pending.clone().into(), ..entry })
            .collect();
        let quiet = run(&BITCOIN, &client, &known, &events).await.unwrap();
        let address = &quiet.addresses[0];
        assert!(address.is_unchanged);
        assert_eq!(address.pending, decoded.pending, "the pending set carries over");

        chain.serve_two_rounds();
        let later = chain.watched(Some(decoded.cursor));
        let refetched = run(&BITCOIN, &client, &later, &events).await.unwrap();
        let address = &refetched.addresses[0];
        assert!(!address.is_unchanged);
        assert_eq!(address.pending, decoded.pending);
    }

    #[test]
    fn whatever_spends_a_replaced_transaction_can_never_confirm_at_any_address() {
        let chain = chain();
        let other = test_key(&BITCOIN, ScriptKind::P2wpkh, 3);
        let original = tx_spending(
            &chain.payment,
            0,
            &[(chain.theirs.script_pubkey(), SENT_SAT), (chain.ours.script_pubkey(), CHANGE_SAT)],
        );
        let later = tx_spending(&original, 1, &[(other.script_pubkey(), RETURNED_SAT)]);
        let replacement =
            tx_spending(&chain.payment, 0, &[(chain.theirs.script_pubkey(), SENT_SAT)]);
        let pending = |tx: &Transaction, address_id, direction| PendingTx {
            txid: tx.compute_txid(),
            spends: tx.input.iter().map(|txin| txin.previous_output).collect(),
            record: TxRecord::builder(
                AssetId::Native(BITCOIN.chain),
                address_id,
                TxId::new(BITCOIN.chain, tx.compute_txid().to_string()),
                direction,
                Amount::ZERO,
            )
            .build(),
            fee: None,
        };
        let remembered = [&original, &later]
            .map(|tx| CursorPending::from(&pending(tx, 7, TxDirection::Outgoing)))
            .to_vec();
        let cursor = SyncCursor::new(None, &[], &[], remembered);
        let decoded = Arc::from([pending(&later, 8, TxDirection::Incoming)]);
        let watched = [
            WatchedScript {
                address_id: 7,
                script: chain.ours.script(),
                cursor: Some(cursor),
                pending: Arc::default(),
            },
            WatchedScript { address_id: 8, script: other.script(), cursor: None, pending: decoded },
        ];
        let mined = HistoryEntry {
            txid: replacement.compute_txid(),
            confirmation: Confirmation::Confirmed { height: MINED_AT },
        };
        let histories = [vec![mined], Vec::new()];

        let txs = BTreeMap::from([(replacement.compute_txid(), replacement)]);
        let round = Round {
            txids: txs.keys().copied().collect(),
            heights: BTreeSet::new(),
            later: BTreeSet::new(),
        };
        assert_eq!(
            replaced_pending(&watched, &histories, &round, &txs),
            BTreeSet::from([original.compute_txid(), later.compute_txid()])
        );
        assert!(
            replaced_pending(&watched, &histories, &round, &BTreeMap::new()).is_empty(),
            "a transaction gone from the history with nothing seen to conflict with it may \
             still confirm"
        );
    }

    #[tokio::test]
    async fn a_history_that_moved_is_refetched() {
        let chain = chain();
        let stale = SyncCursor::new(None, &[], &[], Vec::new());
        chain.serve_two_rounds();
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let outcome = run(&BITCOIN, &client, &chain.watched(Some(stale)), &events).await.unwrap();
        let address = &outcome.addresses[0];
        assert!(!address.is_unchanged);
        assert_eq!(address.records.len(), 1);
    }

    #[tokio::test]
    async fn a_history_that_spends_as_well_as_receives_classifies_every_record() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);

        let root = tx_paying(&[(theirs.script_pubkey(), FUNDED_SAT)]);
        let incoming = tx_spending(&root, 0, &[(ours.script_pubkey(), RECEIVED_SAT)]);
        let outgoing = tx_spending(
            &incoming,
            0,
            &[(theirs.script_pubkey(), SENT_SAT), (ours.script_pubkey(), CHANGE_SAT)],
        );
        let self_pay = tx_spending(&outgoing, 1, &[(ours.script_pubkey(), RETURNED_SAT)]);

        let fake = FakeChain::new();
        fake.tip(TIP, BLOCK_UNIX_SECONDS);
        fake.header(BLOCK_UNIX_SECONDS);
        let height = i32::try_from(MINED_AT).unwrap();
        fake.history(&[
            (incoming.compute_txid(), height),
            (outgoing.compute_txid(), height),
            (self_pay.compute_txid(), height + 10),
        ]);
        fake.unspent(&[(self_pay.compute_txid(), 0, RETURNED_SAT, MINED_AT + 10)]);
        // The pass requests transactions in txid order.
        let mut history = vec![incoming.clone(), outgoing.clone(), self_pay.clone()];
        history.sort_by_key(Transaction::compute_txid);
        fake.queue_transactions(&history);
        fake.queue_transactions(from_ref(&root));

        fake.server.serves_bitcoin();
        let client = fake.server.client().await.unwrap();
        let events = FakeEventSink::new();
        let watched = vec![WatchedScript {
            address_id: 7,
            script: ours.script(),
            cursor: None,
            pending: Arc::default(),
        }];
        let outcome = run(&BITCOIN, &client, &watched, &events).await.unwrap();

        let address = &outcome.addresses[0];
        assert_eq!(Utxo::total(&address.coins), units(RETURNED_SAT));
        let by_txid = |tx: &Transaction| {
            let wanted = tx.compute_txid().to_string();
            address.records.iter().find(|record| record.txid.value() == wanted).cloned()
        };

        let received = by_txid(&incoming).expect("the incoming record");
        assert_eq!(received.direction, TxDirection::Incoming);
        assert_eq!(received.amount, units(RECEIVED_SAT));
        assert_eq!(received.counterparty.as_deref(), Some(theirs.address()));

        let paid = by_txid(&outgoing).expect("the outgoing record");
        assert_eq!(paid.direction, TxDirection::Outgoing);
        assert_eq!(paid.amount, units(SENT_SAT), "what left for somebody else, fee excluded");
        assert_eq!(paid.fee, Some(units(RECEIVED_SAT - SENT_SAT - CHANGE_SAT)));
        assert_eq!(paid.counterparty.as_deref(), Some(theirs.address()));

        let consolidated = by_txid(&self_pay).expect("the self-transfer record");
        assert_eq!(consolidated.direction, TxDirection::SelfTransfer);
        assert_eq!(consolidated.amount, units(RETURNED_SAT), "what came back");
        assert_eq!(consolidated.fee, Some(units(CHANGE_SAT - RETURNED_SAT)));
        assert_eq!(consolidated.counterparty, None, "a consolidation has no other side");
        assert_eq!(consolidated.pays_for, None, "its parent was already mined");
    }

    #[tokio::test]
    async fn a_child_of_a_pending_send_is_recorded_as_the_speed_up_it_is() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);
        let root = tx_paying(&[(theirs.script_pubkey(), FUNDED_SAT)]);
        let incoming = tx_spending(&root, 0, &[(ours.script_pubkey(), RECEIVED_SAT)]);
        let outgoing = tx_spending(
            &incoming,
            0,
            &[(theirs.script_pubkey(), SENT_SAT), (ours.script_pubkey(), CHANGE_SAT)],
        );
        let child = tx_spending(&outgoing, 1, &[(ours.script_pubkey(), RETURNED_SAT)]);

        let fake = FakeChain::new();
        fake.tip(TIP, BLOCK_UNIX_SECONDS);
        fake.header(BLOCK_UNIX_SECONDS);
        fake.history(&[
            (incoming.compute_txid(), i32::try_from(MINED_AT).unwrap()),
            (outgoing.compute_txid(), 0),
            (child.compute_txid(), -1),
        ]);
        fake.unspent(&[(child.compute_txid(), 0, RETURNED_SAT, 0)]);
        let mut history = vec![incoming.clone(), outgoing.clone(), child.clone()];
        history.sort_by_key(Transaction::compute_txid);
        fake.queue_transactions(&history);
        fake.queue_transactions(from_ref(&root));

        fake.server.serves_bitcoin();
        let client = fake.server.client().await.unwrap();
        let watched = vec![WatchedScript {
            address_id: 7,
            script: ours.script(),
            cursor: None,
            pending: Arc::default(),
        }];
        let outcome = run(&BITCOIN, &client, &watched, &FakeEventSink::new()).await.unwrap();
        let address = &outcome.addresses[0];
        let wanted = child.compute_txid().to_string();
        let record = address.records.iter().find(|record| record.txid.value() == wanted).unwrap();
        assert_eq!(
            record.pays_for,
            Some(TxId::new(BITCOIN.chain, outgoing.compute_txid().to_string()))
        );
        assert_eq!(record.direction, TxDirection::SelfTransfer);
        assert!(record.amount.is_zero(), "the change it pays back is not an amount moved");
        assert_eq!(record.fee, Some(units(CHANGE_SAT - RETURNED_SAT)));
        let paid = address
            .records
            .iter()
            .find(|record| record.txid.value() == outgoing.compute_txid().to_string())
            .unwrap();
        assert_eq!((paid.amount, paid.pays_for.as_ref()), (units(SENT_SAT), None));
    }

    #[tokio::test]
    async fn rounds_settle_the_coins_first_and_then_the_history_newest_first() {
        let chain = chain();
        let older = tx_paying(&[(chain.ours.script_pubkey(), SENT_SAT)]);
        let newer = tx_paying(&[(chain.ours.script_pubkey(), CHANGE_SAT)]);
        let mined = |height| i32::try_from(height).expect("a height fits");
        chain.fake.history(&[
            (older.compute_txid(), mined(MINED_AT - 2)),
            (newer.compute_txid(), mined(MINED_AT - 1)),
            (chain.payment.compute_txid(), mined(MINED_AT)),
        ]);
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let watched = chain.watched(None);
        let snapshot = Snapshot::fetch(&client, &watched).await.unwrap();

        let round = snapshot.next_round(&watched, 1);
        let wanted = BTreeSet::from([chain.payment.compute_txid(), newer.compute_txid()]);
        assert_eq!(round.txids, wanted, "the coin's transaction and the newest of the rest");
        let mut fetched = Fetched::default();
        let served = |tx: &Transaction| ServedTx { tx: tx.clone(), is_hogex: false };
        fetched.add(vec![
            served(&chain.payment),
            served(&newer),
            served(&chain.funding),
            served(&older),
        ]);
        let first = reconcile(&BITCOIN, &watched, &snapshot, &round, &fetched, &events);
        fetched.keep_later(&round);
        assert_eq!(fetched.txs.len(), 1, "only what a later round decodes is kept");
        let address = &first.addresses[0];
        assert_eq!(address.cursor.balance(), units(RECEIVED_SAT));
        assert_eq!(address.records.len(), 2);
        assert!(!first.progress(&BITCOIN).is_history_complete);
        assert_eq!(first.progress(&BITCOIN).synced_height, None);
        let stored = SyncCursor::decode(&address.cursor.encode()).expect("a partial cursor");
        assert_eq!(stored, address.cursor);
        assert!(
            !stored.matches(None),
            "a partial cursor matches no history, an empty one included"
        );

        let watched = chain.watched(Some(stored));
        let round = snapshot.next_round(&watched, 1);
        assert_eq!(round.txids, BTreeSet::from([older.compute_txid()]));
        assert!(fetched.missing(&round).is_empty(), "the first round's read is reused");
        let last = reconcile(&BITCOIN, &watched, &snapshot, &round, &fetched, &events);
        assert!(last.progress(&BITCOIN).is_history_complete);
        assert_eq!(last.addresses[0].records.len(), 1, "nothing is reported twice");
        assert_eq!(last.addresses[0].cursor.balance(), units(RECEIVED_SAT));
        assert!(last.addresses[0].cursor.digest().is_some());
    }

    #[tokio::test]
    async fn a_short_batch_fails_the_pass_instead_of_persisting_a_zero() {
        let chain = chain();
        let mined = i32::try_from(MINED_AT).unwrap();
        chain.fake.history(&[
            (chain.payment.compute_txid(), mined),
            (chain.funding.compute_txid(), mined),
        ]);
        chain.fake.server.always(
            Method::GetTransaction,
            Answer::Each(vec![format!("\"{}\"", hex::encode(serialize(&chain.payment)))]),
        );
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let outcome = run(&BITCOIN, &client, &chain.watched(None), &events).await;
        assert!(
            matches!(
                outcome,
                Err(UtxoError::Electrum(ElectrumError::BatchLength {
                    requested: 2,
                    received: 1,
                    ..
                }))
            ),
            "a short answer must not become an empty history: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_address_with_no_history_syncs_to_an_empty_set() {
        let chain = chain();
        chain.fake.history(&[]);
        chain.fake.unspent(&[]);
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let outcome = run(&BITCOIN, &client, &chain.watched(None), &events).await.unwrap();

        let address = &outcome.addresses[0];
        assert!(address.coins.is_empty());
        assert!(address.records.is_empty());
        assert_eq!(address.cursor.digest(), None);
        assert_eq!(address.cursor.balance(), Amount::ZERO);
    }

    #[tokio::test]
    async fn a_pass_with_nothing_to_watch_still_reads_the_tip() {
        let chain = chain();
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let outcome = run(&BITCOIN, &client, &[], &events).await.unwrap();
        assert_eq!(outcome.tip_height, TIP);
        assert!(outcome.addresses.is_empty());
        assert!(outcome.live_outpoints().is_empty());
        assert!(events.drain().is_empty());
    }
}
