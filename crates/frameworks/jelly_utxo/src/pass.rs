use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bitcoin::{OutPoint, Script, ScriptBuf, Transaction, Txid, block};
use jelly_core::{
    Amount, AssetId, ChainSyncProgress, EndpointLabel, EventSink, TxOutcome, TxRecord, WalletEvent,
    confirmations,
};
use jelly_electrum::{ElectrumClient, HistoryEntry, Tip, Unspent};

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

/// A transaction in the mempool, kept because a bump checks who signed for what it takes back.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub(crate) tx: Transaction,
    /// What `tx` spends, as far as a server knew it.
    pub(crate) prevouts: PrevoutMap,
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
    /// Everything read so far that a history lists in the mempool.
    pub(crate) decoded: BTreeMap<Txid, Arc<Decoded>>,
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
        fetched: &Fetched,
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

        let changed: Vec<usize> = watched
            .iter()
            .enumerate()
            .filter(|(index, _)| !refused.contains(index))
            .filter(|(index, entry)| {
                let history = &histories[*index];
                let is_current = entry.has_listed_coins
                    && entry.cursor.as_ref().is_some_and(|cursor| {
                        cursor.matches(history)
                            && cursor.reshared(history, &shared[*index]).is_empty()
                    });
                !is_current || !history.iter().all(|item| fetched.has_read(entry, item))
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
    pub(crate) fn next_round(
        &self,
        watched: &[WatchedScript<'_>],
        fetched: &Fetched,
        limit: usize,
    ) -> Round {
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
                if !fetched.has_read(entry, item) && !self.unsigned.contains_key(&item.txid) {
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
                if txids.contains(&item.txid) && !fetched.has_read(entry, item) {
                    heights.extend(item.height);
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
    txs: &BTreeMap<Txid, &Transaction>,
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
    /// Lasts the session, so what confirms isn't fetched twice.
    pub(crate) decoded: BTreeMap<Txid, Arc<Decoded>>,
}

impl Fetched {
    pub(crate) fn add(&mut self, served: impl IntoIterator<Item = Transaction>) {
        self.txs.extend(served.into_iter().map(|tx| (tx.compute_txid(), tx)));
    }

    /// Whether an earlier round or pass read `item` as the server lists it now. A cursor alone
    /// doesn't say who signed what waits in the mempool.
    fn has_read(&self, entry: &WatchedScript<'_>, item: &HistoryEntry) -> bool {
        entry.cursor.as_ref().is_some_and(|cursor| cursor.is_seen(item))
            && (item.height.is_some() || self.decoded.contains_key(&item.txid))
    }

    fn has(&self, txid: &Txid) -> bool {
        self.txs.contains_key(txid) || self.decoded.contains_key(txid)
    }

    pub(crate) fn lacking<'a>(&self, txids: impl IntoIterator<Item = &'a Txid>) -> Vec<Txid> {
        txids.into_iter().filter(|txid| !self.has(txid)).copied().collect()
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
            .filter(|parent| !self.has(parent))
    }

    /// What of the round no server returned, or not with all of its parents. Without those nothing
    /// can say who signed it.
    pub(crate) fn unread(&self, round: &Round) -> BTreeSet<Txid> {
        let is_read = |txid: &Txid| {
            let has_parents = |tx| self.lacking_parents(tx).next().is_none();
            self.decoded.contains_key(txid) || self.txs.get(txid).is_some_and(has_parents)
        };
        round.txids.iter().filter(|txid| !is_read(txid)).copied().collect()
    }

    fn known(&self) -> (BTreeMap<Txid, &Transaction>, PrevoutMap) {
        let mut txs: BTreeMap<Txid, &Transaction> =
            self.decoded.iter().map(|(txid, decoded)| (*txid, &decoded.tx)).collect();
        txs.extend(self.txs.iter().map(|(txid, tx)| (*txid, tx)));
        let mut prevouts = PrevoutMap::index(txs.values().copied());
        for decoded in self.decoded.values() {
            prevouts.extend(&decoded.prevouts);
        }
        (txs, prevouts)
    }

    /// Rounds go newest first, so a round's parents are often history a later one decodes.
    pub(crate) fn keep_later(&mut self, round: &Round, decoded: BTreeMap<Txid, Arc<Decoded>>) {
        self.decoded = decoded;
        self.txs.retain(|txid, _| round.later.contains(txid));
        self.headers.clear();
    }
}

/// Changes only what `snapshot` remembers between rounds, so a failed round leaves stored cursors
/// intact and a reorg needs no special case.
pub(crate) fn reconcile(
    params: &UtxoParams,
    watched: &[WatchedScript<'_>],
    snapshot: &mut Snapshot,
    round: &Round,
    fetched: &Fetched,
    events: &dyn EventSink,
) -> PassOutcome {
    let mut addresses = Vec::with_capacity(watched.len());
    let (txs, prevouts) = fetched.known();
    let heights = heights_of(&snapshot.histories);
    let own_scripts: Vec<&Script> =
        watched.iter().map(|entry| entry.script.script_pubkey()).collect();
    let unsigned = unsigned_among(params, round, &txs, &prevouts, &own_scripts);
    let height_of = |txid: &Txid| heights.get(txid).copied().flatten();
    snapshot.unsigned.extend(unsigned.iter().map(|txid| (*txid, height_of(txid))));
    snapshot.remembered.clear();
    let snapshot = &*snapshot;
    let funding = Funding {
        params,
        txs: &txs,
        prevouts: &prevouts,
        own_scripts,
        unsigned: &snapshot.unsigned,
    };
    let settled = settled_pending(watched, &heights, round, &funding, snapshot.tip.height);
    let read = Read {
        tip_height: snapshot.tip.height,
        round,
        fetched,
        funding: &funding,
        settled: &settled,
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
            (None, Some(cursor)) => addresses.push(restored(params, index, entry, cursor, &read)),
            (None, None) => {}
        }
    }

    let is_caught_up = addresses
        .iter()
        .filter(|address| !snapshot.refused.contains(&address.index))
        .all(|address| !address.cursor.is_partial());
    let waiting = heights
        .iter()
        .filter(|(txid, height)| height.is_none() && !snapshot.unsigned.contains_key(*txid));
    let decoded = waiting.filter_map(|(txid, _)| {
        let known = fetched.decoded.get(txid).cloned();
        let read = known.or_else(|| {
            let tx = txs.get(txid).filter(|_| round.txids.contains(txid))?;
            Some(Arc::new(Decoded { tx: (*tx).clone(), prevouts: prevouts.spent_by(tx) }))
        });
        Some((*txid, read?))
    });
    PassOutcome {
        tip_height: snapshot.tip.height,
        addresses,
        is_caught_up,
        has_refused: !snapshot.refused.is_empty(),
        unsigned,
        decoded: decoded.collect(),
    }
}

/// A replacement can leave an address out, so nothing new in its history settles the original.
fn restored(
    params: &UtxoParams,
    index: usize,
    entry: &WatchedScript<'_>,
    cursor: &SyncCursor,
    read: &Read<'_>,
) -> AddressPass {
    let records: Vec<TxRecord> = cursor
        .pending()
        .iter()
        .filter(|tx| read.settled.contains(&tx.txid))
        .map(|tx| settled(params, entry.address_id, tx))
        .collect();
    let mut cursor = cursor.clone();
    cursor.settle(read.settled);
    cursor.disown(read.funding.unsigned);
    cursor.note_listed(read.heights, read.tip_height);
    AddressPass {
        index,
        address_id: entry.address_id,
        coins: cursor.restore(entry.script),
        records,
        dropped: Vec::new(),
        cursor,
        refused: Vec::new(),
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
    fetched: &'a Fetched,
    funding: &'a Funding<'a>,
    settled: &'a BTreeSet<Txid>,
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
    let Read { tip_height, round, fetched, funding, heights, .. } = *read;
    let unsigned = funding.unsigned;
    let (coins, refused) = verified_unspents(listed, entry.script, entry.verified(), funding);

    let viewpoint = Viewpoint {
        address_id: entry.address_id,
        script_pubkey: entry.script.script_pubkey(),
        own_scripts: &funding.own_scripts,
        heights,
    };
    let known = || entry.cursor.iter().flat_map(SyncCursor::pending);
    let mut records = Vec::new();
    let mut remembered: Vec<CursorPending> = Vec::new();
    let mut read_history = Vec::with_capacity(history.len());
    for item in history {
        if fetched.has_read(entry, item) {
            remembered.extend(known().filter(|tx| tx.txid == item.txid).cloned());
        } else if item.height.is_none() && unsigned.contains_key(&item.txid) {
            // Counts as read, or the pass would ask for it again until its deadline.
        } else if round.txids.contains(&item.txid) {
            let tx = funding.txs[&item.txid];
            let confirmed = item.height.map(|height| Confirmed {
                height,
                unix_seconds: fetched.headers.get(&height).map(|header| i64::from(header.time)),
            });
            let (record, fee) =
                tx_record(params, &viewpoint, tx, funding.prevouts, confirmed, tip_height);
            remembered.push(CursorPending {
                txid: item.txid,
                direction: record.direction,
                spends: spends_of(tx),
                fee,
                height: item.height,
                unlisted_since: None,
            });
            records.push(record);
        } else {
            continue;
        }
        read_history.push(*item);
    }
    for left in known() {
        if read.settled.contains(&left.txid) {
            records.push(settled(params, entry.address_id, left));
        } else if !read_history.iter().any(|item| item.txid == left.txid) {
            remembered.push(CursorPending { height: None, ..left.clone() });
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

    let build = if read_history.len() < history.len() {
        SyncCursor::partial
    } else if refused.is_empty() {
        SyncCursor::new
    } else {
        SyncCursor::misstated
    };
    let mut cursor = build(&coins, &read_history, remembered);
    cursor.note_listed(heights, tip_height);
    AddressPass {
        index,
        address_id: entry.address_id,
        coins,
        records,
        dropped,
        cursor,
        refused,
        has_listed_coins: true,
    }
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

/// The pending transactions that can no longer be mined, or so it looks.
///
/// Only one gone from every history counts. A server that still lists one hasn't seen it replaced.
fn settled_pending(
    watched: &[WatchedScript<'_>],
    heights: &HashMap<Txid, Option<u32>>,
    round: &Round,
    funding: &Funding<'_>,
    tip_height: u32,
) -> BTreeSet<Txid> {
    let Funding { params, txs, prevouts, unsigned, .. } = *funding;
    let is_mined = |txid: &Txid| heights.get(txid).is_some_and(Option::is_some);
    // An older version stored forged ones, so one a cursor remembers waits for its round.
    let can_settle = |txid: &Txid| !unsigned.contains_key(txid) && !round.later.contains(txid);
    let mut gone = Unsettled::default();
    let mut rivals: Vec<Rival> = Vec::new();
    let known = watched.iter().filter_map(|entry| entry.cursor.as_ref());
    for tx in known.flat_map(SyncCursor::pending) {
        if !heights.contains_key(&tx.txid) {
            gone.extend([tx]);
        } else if can_settle(&tx.txid) {
            rivals.push(Rival {
                spends: tx.spends.clone(),
                is_mined: is_mined(&tx.txid),
                fee: tx.fee,
            });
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
    let mut settled = gone.with_descendants(replaced);
    // Whoever sent one can replace it with a payment to somebody else, which no history here ever
    // shows. What the wallet sent on top of it stays, since a wrong guess would invite paying twice.
    settled.extend(gone.strangers_unlisted_for(CONFIRMATION_WATCH_DEPTH, tip_height));
    settled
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
                has_listed_coins: false,
            }]
        }

        async fn client(&self) -> ElectrumClient {
            self.fake.server.serves_bitcoin();
            self.fake.server.client().await.expect("the fake serves bitcoin")
        }
    }

    async fn run(
        client: &ElectrumClient,
        watched: &[WatchedScript<'_>],
        fetched: &mut Fetched,
        events: &dyn EventSink,
    ) -> Result<PassOutcome, UtxoError> {
        let tip = client.tip().await?;
        let mut snapshot = Snapshot::fetch(client, watched, tip, fetched).await?;
        let mut watched = watched.to_vec();
        snapshot.forget_reshared(&mut watched);
        let watched = watched.as_slice();
        let round = snapshot.next_round(watched, fetched, usize::MAX);
        fetched.add(client.txs(&fetched.missing(&round)).await?.into_iter().flatten());
        fetched.add(client.txs(&fetched.missing_parents(&round)).await?.into_iter().flatten());
        assert!(fetched.unread(&round).is_empty());
        let heights: Vec<u32> = round.heights.iter().copied().collect();
        let headers = client.block_headers(&heights).await?;
        fetched.headers.extend(heights.into_iter().zip(headers));
        let outcome = reconcile(&BITCOIN, watched, &mut snapshot, &round, fetched, events);
        fetched.keep_later(&round, outcome.decoded.clone());
        Ok(outcome)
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
                has_listed_coins: false,
            });
        }
        let outcome = run(&client, &watched, &mut Fetched::default(), &events).await.unwrap();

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
    async fn a_mempool_entry_this_session_has_not_decoded_is_fetched_though_the_cursor_matches() {
        let chain = chain();
        let txid = chain.payment.compute_txid();
        chain.fake.history(&[(txid, 0)]);
        chain.fake.unspent(&[(txid, 0, RECEIVED_SAT, 0)]);
        chain.serve_two_rounds();
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let mut session = Fetched::default();
        let first = run(&client, &chain.watched(None), &mut session, &events).await.unwrap();
        let read = first.addresses[0].clone();
        assert_eq!(session.decoded.keys().copied().collect::<Vec<Txid>>(), [txid]);

        let mut known = chain.watched(Some(read.cursor.clone()));
        known[0].has_listed_coins = true;
        let quiet = run(&client, &known, &mut session, &events).await.unwrap();
        assert_eq!(quiet.addresses[0].cursor, read.cursor);
        assert!(quiet.addresses[0].records.is_empty(), "nothing was fetched");
        assert!(session.decoded.contains_key(&txid), "it carries over");

        chain.serve_two_rounds();
        let mut restarted = Fetched::default();
        let again = run(&client, &known, &mut restarted, &events).await.unwrap();
        assert_eq!(again.addresses[0].cursor, read.cursor);
        assert_eq!(restarted.decoded, session.decoded);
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
        let pending = |tx: &Transaction, direction| CursorPending {
            txid: tx.compute_txid(),
            direction,
            spends: spends_of(tx),
            fee: None,
            height: None,
            unlisted_since: Some(0),
        };
        let sent = [&original, &later].map(|tx| pending(tx, TxDirection::Outgoing)).to_vec();
        let received = vec![pending(&later, TxDirection::Incoming)];
        let watched = [(7, chain.ours.script(), sent), (8, other.script(), received)].map(
            |(address_id, script, pending)| WatchedScript {
                address_id,
                script,
                cursor: Some(SyncCursor::new(&[], &[], pending)),
                has_listed_coins: true,
            },
        );
        let mined = HistoryEntry { txid: replacement.compute_txid(), height: Some(MINED_AT) };
        let heights = heights_of(&[vec![mined], Vec::new()]);

        let txs = BTreeMap::from([(replacement.compute_txid(), &replacement)]);
        let round = Round {
            txids: txs.keys().copied().collect(),
            heights: BTreeSet::new(),
            later: BTreeSet::new(),
        };
        let (unsigned, prevouts) = (BTreeMap::new(), PrevoutMap::index([&replacement]));
        let settled = |txs: &BTreeMap<Txid, &Transaction>| {
            let funding = Funding {
                params: &BITCOIN,
                txs,
                prevouts: &prevouts,
                own_scripts: Vec::new(),
                unsigned: &unsigned,
            };
            settled_pending(&watched, &heights, &round, &funding, TIP)
        };
        assert_eq!(settled(&txs), [&original, &later].map(Transaction::compute_txid).into());
        assert!(
            settled(&BTreeMap::new()).is_empty(),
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
        let watched = chain.watched(None);
        let outcome = run(&client, &watched, &mut Fetched::default(), &events).await.unwrap();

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
        let (watched, events) = (chain.watched(None), FakeEventSink::new());
        let outcome = run(&client, &watched, &mut Fetched::default(), &events).await.unwrap();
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
            unlisted_since: None,
        };
        let kept = remembered(send, 1_000);
        let pending =
            vec![kept.clone(), remembered(&forged[0], 2_000), remembered(&forged[1], 3_000)];
        let mut cursor = SyncCursor::new(&[], &[], pending);

        chain.fake.history(&[
            (forged[0].compute_txid(), 0),
            (forged[1].compute_txid(), 0),
            (chain.payment.compute_txid(), i32::try_from(MINED_AT).unwrap()),
        ]);
        chain.fake.unspent(&[]);
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let mut fetched = Fetched::default();
        let watched = chain.watched(Some(cursor.clone()));
        let mut snapshot = Snapshot::fetch(&client, &watched, TIP_NOW, &fetched).await.unwrap();
        let mut decoded = Vec::new();
        for _ in 0..3 {
            let watched = chain.watched(Some(cursor));
            let round = snapshot.next_round(&watched, &fetched, 1);
            let served = [&forged[0], &forged[1], &chain.payment, &chain.funding];
            fetched.add(served.map(Transaction::clone));
            let outcome = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
            let [address] = <[AddressPass; 1]>::try_from(outcome.addresses).unwrap();
            decoded.extend(address.records.into_iter().map(|record| record.txid));
            cursor = address.cursor;
        }
        assert!(!cursor.is_partial(), "each round of one takes the next, not a forged one again");
        assert_eq!(decoded, [BITCOIN.txid(chain.payment.compute_txid())]);
        let unlisted = CursorPending { unlisted_since: Some(TIP), ..kept };
        assert_eq!(cursor.pending(), [unlisted], "no server lists the send");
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
        let mut fetched = Fetched::default();
        let mut snapshot = Snapshot::fetch(&client, &watched, TIP_NOW, &fetched).await.unwrap();

        let round = snapshot.next_round(&watched, &fetched, 1);
        let wanted = BTreeSet::from([chain.payment.compute_txid(), newer.compute_txid()]);
        assert_eq!(round.txids, wanted, "the coin's transaction and the newest of the rest");
        let served = [&chain.payment, &newer, &chain.funding, &older];
        fetched.add(served.map(Transaction::clone));
        let first = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
        fetched.keep_later(&round, first.decoded.clone());
        assert_eq!(fetched.txs.len(), 1, "only what a later round decodes is kept");
        let address = &first.addresses[0];
        assert_eq!(address.cursor.balance(), units(RECEIVED_SAT));
        assert_eq!(address.records.len(), 2);
        assert!(!first.progress(&BITCOIN).is_history_complete);
        assert_eq!(first.progress(&BITCOIN).synced_height, None);
        let stored = SyncCursor::decode(&address.cursor.encode()).expect("a partial cursor");
        assert_eq!(stored, address.cursor);
        assert!(!stored.matches(&stored.history()), "a partial cursor matches no history");

        let watched = chain.watched(Some(stored));
        let round = snapshot.next_round(&watched, &fetched, 1);
        assert_eq!(round.txids, BTreeSet::from([older.compute_txid()]));
        assert!(fetched.missing(&round).is_empty(), "the first round's read is reused");
        let last = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
        assert!(last.progress(&BITCOIN).is_history_complete);
        assert_eq!(last.addresses[0].records.len(), 1, "nothing is reported twice");
        assert_eq!(last.addresses[0].cursor.balance(), units(RECEIVED_SAT));
        assert!(last.addresses[0].cursor.matches(&snapshot.histories[0]));
    }
}
