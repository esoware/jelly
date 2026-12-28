use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bitcoin::{OutPoint, Script, ScriptBuf, Transaction, Txid, block};
use jelly_core::{
    Amount, AssetId, ChainSyncProgress, EndpointLabel, EventSink, TxOutcome, TxRecord, WalletEvent,
    confirmations,
};
use jelly_electrum::{ElectrumClient, HistoryDigest, HistoryEntry, Tip, Unspent};

use crate::cursor::{CursorPending, CursorUtxo, SyncCursor};
use crate::error::UtxoError;
use crate::params::{BumpMethod, UtxoParams};
use crate::prevout::PrevoutMap;
use crate::record::{Confirmed, Viewpoint, tx_record};
use crate::script::SpendableScript;
use crate::unsettled::Unsettled;
use crate::unspent::{Funding, RefusedUnspent, verified_unspents};
use crate::utxo::Utxo;
use crate::verify::{Commitment, is_signed};

pub(crate) const CONFIRMATION_WATCH_DEPTH: u32 = 6;

#[derive(Debug, Clone)]
pub(crate) struct WatchedScript<'a> {
    pub(crate) address_id: i64,
    pub(crate) script: &'a SpendableScript,
    pub(crate) cursor: Option<SyncCursor>,
    /// Decoded by an earlier pass this session.
    pub(crate) pending: Arc<[PendingTx]>,
    /// This session has read its coins. A right history says nothing about those an earlier session
    /// stored.
    pub(crate) has_listed_coins: bool,
}

impl WatchedScript<'_> {
    fn verified(&self) -> &[CursorUtxo] {
        self.cursor.as_ref().map_or(&[][..], SyncCursor::coins)
    }

    fn known_history(&self) -> Vec<HistoryEntry> {
        self.cursor.as_ref().map_or_default(SyncCursor::history)
    }
}

/// Kept between passes. A replacement has to outbid every descendant it evicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingTx {
    pub(crate) txid: Txid,
    pub(crate) decoded: Arc<Decoded>,
    pub(crate) record: TxRecord,
    /// The whole transaction's, whoever paid it.
    pub(crate) fee: Option<Amount>,
}

/// Kept because a bump checks who signed for what it takes back.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub(crate) tx: Transaction,
    /// What `tx` spends, as far as a server knew it.
    pub(crate) prevouts: PrevoutMap,
}

impl From<&PendingTx> for CursorPending {
    fn from(tx: &PendingTx) -> Self {
        Self {
            txid: tx.txid,
            direction: tx.record.direction,
            spends: spends_of(&tx.decoded.tx),
            fee: tx.fee,
            height: None,
        }
    }
}

impl PendingTx {
    fn confirmed(&self, at: Confirmed, tip_height: u32) -> TxRecord {
        let mut record = self.record.clone();
        record.height = Some(u64::from(at.height));
        record.timestamp = at.unix_seconds;
        record.confirmations = confirmations(record.height, u64::from(tip_height));
        record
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
    let Some(height) = item.height else {
        return decoded.map_or(Step::Decode, Step::Pending);
    };
    if entry.cursor.as_ref().is_some_and(|cursor| cursor.is_seen_at(item.txid, height)) {
        return Step::Unchanged;
    }
    decoded.map_or(Step::Decode, Step::Confirm)
}

#[derive(Debug, Clone)]
pub(crate) struct AddressPass {
    pub(crate) index: usize,
    pub(crate) address_id: i64,
    pub(crate) coins: Vec<Utxo>,
    pub(crate) records: Vec<TxRecord>,
    pub(crate) dropped: Vec<Txid>,
    pub(crate) cursor: SyncCursor,
    pub(crate) refused: Vec<RefusedUnspent>,
    pub(crate) pending: Vec<PendingTx>,
    pub(crate) has_listed_coins: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PassOutcome {
    pub(crate) tip_height: u32,
    pub(crate) addresses: Vec<AddressPass>,
    pub(crate) is_caught_up: bool,
    has_refused: bool,
    /// What this round read that spends the wallet's coins without its signature.
    pub(crate) unsigned: Vec<Txid>,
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
    pub(crate) server: EndpointLabel,
    pub(crate) tip: Tip,
    pub(crate) histories: Vec<Vec<HistoryEntry>>,
    /// Keyed by watch index. An address changed exactly when it has an entry here.
    unspents: BTreeMap<usize, Vec<Unspent>>,
    /// Their `histories` come from their cursors, not from the server.
    pub(crate) refused: BTreeSet<usize>,
    /// What the server no longer calls mined, though it lay deeper than reorganizations reach. One
    /// server that lost part of its index says that too.
    taken_back: BTreeMap<usize, BTreeSet<Txid>>,
    /// For each address, its transactions and the wallet's other addresses in them.
    shared: Vec<BTreeSet<(Txid, i64)>>,
    /// What this pass read that spends the wallet's coins without its signature, by the height its
    /// history gives. The next pass reads it again, since another server can have the right
    /// witness.
    unsigned: BTreeMap<Txid, Option<u32>>,
    /// The cursors [`Self::forget_reshared`] took transactions from, until a round reads those
    /// again.
    remembered: BTreeMap<usize, SyncCursor>,
}

impl Snapshot {
    pub(crate) async fn fetch(
        client: &ElectrumClient,
        watched: &[WatchedScript<'_>],
        tip: Tip,
    ) -> Result<Self, UtxoError> {
        let scripts: Vec<ScriptBuf> =
            watched.iter().map(|entry| entry.script.script_pubkey().to_owned()).collect();
        let mut refused: BTreeSet<usize> = BTreeSet::new();
        let mut refusal = None;
        let mut histories: Vec<Vec<HistoryEntry>> = Vec::with_capacity(watched.len());
        for (index, listed) in client.histories(&scripts).await?.into_iter().enumerate() {
            histories.push(listed.unwrap_or_else(|error| {
                refused.insert(index);
                refusal = Some(error);
                watched[index].known_history()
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
                let is_current = entry.has_listed_coins
                    && entry.cursor.as_ref().is_some_and(|cursor| {
                        cursor.matches(HistoryDigest::of(history))
                            && cursor.reshared(history, &shared[*index]).is_empty()
                    });
                !is_current
                    || history.iter().any(|item| {
                        item.height.is_none()
                            && !entry.pending.iter().any(|tx| tx.txid == item.txid)
                    })
            })
            .map(|(index, _)| index)
            .collect();

        // Unspents go before transactions, so a coin funded after the history read still
        // gets verified this pass.
        let changed_scripts: Vec<ScriptBuf> =
            changed.iter().map(|&index| watched[index].script.script_pubkey().to_owned()).collect();
        let mut unspents = BTreeMap::new();
        for (index, listed) in changed.into_iter().zip(client.unspents(&changed_scripts).await?) {
            match listed {
                Ok(listed) => {
                    unspents.insert(index, listed);
                }
                Err(error) => {
                    refused.insert(index);
                    refusal = Some(error);
                    histories[index] = watched[index].known_history();
                }
            }
        }
        if let Some(error) = refusal
            && refused.len() == watched.len()
        {
            return Err(error.into());
        }
        let taken_back = watched
            .iter()
            .zip(&histories)
            .enumerate()
            .filter_map(|(index, (entry, history))| {
                let missing = entry.cursor.as_ref()?.unsettled_by(history, tip.height);
                (!missing.is_empty()).then_some((index, missing))
            })
            .collect();

        Ok(Self {
            server: client.label().clone(),
            tip,
            histories,
            unspents,
            refused,
            taken_back,
            shared,
            unsigned: BTreeMap::new(),
            remembered: BTreeMap::new(),
        })
    }

    /// Leaves each address that lists one of `txids` as its cursor has it.
    pub(crate) fn refuse_listing(
        &mut self,
        txids: &BTreeSet<Txid>,
        watched: &mut [WatchedScript<'_>],
    ) {
        let listing: Vec<usize> = self
            .unspents
            .iter()
            .filter(|(index, listed)| {
                let history = self.histories[**index].iter().map(|item| item.txid);
                let coins = listed.iter().map(|unspent| unspent.outpoint.txid);
                history.chain(coins).any(|txid| txids.contains(&txid))
            })
            .map(|(index, _)| *index)
            .collect();
        for index in listing {
            if let Some(cursor) = self.remembered.remove(&index) {
                watched[index].cursor = Some(cursor);
            }
            self.refuse(index, watched);
        }
    }

    fn refuse(&mut self, index: usize, watched: &[WatchedScript<'_>]) {
        self.unspents.remove(&index);
        self.histories[index] = watched[index].known_history();
        self.refused.insert(index);
    }

    pub(crate) fn takes_back_settled(&self) -> bool {
        !self.taken_back.is_empty()
    }

    /// Whether [`Self::agree`] kept something this server takes back.
    pub(crate) fn is_overruled(&self) -> bool {
        self.taken_back.keys().any(|index| self.refused.contains(index))
    }

    /// Lets a settled transaction go only when every server that serves its address takes it back,
    /// since a reorganization that deep is real then. One server alone is believed only when there
    /// is no other to ask.
    pub(crate) fn agree(
        snapshots: &mut [Self],
        watched: &[WatchedScript<'_>],
        is_only_server: bool,
    ) {
        let is_agreed = |index: usize, taken_back: &BTreeSet<Txid>| {
            let mut serving = snapshots.iter().filter(|other| !other.refused.contains(&index));
            let is_heard = is_only_server || serving.clone().nth(1).is_some();
            is_heard
                && serving.all(|other| {
                    let theirs = other.taken_back.get(&index);
                    theirs.is_some_and(|theirs| taken_back.is_subset(theirs))
                })
        };
        let disputed: Vec<Vec<usize>> = snapshots
            .iter()
            .map(|snapshot| {
                let doubts = snapshot.taken_back.iter();
                let disputed = doubts.filter(|(index, txids)| !is_agreed(**index, txids));
                disputed.map(|(index, _)| *index).collect()
            })
            .collect();
        for (snapshot, indexes) in snapshots.iter_mut().zip(disputed) {
            for index in indexes {
                snapshot.refuse(index, watched);
            }
        }
    }

    /// Call before the first round. An address the user added or deleted changes who paid what in
    /// the transactions it shares with the others.
    ///
    /// No round reads a refused address again, so its cursor keeps them until a server serves it.
    pub(crate) fn forget_reshared(&mut self, watched: &mut [WatchedScript<'_>]) {
        for &index in self.unspents.keys() {
            if let Some(cursor) = &mut watched[index].cursor {
                let reshared = cursor.reshared(&self.histories[index], &self.shared[index]);
                if !reshared.is_empty() {
                    self.remembered.insert(index, cursor.clone());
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
                    .map(|unspent| unspent.outpoint.txid)
                    .filter(|txid| !self.unsigned.contains_key(txid)),
            );
            for item in &self.histories[index] {
                if matches!(step(entry, item), Step::Decode)
                    && !self.unsigned.contains_key(&item.txid)
                {
                    undecoded.insert(item.txid, item.height);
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
                    Step::Decode | Step::Confirm(_) => heights.extend(item.height),
                    Step::Pending(_) | Step::Unchanged => {}
                }
            }
        }
        Round { txids, heights, later }
    }
}

/// A forged transaction can spend any coin a server knows of, so without this check it could
/// settle a real payment as replaced and pay the wallet coins that don't exist.
fn unsigned_among(
    params: &UtxoParams,
    round: &Round,
    txs: &BTreeMap<Txid, Transaction>,
    prevouts: &PrevoutMap,
    own_scripts: &[&Script],
) -> Vec<Txid> {
    // Electron Cash signs with Schnorr, which `secp256k1` can't check, and a send that fails would
    // vanish.
    if params.has_fork_id {
        return Vec::new();
    }
    txs.iter()
        .filter(|(txid, _)| round.txids.contains(*txid))
        .filter(|(_, tx)| !is_signed(tx, prevouts, own_scripts, Commitment::Any))
        .map(|(txid, _)| *txid)
        .collect()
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

impl Round {
    pub(crate) fn leave_out(&mut self, unread: &BTreeSet<Txid>) {
        self.txids.retain(|txid| !unread.contains(txid));
    }
}

/// Outlives a pass cut short, so the next one fetches only what is missing. Each transaction
/// was checked against its id, so any server may serve any of them.
///
/// The id doesn't cover a witness, so a damaged one costs its transaction a pass.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    txs: BTreeMap<Txid, Transaction>,
    pub(crate) headers: BTreeMap<u32, block::Header>,
}

impl Fetched {
    pub(crate) fn add(&mut self, served: impl IntoIterator<Item = Transaction>) {
        self.txs.extend(served.into_iter().map(|tx| (tx.compute_txid(), tx)));
    }

    pub(crate) fn lacking<'a>(&self, txids: impl IntoIterator<Item = &'a Txid>) -> Vec<Txid> {
        txids.into_iter().filter(|txid| !self.txs.contains_key(*txid)).copied().collect()
    }

    pub(crate) fn missing(&self, round: &Round) -> Vec<Txid> {
        self.lacking(&round.txids)
    }

    /// Call once the round itself has been asked for.
    pub(crate) fn missing_parents(&self, round: &Round) -> Vec<Txid> {
        let read = round.txids.iter().filter_map(|txid| self.txs.get(txid));
        let parents: BTreeSet<Txid> = read.flat_map(|tx| self.lacking_parents(tx)).collect();
        parents.into_iter().collect()
    }

    fn lacking_parents<'a>(&'a self, tx: &'a Transaction) -> impl Iterator<Item = Txid> + 'a {
        tx.input
            .iter()
            .filter(|_| !tx.is_coinbase())
            .map(|txin| txin.previous_output.txid)
            .filter(|parent| !self.txs.contains_key(parent))
    }

    /// What of the round no server returned, or not with all of its parents. Without those nothing
    /// can say who signed it.
    pub(crate) fn unread(&self, round: &Round) -> BTreeSet<Txid> {
        let is_read = |txid: &Txid| {
            self.txs.get(txid).is_some_and(|tx| self.lacking_parents(tx).next().is_none())
        };
        round.txids.iter().filter(|txid| !is_read(txid)).copied().collect()
    }

    /// Rounds go newest first, so a round's parents are often history a later one decodes.
    pub(crate) fn keep_later(&mut self, round: &Round) {
        self.txs.retain(|txid, _| round.later.contains(txid));
        self.headers.clear();
    }
}

/// Changes only what `snapshot` remembers between rounds, so a failed round leaves stored cursors intact and
/// a reorg needs no special case.
pub(crate) fn reconcile(
    params: &UtxoParams,
    watched: &[WatchedScript<'_>],
    snapshot: &mut Snapshot,
    round: &Round,
    fetched: &Fetched,
    events: &dyn EventSink,
) -> PassOutcome {
    let mut addresses = Vec::with_capacity(watched.len());
    let prevouts = PrevoutMap::index(fetched.txs.values());
    let heights = heights_of(&snapshot.histories);
    let own_scripts: Vec<&Script> =
        watched.iter().map(|entry| entry.script.script_pubkey()).collect();
    let unsigned = unsigned_among(params, round, &fetched.txs, &prevouts, &own_scripts);
    let height_of = |txid: &Txid| heights.get(txid).copied().flatten();
    snapshot.unsigned.extend(unsigned.iter().map(|txid| (*txid, height_of(txid))));
    snapshot.remembered.clear();
    let snapshot = &*snapshot;
    let replaced = replaced_pending(
        params,
        watched,
        &heights,
        round,
        &fetched.txs,
        &prevouts,
        &snapshot.unsigned,
    );
    let funding = Funding {
        params,
        txs: &fetched.txs,
        prevouts: &prevouts,
        own_scripts,
        unsigned: &snapshot.unsigned,
    };
    let read = Read {
        tip_height: snapshot.tip.height,
        round,
        headers: &fetched.headers,
        funding: &funding,
        replaced: &replaced,
        heights: &heights,
    };
    let tip = u64::from(snapshot.tip.height);
    let progress = ChainSyncProgress::at_tip(params.chain, tip, false);
    events.try_emit(WalletEvent::SyncProgress(progress));
    for ((index, entry), history) in watched.iter().enumerate().zip(&snapshot.histories) {
        // An address without a cursor always counts as changed, unless the server refused it.
        match (snapshot.unspents.get(&index), entry.cursor.as_ref()) {
            (Some(listed), _) => {
                let mut address = refreshed(params, index, entry, history, listed, &read);
                address.cursor.share(&snapshot.shared[index]);
                addresses.push(address);
            }
            (None, Some(cursor)) => {
                let unsigned = &snapshot.unsigned;
                addresses
                    .push(restored(params, index, entry, cursor, history, &replaced, unsigned));
            }
            (None, None) => {}
        }
    }

    let is_caught_up = addresses
        .iter()
        .filter(|address| !snapshot.refused.contains(&address.index))
        .all(|address| !address.cursor.is_partial());
    PassOutcome {
        tip_height: snapshot.tip.height,
        addresses,
        is_caught_up,
        has_refused: !snapshot.refused.is_empty(),
        unsigned,
    }
}

/// A replacement can leave an address out, so nothing new in its history settles the original.
fn restored(
    params: &UtxoParams,
    index: usize,
    entry: &WatchedScript<'_>,
    cursor: &SyncCursor,
    history: &[HistoryEntry],
    replaced: &BTreeSet<Txid>,
    unsigned: &BTreeMap<Txid, Option<u32>>,
) -> AddressPass {
    // A pass cut short after advancing the cursor can leave a pending transaction the
    // history no longer holds.
    let pending = entry
        .pending
        .iter()
        .filter(|tx| history.iter().any(|item| item.txid == tx.txid && item.height.is_none()))
        .cloned()
        .collect();
    let records: Vec<TxRecord> = cursor
        .pending()
        .iter()
        .filter(|tx| replaced.contains(&tx.txid))
        .map(|tx| settled(params, entry.address_id, tx))
        .collect();
    let mut cursor = cursor.clone();
    cursor.settle(replaced);
    cursor.disown(unsigned);
    AddressPass {
        index,
        address_id: entry.address_id,
        coins: cursor.restore(entry.script),
        records,
        dropped: Vec::new(),
        cursor,
        refused: Vec::new(),
        pending,
        has_listed_coins: entry.has_listed_coins,
    }
}

fn heights_of(histories: &[Vec<HistoryEntry>]) -> HashMap<Txid, Option<u32>> {
    let mut heights: HashMap<Txid, Option<u32>> = HashMap::new();
    for item in histories.iter().flatten() {
        let height = item.height;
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
fn refreshed(
    params: &UtxoParams,
    index: usize,
    entry: &WatchedScript<'_>,
    history: &[HistoryEntry],
    listed: &[Unspent],
    read: &Read<'_>,
) -> AddressPass {
    let Read { tip_height, round, headers, funding, replaced, heights } = *read;
    let unsigned = funding.unsigned;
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
        let confirmed = item.height.map(|height| Confirmed {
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
            // Counts as read, or the pass would ask for it again until its deadline.
            Step::Decode if confirmed.is_none() && unsigned.contains_key(&item.txid) => {}
            Step::Decode if !round.txids.contains(&item.txid) => continue,
            Step::Decode => {
                let tx = &funding.txs[&item.txid];
                let (record, fee) =
                    tx_record(params, &viewpoint, tx, funding.prevouts, confirmed, tip_height);
                let decoded = PendingTx {
                    txid: item.txid,
                    decoded: Arc::new(Decoded {
                        tx: tx.clone(),
                        prevouts: funding.prevouts.spent_by(tx),
                    }),
                    record: record.clone(),
                    fee,
                };
                remembered
                    .push(CursorPending { height: item.height, ..CursorPending::from(&decoded) });
                if confirmed.is_none() {
                    pending.push(decoded);
                }
                records.push(record);
            }
        }
        read_history.push(*item);
    }
    for left in left_pending(entry) {
        if replaced.contains(&left.txid) {
            records.push(settled(params, entry.address_id, &left));
        } else if !read_history.iter().any(|item| item.txid == left.txid) {
            remembered.push(CursorPending { height: None, ..left });
        }
    }
    // An old send with a signature no node relays any more fails the check too, so a mined one
    // keeps its record, but it can't come back as pending.
    remembered.retain(|tx| {
        let depth = confirmations(tx.height.map(u64::from), u64::from(tip_height));
        depth < CONFIRMATION_WATCH_DEPTH && !unsigned.contains_key(&tx.txid)
    });
    let dropped = entry
        .cursor
        .iter()
        .flat_map(SyncCursor::mined)
        .map(|(txid, _)| txid)
        .filter(|txid| !heights.contains_key(txid) || unsigned.get(txid) == Some(&None))
        .collect();

    let cursor = if read_history.len() == history.len() {
        // Without a digest the next pass asks again for the coins this server misstated.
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
        refused,
        pending,
        has_listed_coins: true,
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
    /// BIP-125 lets only a transaction that pays more replace another, so a server that lists the
    /// cheaper one never took the other.
    ///
    /// Where nodes keep the one they saw first, a dearer one says nothing until it is mined.
    fn beats(&self, params: &UtxoParams, tx: &CursorPending) -> bool {
        let is_dearer = || self.fee.zip(tx.fee).is_some_and(|(paid, evicted)| paid > evicted);
        let can_replace = matches!(params.bump_method, Some(BumpMethod::Replace { .. }));
        self.spends.iter().any(|outpoint| tx.spends.contains(outpoint))
            && (self.is_mined || (can_replace && is_dearer()))
    }
}

/// Only a transaction gone from every history counts. A server that still lists one
/// hasn't seen it replaced.
fn replaced_pending(
    params: &UtxoParams,
    watched: &[WatchedScript<'_>],
    heights: &HashMap<Txid, Option<u32>>,
    round: &Round,
    txs: &BTreeMap<Txid, Transaction>,
    prevouts: &PrevoutMap,
    unsigned: &BTreeMap<Txid, Option<u32>>,
) -> BTreeSet<Txid> {
    let is_mined = |txid: &Txid| heights.get(txid).is_some_and(Option::is_some);
    // An older version stored forged ones, so one a cursor remembers waits for its round.
    let can_settle = |txid: &Txid| !unsigned.contains_key(txid) && !round.later.contains(txid);
    let mut gone = Unsettled::default();
    let mut rivals: Vec<Rival> = Vec::new();
    for tx in watched.iter().flat_map(left_pending) {
        if !heights.contains_key(&tx.txid) {
            gone.extend([&tx]);
        } else if can_settle(&tx.txid) {
            rivals.push(Rival { spends: tx.spends, is_mined: is_mined(&tx.txid), fee: tx.fee });
        }
    }
    let read = txs.iter().filter(|(txid, _)| {
        round.txids.contains(*txid) && !gone.contains(txid) && can_settle(txid)
    });
    rivals.extend(read.map(|(txid, tx)| Rival {
        spends: spends_of(tx),
        is_mined: is_mined(txid),
        fee: prevouts.fee_of(tx),
    }));
    let replaced = gone
        .iter()
        .filter(|tx| rivals.iter().any(|rival| rival.beats(params, tx)))
        .map(|tx| tx.txid)
        .collect();
    gone.with_descendants(replaced)
}

fn spends_of(tx: &Transaction) -> Vec<OutPoint> {
    tx.input.iter().map(|txin| txin.previous_output).collect()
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

    use jelly_core::{ScriptKind, TxDirection, TxId, test_util::FakeEventSink};

    use super::*;
    use crate::fixtures::{BITCOIN, RECEIVED_SAT, Received, received};
    use crate::test_util::{
        BLOCK_UNIX_SECONDS, FakeChain, MINED_AT, TIP, TestKey, signed_by, test_key, tx_paying,
        tx_spending, units,
    };

    const SENT_SAT: u64 = 50_000;
    const CHANGE_SAT: u64 = 120_000;
    const RETURNED_SAT: u64 = 110_000;

    const TIP_NOW: Tip = Tip { height: TIP, unix_seconds: BLOCK_UNIX_SECONDS };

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
        fn spending(
            &self,
            funding: &Transaction,
            vout: u32,
            outputs: &[(ScriptBuf, u64)],
        ) -> Transaction {
            let unsigned = tx_spending(funding, vout, outputs);
            signed_by(&BITCOIN, &[&self.ours], &[funding], unsigned)
        }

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
                has_listed_coins: false,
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
        let mut snapshot = Snapshot::fetch(client, watched, client.tip().await?).await?;
        let mut watched = watched.to_vec();
        snapshot.forget_reshared(&mut watched);
        let watched = watched.as_slice();
        let round = snapshot.next_round(watched, usize::MAX);
        let mut fetched = Fetched::default();
        fetched.add(client.txs(&fetched.missing(&round)).await?.into_iter().flatten());
        fetched.add(client.txs(&fetched.missing_parents(&round)).await?.into_iter().flatten());
        assert!(fetched.unread(&round).is_empty());
        let heights: Vec<u32> = round.heights.iter().copied().collect();
        let headers = client.block_headers(&heights).await?;
        fetched.headers.extend(heights.into_iter().zip(headers));
        Ok(reconcile(params, watched, &mut snapshot, &round, &fetched, events))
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
                has_listed_coins: false,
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
            .map(|entry| WatchedScript {
                pending: decoded.pending.clone().into(),
                has_listed_coins: true,
                ..entry
            })
            .collect();
        let quiet = run(&BITCOIN, &client, &known, &events).await.unwrap();
        let address = &quiet.addresses[0];
        assert_eq!(address.cursor, decoded.cursor);
        assert_eq!(address.pending, decoded.pending, "the pending set carries over");

        chain.serve_two_rounds();
        let later = chain.watched(Some(decoded.cursor));
        let refetched = run(&BITCOIN, &client, &later, &events).await.unwrap();
        let address = &refetched.addresses[0];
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
            decoded: Arc::new(Decoded { tx: tx.clone(), prevouts: PrevoutMap::default() }),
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
                has_listed_coins: false,
            },
            WatchedScript {
                address_id: 8,
                script: other.script(),
                cursor: None,
                pending: decoded,
                has_listed_coins: true,
            },
        ];
        let mined = HistoryEntry { txid: replacement.compute_txid(), height: Some(MINED_AT) };
        let heights = heights_of(&[vec![mined], Vec::new()]);

        let txs = BTreeMap::from([(replacement.compute_txid(), replacement)]);
        let round = Round {
            txids: txs.keys().copied().collect(),
            heights: BTreeSet::new(),
            later: BTreeSet::new(),
        };
        let unsigned = BTreeMap::new();
        let prevouts = PrevoutMap::index(txs.values());
        assert_eq!(
            replaced_pending(&BITCOIN, &watched, &heights, &round, &txs, &prevouts, &unsigned),
            BTreeSet::from([original.compute_txid(), later.compute_txid()])
        );
        let unread = BTreeMap::new();
        assert!(
            replaced_pending(&BITCOIN, &watched, &heights, &round, &unread, &prevouts, &unsigned)
                .is_empty(),
            "a transaction gone from the history with nothing seen to conflict with it may \
             still confirm"
        );
    }

    #[tokio::test]
    async fn a_history_that_spends_as_well_as_receives_classifies_every_record() {
        let chain = chain();
        let Chain { ours, theirs, funding: root, payment: incoming, fake } = &chain;
        let outgoing = chain.spending(
            incoming,
            0,
            &[(theirs.script_pubkey(), SENT_SAT), (ours.script_pubkey(), CHANGE_SAT)],
        );
        let self_pay = chain.spending(&outgoing, 1, &[(ours.script_pubkey(), RETURNED_SAT)]);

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
        fake.queue_transactions(from_ref(root));

        let client = chain.client().await;
        let events = FakeEventSink::new();
        let outcome = run(&BITCOIN, &client, &chain.watched(None), &events).await.unwrap();

        let address = &outcome.addresses[0];
        assert_eq!(Utxo::total(&address.coins), units(RETURNED_SAT));
        let by_txid = |tx: &Transaction| {
            let wanted = tx.compute_txid().to_string();
            address.records.iter().find(|record| record.txid.value() == wanted).cloned()
        };

        let received = by_txid(incoming).expect("the incoming record");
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
        let chain = chain();
        let Chain { ours, theirs, funding: root, payment: incoming, fake } = &chain;
        let outgoing = chain.spending(
            incoming,
            0,
            &[(theirs.script_pubkey(), SENT_SAT), (ours.script_pubkey(), CHANGE_SAT)],
        );
        let child = chain.spending(&outgoing, 1, &[(ours.script_pubkey(), RETURNED_SAT)]);
        fake.history(&[
            (incoming.compute_txid(), i32::try_from(MINED_AT).unwrap()),
            (outgoing.compute_txid(), 0),
            (child.compute_txid(), -1),
        ]);
        fake.unspent(&[(child.compute_txid(), 0, RETURNED_SAT, 0)]);
        let mut history = vec![incoming.clone(), outgoing.clone(), child.clone()];
        history.sort_by_key(Transaction::compute_txid);
        fake.queue_transactions(&history);
        fake.queue_transactions(from_ref(root));

        let client = chain.client().await;
        let outcome =
            run(&BITCOIN, &client, &chain.watched(None), &FakeEventSink::new()).await.unwrap();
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

    /// No server lists the send any more, and an older version remembered both forged conflicts.
    #[tokio::test]
    async fn forged_transactions_neither_settle_a_send_in_an_early_round_nor_hold_up_the_rest() {
        let chain = chain();
        let conflicts = [1_000, 2_000, 3_000].map(|fee| {
            tx_spending(
                &chain.payment,
                0,
                &[(chain.theirs.script_pubkey(), RECEIVED_SAT - SENT_SAT - fee)],
            )
        });
        let [send, forged @ ..] = &conflicts;
        let remembered = |tx: &Transaction, fee| CursorPending {
            txid: tx.compute_txid(),
            direction: TxDirection::Outgoing,
            spends: spends_of(tx),
            fee: Some(units(fee)),
            height: None,
        };
        let kept = remembered(send, 1_000);
        let pending =
            vec![kept.clone(), remembered(&forged[0], 2_000), remembered(&forged[1], 3_000)];
        let mut cursor = SyncCursor::new(None, &[], &[], pending);

        chain.fake.history(&[
            (forged[0].compute_txid(), 0),
            (forged[1].compute_txid(), 0),
            (chain.payment.compute_txid(), i32::try_from(MINED_AT).unwrap()),
        ]);
        chain.fake.unspent(&[]);
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let mut snapshot =
            Snapshot::fetch(&client, &chain.watched(Some(cursor.clone())), TIP_NOW).await.unwrap();
        let mut decoded = Vec::new();
        for _ in 0..3 {
            let watched = chain.watched(Some(cursor));
            let round = snapshot.next_round(&watched, 1);
            let mut fetched = Fetched::default();
            let served = [&forged[0], &forged[1], &chain.payment, &chain.funding];
            fetched.add(served.map(Transaction::clone));
            let outcome = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
            let [address] = <[AddressPass; 1]>::try_from(outcome.addresses).unwrap();
            decoded.extend(address.records.into_iter().map(|record| record.txid));
            cursor = address.cursor;
        }
        assert!(!cursor.is_partial(), "each round of one takes the next, not a forged one again");
        assert_eq!(decoded, [BITCOIN.txid(chain.payment.compute_txid())]);
        assert_eq!(cursor.pending(), [kept]);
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
        let mut snapshot = Snapshot::fetch(&client, &watched, TIP_NOW).await.unwrap();

        let round = snapshot.next_round(&watched, 1);
        let wanted = BTreeSet::from([chain.payment.compute_txid(), newer.compute_txid()]);
        assert_eq!(round.txids, wanted, "the coin's transaction and the newest of the rest");
        let mut fetched = Fetched::default();
        let served = [&chain.payment, &newer, &chain.funding, &older];
        fetched.add(served.map(Transaction::clone));
        let first = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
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
        let last = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
        assert!(last.progress(&BITCOIN).is_history_complete);
        assert_eq!(last.addresses[0].records.len(), 1, "nothing is reported twice");
        assert_eq!(last.addresses[0].cursor.balance(), units(RECEIVED_SAT));
        assert!(last.addresses[0].cursor.digest().is_some());
    }
}
