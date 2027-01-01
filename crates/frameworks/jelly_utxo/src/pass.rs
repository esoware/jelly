use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use bitcoin::{OutPoint, Script, Transaction, Txid, block};
use jelly_core::{
    Amount, AssetId, ChainSyncProgress, EndpointLabel, EventSink, TxDirection, TxOutcome, TxRecord,
    WalletEvent, confirmations,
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

pub(crate) const CONFIRMATION_WATCH_DEPTH: u32 = 6;

#[derive(Debug, Clone)]
pub(crate) struct WatchedScript<'a> {
    pub(crate) address_id: i64,
    pub(crate) script: &'a SpendableScript,
    pub(crate) cursor: Option<SyncCursor>,
    /// This session has read its coins. A right history says nothing about those stored earlier.
    pub(crate) has_listed_coins: bool,
}

impl WatchedScript<'_> {
    fn verified(&self) -> &[CursorUtxo] {
        self.cursor.as_ref().map_or(&[][..], SyncCursor::coins)
    }

    fn has_read(&self, item: &HistoryEntry) -> bool {
        self.cursor.as_ref().is_some_and(|cursor| cursor.is_seen(item))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AddressPass {
    pub(crate) index: usize,
    pub(crate) address_id: i64,
    pub(crate) coins: Vec<Utxo>,
    pub(crate) records: Vec<TxRecord>,
    pub(crate) dropped: Vec<Txid>,
    pub(crate) cursor: SyncCursor,
    pub(crate) has_listed_coins: bool,
    pub(crate) refused: Vec<RefusedUnspent>,
}

#[derive(Debug, Clone)]
pub(crate) struct PassOutcome {
    pub(crate) tip_height: u32,
    pub(crate) addresses: Vec<AddressPass>,
    pub(crate) is_caught_up: bool,
    /// The server listed a transaction that spends the wallet's coins without its signature.
    pub(crate) has_unsigned: bool,
    has_refused: bool,
}

impl PassOutcome {
    /// The engine publishes this. Adapters emit only intermediate progress.
    pub(crate) fn progress(&self, params: &UtxoParams) -> ChainSyncProgress {
        let is_complete = self.is_caught_up && !self.has_refused;
        ChainSyncProgress::at_tip(params.chain, u64::from(self.tip_height), is_complete)
    }
}

/// One server answers all of it, so the histories and the coins describe the same chain.
#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) server: EndpointLabel,
    pub(crate) tip: Tip,
    pub(crate) histories: Vec<Vec<HistoryEntry>>,
    pub(crate) heights: HashMap<Txid, Option<u32>>,
    /// Keyed by watch index. An address changed exactly when it has an entry here.
    unspents: BTreeMap<usize, Vec<Unspent>>,
    /// Their `histories` come from their cursors, not from the server.
    pub(crate) refused: BTreeSet<usize>,
    /// It no longer calls something mined that lay deeper than reorganizations reach.
    pub(crate) has_lost_history: bool,
    /// For each address, its transactions and the wallet's other addresses in them.
    shared: Vec<BTreeSet<(Txid, i64)>>,
}

impl Snapshot {
    pub(crate) async fn fetch(
        client: &ElectrumClient,
        watched: &[WatchedScript<'_>],
        tip: Tip,
    ) -> Result<Self, UtxoError> {
        let scripts: Vec<&Script> =
            watched.iter().map(|entry| entry.script.script_pubkey()).collect();
        let known =
            |index: usize| watched[index].cursor.as_ref().map_or_default(SyncCursor::history);
        let mut refused: BTreeSet<usize> = BTreeSet::new();
        let mut refusal = None;
        let mut histories: Vec<Vec<HistoryEntry>> = Vec::with_capacity(watched.len());
        for (index, listed) in client.histories(&scripts).await?.into_iter().enumerate() {
            histories.push(listed.unwrap_or_else(|error| {
                refused.insert(index);
                refusal = Some(error);
                known(index)
            }));
        }
        let shared = shared_among(watched, &histories);

        let changed: Vec<usize> = watched
            .iter()
            .enumerate()
            .filter(|(index, _)| !refused.contains(index))
            .filter(|(index, entry)| {
                let history = &histories[*index];
                !entry.has_listed_coins
                    || !entry.cursor.as_ref().is_some_and(|cursor| {
                        cursor.matches(history)
                            && cursor.reshared(history, &shared[*index]).is_empty()
                    })
            })
            .map(|(index, _)| index)
            .collect();

        // Unspents go before transactions, so a coin funded after the history read still
        // gets verified this pass.
        let changed_scripts: Vec<&Script> = changed.iter().map(|&index| scripts[index]).collect();
        let mut unspents = BTreeMap::new();
        for (index, listed) in changed.into_iter().zip(client.unspents(&changed_scripts).await?) {
            match listed {
                Ok(listed) => {
                    unspents.insert(index, listed);
                }
                Err(error) => {
                    refused.insert(index);
                    refusal = Some(error);
                    histories[index] = known(index);
                }
            }
        }
        if let Some(error) = refusal
            && refused.len() == watched.len()
        {
            return Err(error.into());
        }
        let heights = heights_of(&histories);
        let mut mined =
            watched.iter().filter_map(|entry| entry.cursor.as_ref()).flat_map(SyncCursor::mined);
        let has_lost_history = mined.any(|(txid, height)| {
            tip.height.saturating_sub(height) >= CONFIRMATION_WATCH_DEPTH
                && !heights.get(&txid).is_some_and(Option::is_some)
        });
        let server = client.label().clone();
        Ok(Self { server, tip, histories, heights, unspents, refused, has_lost_history, shared })
    }

    /// Call before the first round. An address the user added or deleted changes who paid what in
    /// the transactions it shares with the others.
    ///
    /// No round reads a refused address again, so its cursor keeps them until a server serves it.
    pub(crate) fn forget_reshared(&self, watched: &mut [WatchedScript<'_>]) {
        for &index in self.unspents.keys() {
            if let Some(cursor) = &mut watched[index].cursor {
                let reshared = cursor.reshared(&self.histories[index], &self.shared[index]);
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
                if !entry.has_read(item) {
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
                if txids.contains(&item.txid) && !entry.has_read(item) {
                    heights.extend(item.height);
                }
            }
        }
        Round { txids, heights, later }
    }

    /// A payment from somebody else needs only the first, which names the sender. An exchange can
    /// pay out from hundreds.
    fn parents(&self, txid: &Txid, tx: &Transaction) -> Vec<Txid> {
        if tx.is_coinbase() {
            return Vec::new();
        }
        let mut parents: Vec<Txid> =
            tx.input.iter().map(|txin| txin.previous_output.txid).collect();
        let is_mined = self.heights.get(txid).is_some_and(Option::is_some);
        if is_mined && !parents.iter().any(|parent| self.heights.contains_key(parent)) {
            parents.truncate(1);
        }
        parents
    }

    /// Call once nothing of the round itself is missing.
    pub(crate) fn missing_parents(&self, round: &Round, fetched: &Fetched) -> Vec<Txid> {
        let read = round.txids.iter().filter_map(|txid| Some((txid, fetched.txs.get(txid)?)));
        let parents: BTreeSet<Txid> = read.flat_map(|(txid, tx)| self.parents(txid, tx)).collect();
        fetched.lacking(&parents)
    }

    /// What no server returned, or not with the parents that say who paid.
    pub(crate) fn unread(&self, round: &Round, fetched: &Fetched) -> BTreeSet<Txid> {
        let has_parents = |txid: &Txid, tx: &Transaction| {
            self.parents(txid, tx).iter().all(|parent| fetched.txs.contains_key(parent))
        };
        let is_read = |txid: &Txid| fetched.txs.get(txid).is_some_and(|tx| has_parents(txid, tx));
        round.txids.iter().filter(|txid| !is_read(txid)).copied().collect()
    }
}

fn shared_among(
    watched: &[WatchedScript<'_>],
    histories: &[Vec<HistoryEntry>],
) -> Vec<BTreeSet<(Txid, i64)>> {
    let mut holders: Vec<(Txid, usize)> = Vec::new();
    for (index, history) in histories.iter().enumerate() {
        holders.extend(history.iter().map(|item| (item.txid, index)));
    }
    holders.sort_unstable();
    let mut shared = vec![BTreeSet::new(); histories.len()];
    for together in holders.chunk_by(|(one, _), (next, _)| one == next) {
        for &(txid, index) in together {
            let others = together.iter().filter(|(_, other)| *other != index);
            shared[index].extend(others.map(|&(_, other)| (txid, watched[other].address_id)));
        }
    }
    shared
}

#[derive(Debug)]
pub(crate) struct Round {
    pub(crate) txids: BTreeSet<Txid>,
    pub(crate) heights: BTreeSet<u32>,
    /// Undecoded history left for the next rounds.
    later: BTreeSet<Txid>,
}

/// Outlives a pass cut short, so the next one fetches only what is missing. Each transaction
/// was checked against its id, so any server may serve any of them.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    txs: BTreeMap<Txid, Transaction>,
    pub(crate) headers: BTreeMap<u32, block::Header>,
}

impl Fetched {
    pub(crate) fn add(&mut self, served: impl IntoIterator<Item = (Txid, Transaction)>) {
        self.txs.extend(served);
    }

    pub(crate) fn lacking<'a>(&self, txids: impl IntoIterator<Item = &'a Txid>) -> Vec<Txid> {
        txids.into_iter().filter(|txid| !self.txs.contains_key(*txid)).copied().collect()
    }

    pub(crate) fn missing(&self, round: &Round) -> Vec<Txid> {
        self.lacking(&round.txids)
    }

    /// Rounds go newest first, so a round's parents are often history a later one decodes.
    pub(crate) fn keep_later(&mut self, round: &Round) {
        self.txs.retain(|txid, _| round.later.contains(txid));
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
    let prevouts = PrevoutMap::index(&fetched.txs);
    let Snapshot { tip, ref heights, .. } = *snapshot;
    let funding = Funding {
        params,
        txs: &fetched.txs,
        prevouts: &prevouts,
        own_scripts: watched.iter().map(|entry| entry.script.script_pubkey()).collect(),
    };
    let spends_of = |txid: &Txid| {
        // A txid doesn't cover the witness, so a damaged copy takes nothing back.
        let before = pending(watched).find(|tx| tx.txid == *txid && !tx.spends.is_empty());
        let proven =
            before.map(|tx| tx.spends.clone()).or_else(|| funding.spends(&fetched.txs[txid]));
        let height = heights.get(txid).copied().flatten().map(u64::from);
        // Old blocks hold signatures that no node relays today.
        let is_deep = confirmations(height, u64::from(tip.height)) >= CONFIRMATION_WATCH_DEPTH;
        proven.or_else(|| is_deep.then(Vec::new))
    };
    let spends: BTreeMap<Txid, Vec<OutPoint>> =
        round.txids.iter().filter_map(|txid| Some((*txid, spends_of(txid)?))).collect();
    let whole_at = snapshot.refused.is_empty().then_some(tip.height);
    let settled = settled_pending(watched, heights, whole_at, &spends, &funding);
    let read = Read {
        tip_height: tip.height,
        spends: &spends,
        headers: &fetched.headers,
        funding: &funding,
        settled: &settled,
        heights,
    };
    let progress = ChainSyncProgress::at_tip(params.chain, u64::from(tip.height), false);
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
                addresses.push(restored(params, index, entry, cursor, &read));
            }
            (None, None) => {}
        }
    }

    let is_caught_up = addresses
        .iter()
        .filter(|address| !snapshot.refused.contains(&address.index))
        .all(|address| !address.cursor.is_partial());
    PassOutcome {
        tip_height: tip.height,
        addresses,
        is_caught_up,
        has_unsigned: spends.len() < round.txids.len(),
        has_refused: !snapshot.refused.is_empty(),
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
        .map(|tx| settled_record(params, entry.address_id, tx))
        .collect();
    let mut cursor = cursor.clone();
    cursor.settle(read.settled);
    cursor.note_listed(read.heights, read.tip_height);
    AddressPass {
        index,
        address_id: entry.address_id,
        coins: cursor.restore(entry.script),
        records,
        dropped: Vec::new(),
        cursor,
        has_listed_coins: entry.has_listed_coins,
        refused: Vec::new(),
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
    /// Of each transaction the round read, but for the unsigned ones.
    spends: &'a BTreeMap<Txid, Vec<OutPoint>>,
    headers: &'a BTreeMap<u32, block::Header>,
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
    let Read { tip_height, spends, headers, funding, settled, heights } = *read;
    let (coins, refused) = verified_unspents(listed, entry.script, entry.verified(), funding);

    let viewpoint = Viewpoint {
        address_id: entry.address_id,
        script_pubkey: entry.script.script_pubkey(),
        own_scripts: &funding.own_scripts,
        heights,
    };
    let known = || entry.cursor.iter().flat_map(SyncCursor::pending);
    let is_shallow = |height: Option<u32>| {
        confirmations(height.map(u64::from), u64::from(tip_height)) < CONFIRMATION_WATCH_DEPTH
    };
    let mut records = Vec::new();
    let mut remembered: Vec<CursorPending> = Vec::new();
    let mut read_history = Vec::with_capacity(history.len());
    for item in history {
        if entry.has_read(item) {
            let same = known().filter(|tx| tx.txid == item.txid && is_shallow(tx.height));
            remembered.extend(same.cloned());
        } else if let Some(spends) = spends.get(&item.txid) {
            let tx = &funding.txs[&item.txid];
            let confirmed = item.height.map(|height| Confirmed {
                height,
                unix_seconds: headers.get(&height).map(|header| i64::from(header.time)),
            });
            let prevouts = funding.prevouts;
            let (record, fee) =
                tx_record(params, &viewpoint, item.txid, tx, prevouts, confirmed, tip_height);
            if is_shallow(item.height) {
                remembered.push(CursorPending {
                    txid: item.txid,
                    direction: record.direction,
                    spends: spends.clone(),
                    fee,
                    height: item.height,
                    unlisted_since: None,
                });
            }
            records.push(record);
        } else {
            continue;
        }
        read_history.push(*item);
    }
    for left in known() {
        if settled.contains(&left.txid) {
            records.push(settled_record(params, entry.address_id, left));
        } else if !read_history.iter().any(|item| item.txid == left.txid) {
            remembered.push(CursorPending { height: None, ..left.clone() });
        }
    }
    let dropped = entry
        .cursor
        .iter()
        .flat_map(SyncCursor::mined)
        .map(|(txid, _)| txid)
        .filter(|txid| !heights.contains_key(txid))
        .collect();

    let mut cursor = if read_history.len() == history.len() {
        SyncCursor::new(&coins, history, remembered)
    } else {
        SyncCursor::partial(&coins, &read_history, remembered)
    };
    cursor.note_listed(heights, tip_height);
    AddressPass {
        index,
        address_id: entry.address_id,
        coins,
        records,
        dropped,
        cursor,
        // The next pass asks again for the coins this server misstated.
        has_listed_coins: refused.is_empty(),
        refused,
    }
}

fn pending<'a>(watched: &'a [WatchedScript<'_>]) -> impl Iterator<Item = &'a CursorPending> {
    watched.iter().filter_map(|entry| entry.cursor.as_ref()).flat_map(SyncCursor::pending)
}

struct Rival<'a> {
    spends: &'a [OutPoint],
    is_mined: bool,
    fee: Option<Amount>,
}

impl Rival<'_> {
    /// BIP-125 lets only a transaction that pays more replace another, so a server that lists the
    /// cheaper one never took the other. Without replacement a dearer one proves nothing either.
    fn beats(&self, params: &UtxoParams, tx: &CursorPending) -> bool {
        let is_dearer = || self.fee.zip(tx.fee).is_some_and(|(paid, evicted)| paid > evicted);
        self.spends.iter().any(|outpoint| tx.spends.contains(outpoint))
            && (self.is_mined || (params.bump_method == Some(BumpMethod::Replace) && is_dearer()))
    }
}

/// Only a transaction gone from every history counts. A server that still lists one
/// hasn't seen it replaced.
///
/// `whole_at` is the tip, unless the server refused a history.
fn settled_pending(
    watched: &[WatchedScript<'_>],
    heights: &HashMap<Txid, Option<u32>>,
    whole_at: Option<u32>,
    read: &BTreeMap<Txid, Vec<OutPoint>>,
    funding: &Funding<'_>,
) -> BTreeSet<Txid> {
    let is_mined = |txid: &Txid| heights.get(txid).is_some_and(Option::is_some);
    let mut gone = Unsettled::default();
    let mut rivals: Vec<Rival<'_>> = Vec::new();
    for tx in pending(watched) {
        if heights.contains_key(&tx.txid) {
            rivals.push(Rival { spends: &tx.spends, is_mined: is_mined(&tx.txid), fee: tx.fee });
        } else {
            gone.extend([tx]);
        }
    }
    if gone.is_empty() {
        return BTreeSet::new();
    }
    let read = read.iter().filter(|(txid, _)| !gone.contains(txid));
    rivals.extend(read.map(|(txid, spends)| Rival {
        spends,
        is_mined: is_mined(txid),
        fee: funding.prevouts.fee_of(&funding.txs[txid]),
    }));
    let is_replaced =
        |tx: &CursorPending| rivals.iter().any(|rival| rival.beats(funding.params, tx));
    // Whoever sent one can replace it with a payment to somebody else, which no history of the
    // wallet ever shows.
    let is_taken_back = |tx: &CursorPending| {
        tx.direction == TxDirection::Incoming
            && whole_at.is_some_and(|tip| tx.blocks_unlisted(tip) >= CONFIRMATION_WATCH_DEPTH)
    };
    let (received, sent): (Vec<_>, Vec<_>) = gone
        .iter()
        .filter(|tx| is_replaced(tx) || is_taken_back(tx))
        .partition(|tx| tx.direction == TxDirection::Incoming);
    // A server can make up the rival of a stranger's payment too, and only that stranger's signature
    // would tell. So it doesn't end what the wallet sent on from there.
    let mut settled = gone.with_descendants(sent.iter().map(|tx| tx.txid).collect());
    settled.extend(received.iter().map(|tx| tx.txid));
    settled
}

/// A cursor keeps no counterparty, so this names none and the stored row keeps its own.
fn settled_record(params: &UtxoParams, address_id: i64, tx: &CursorPending) -> TxRecord {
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

    use jelly_core::{ScriptKind, TxId, test_util::FakeEventSink};

    use super::*;
    use crate::fixtures::{BITCOIN, RECEIVED_SAT, Received, received};
    use crate::test_util::{
        BLOCK_UNIX_SECONDS, FakeChain, MINED_AT, TIP, TestKey, signed_by, test_key, tx_paying,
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
        let snapshot = Snapshot::fetch(client, watched, client.tip().await?).await?;
        let mut watched = watched.to_vec();
        snapshot.forget_reshared(&mut watched);
        let watched = watched.as_slice();
        let round = snapshot.next_round(watched, usize::MAX);
        let mut fetched = Fetched::default();
        let keyed = |tx: Transaction| (tx.compute_txid(), tx);
        let served = client.txs(&fetched.missing(&round)).await?;
        fetched.add(served.into_iter().flatten().map(keyed));
        let parents = snapshot.missing_parents(&round, &fetched);
        fetched.add(client.txs(&parents).await?.into_iter().flatten().map(keyed));
        assert!(snapshot.unread(&round, &fetched).is_empty());
        let heights: Vec<u32> = round.heights.iter().copied().collect();
        let headers = client.block_headers(&heights).await?;
        fetched.headers.extend(heights.into_iter().zip(headers));
        Ok(reconcile(params, watched, &snapshot, &round, &fetched, events))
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
        let outcome = run(&BITCOIN, &client, &watched, &events).await.unwrap();

        let in_flight = ChainSyncProgress::at_tip(BITCOIN.chain, u64::from(TIP), false);
        assert_eq!(
            events.drain(),
            vec![WalletEvent::SyncProgress(in_flight)],
            "one report for every address, with the tip and nothing yet synced"
        );
        assert!(outcome.progress(&BITCOIN).is_history_complete);
    }

    #[tokio::test]
    async fn a_pass_lists_the_coins_once_a_session_though_the_cursor_matches() {
        let chain = chain();
        chain.serve_two_rounds();
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let first = run(&BITCOIN, &client, &chain.watched(None), &events).await.unwrap();
        let cursor = first.addresses[0].cursor.clone();
        assert!(first.addresses[0].has_listed_coins);

        chain.fake.unspent(&[]);
        let mut known = chain.watched(Some(cursor));
        let restarted = run(&BITCOIN, &client, &known, &events).await.unwrap();
        assert!(restarted.addresses[0].coins.is_empty(), "the server has the last word");
        known[0].has_listed_coins = true;
        let quiet = run(&BITCOIN, &client, &known, &events).await.unwrap();
        assert_eq!(Utxo::total(&quiet.addresses[0].coins), units(RECEIVED_SAT));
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
            spends: vec![tx.input[0].previous_output],
            fee: None,
            height: None,
            unlisted_since: None,
        };
        let remembered = [&original, &later].map(|tx| pending(tx, TxDirection::Outgoing)).to_vec();
        let received = vec![pending(&later, TxDirection::Incoming)];
        let watched = [(7, chain.ours.script(), remembered), (8, other.script(), received)].map(
            |(address_id, script, pending)| WatchedScript {
                address_id,
                script,
                cursor: Some(SyncCursor::new(&[], &[], pending)),
                has_listed_coins: true,
            },
        );
        let mined = HistoryEntry { txid: replacement.compute_txid(), height: Some(MINED_AT) };
        let heights = heights_of(&[vec![mined], Vec::new()]);

        let read = BTreeMap::from([(
            replacement.compute_txid(),
            vec![replacement.input[0].previous_output],
        )]);
        let funding = Funding {
            params: &BITCOIN,
            txs: &BTreeMap::from([(replacement.compute_txid(), replacement)]),
            prevouts: &PrevoutMap::default(),
            own_scripts: HashSet::new(),
        };
        assert_eq!(
            settled_pending(&watched, &heights, None, &read, &funding),
            BTreeSet::from([original.compute_txid(), later.compute_txid()])
        );
        assert!(
            settled_pending(&watched, &heights, None, &BTreeMap::new(), &funding).is_empty(),
            "a transaction gone from the history with nothing seen to conflict with it may \
             still confirm"
        );
    }

    #[tokio::test]
    async fn a_history_that_spends_as_well_as_receives_classifies_every_record() {
        let chain = chain();
        let Chain { ours, theirs, funding: root, payment: incoming, fake } = &chain;
        let outgoing = tx_spending(
            incoming,
            0,
            &[(theirs.script_pubkey(), SENT_SAT), (ours.script_pubkey(), CHANGE_SAT)],
        );
        let self_pay = tx_spending(&outgoing, 1, &[(ours.script_pubkey(), RETURNED_SAT)]);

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
        let outgoing = tx_spending(
            incoming,
            0,
            &[(theirs.script_pubkey(), SENT_SAT), (ours.script_pubkey(), CHANGE_SAT)],
        );
        let outgoing = signed_by(&BITCOIN, &[ours], &[incoming], outgoing);
        let child = tx_spending(&outgoing, 1, &[(ours.script_pubkey(), RETURNED_SAT)]);
        let child = signed_by(&BITCOIN, &[ours], &[&outgoing], child);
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
        let events = FakeEventSink::new();
        let params = UtxoParams { bump_method: Some(BumpMethod::ChildPaysForParent), ..*BITCOIN };
        let outcome = run(&params, &client, &chain.watched(None), &events).await.unwrap();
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
        let tip = client.tip().await.unwrap();
        let snapshot = Snapshot::fetch(&client, &watched, tip).await.unwrap();

        let round = snapshot.next_round(&watched, 1);
        let wanted = BTreeSet::from([chain.payment.compute_txid(), newer.compute_txid()]);
        assert_eq!(round.txids, wanted, "the coin's transaction and the newest of the rest");
        let mut fetched = Fetched::default();
        let served = [&chain.payment, &newer, &chain.funding, &older];
        fetched.add(served.map(|tx| (tx.compute_txid(), tx.clone())));
        let first = reconcile(&BITCOIN, &watched, &snapshot, &round, &fetched, &events);
        fetched.keep_later(&round);
        assert_eq!(fetched.txs.len(), 1, "only what a later round decodes is kept");
        let address = &first.addresses[0];
        assert_eq!(address.cursor.balance(), units(RECEIVED_SAT));
        assert_eq!(address.records.len(), 2);
        assert!(!first.progress(&BITCOIN).is_history_complete);
        let stored = SyncCursor::decode(&address.cursor.encode()).expect("a partial cursor");
        assert_eq!(stored, address.cursor);
        assert!(!stored.matches(&stored.history()), "a partial cursor matches no history");

        let watched = chain.watched(Some(stored));
        let round = snapshot.next_round(&watched, 1);
        assert_eq!(round.txids, BTreeSet::from([older.compute_txid()]));
        assert!(fetched.missing(&round).is_empty(), "the first round's read is reused");
        let last = reconcile(&BITCOIN, &watched, &snapshot, &round, &fetched, &events);
        assert!(last.progress(&BITCOIN).is_history_complete);
        assert_eq!(last.addresses[0].records.len(), 1, "nothing is reported twice");
        assert_eq!(last.addresses[0].cursor.balance(), units(RECEIVED_SAT));
        assert!(last.addresses[0].cursor.matches(&snapshot.histories[0]));
    }
}
