use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::mem::take;
use std::sync::Arc;

use bitcoin::{BlockHash, OutPoint, Script, ScriptBuf, Transaction, TxOut, Txid, block};
use jelly_core::{
    Amount, AssetId, ChainSyncProgress, EndpointLabel, EventSink, TxOutcome, TxRecord, WalletEvent,
    confirmations,
};
use jelly_electrum::{ElectrumClient, HistoryEntry, Tip, Unspent};

use crate::cursor::{CursorPending, CursorUtxo, MAX_READS, SyncCursor, Unlisted};
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::prevout::PrevoutMap;
use crate::record::{Confirmed, Viewpoint, tx_record};
use crate::script::SpendableScript;
use crate::unsettled::Unsettled;
use crate::unspent::{Funding, RefusedUnspent, verified_unspents};
use crate::utxo::Utxo;
use crate::verify::{Commitment, is_signed, is_signed_by_witness};

pub(crate) const CONFIRMATION_WATCH_DEPTH: u32 = 6;

/// Two hashes, as an inner node of a block's tree has. A transaction this long could be either.
const INNER_NODE_BYTES: usize = 64;

/// The first input names the sender, unless nothing can say an address for what it spends.
const NAMING_INPUTS: usize = 2;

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

impl Decoded {
    pub(crate) fn new(tx: Transaction, known: &PrevoutMap) -> Self {
        let prevouts = known.spent_by(&tx);
        Self { tx, prevouts }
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
    pub(crate) refused: Vec<RefusedUnspent>,
    pub(crate) has_listed_coins: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PassOutcome {
    pub(crate) tip_height: u32,
    pub(crate) addresses: Vec<AddressPass>,
    pub(crate) is_caught_up: bool,
    has_refused: bool,
    pub(crate) failed: Vec<Failed>,
    /// Everything read so far that a history lists in the mempool.
    pub(crate) decoded: BTreeMap<Txid, Arc<Decoded>>,
}

/// A copy that spends the wallet's coins without its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failed {
    pub(crate) txid: Txid,
    /// Who listed it and who served it. One server can list what it has another serve.
    pub(crate) servers: Vec<EndpointLabel>,
    pub(crate) blame: Blame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blame {
    Servers,
    /// A block can hold a signature that no node relays any more, and then every server has it.
    Unclear,
    Nobody,
}

impl Blame {
    fn of(params: &UtxoParams, tx: &Transaction, is_mined: bool, is_by_witness: bool) -> Self {
        let has_witness = tx.input.iter().any(|txin| !txin.witness.is_empty());
        if !is_mined || (is_by_witness && !has_witness) {
            Self::Servers
        } else if is_by_witness || params.block_proof.is_none() {
            Self::Unclear
        } else {
            // The block proves the txid, which covers the signature.
            Self::Nobody
        }
    }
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
    /// Read without the signature too, but an earlier pass saw it with one, so a server damaged the
    /// witness. The txid covers all the rest.
    damaged: BTreeSet<Txid>,
    /// What the wallet signed, by the cursors before the pass.
    signed: BTreeSet<Txid>,
    /// Listed at the height it had, but in another block.
    remined: BTreeSet<Txid>,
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
        let remined = remined_since(client, watched, &histories).await?;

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
                !is_current
                    || history
                        .iter()
                        .any(|item| remined.contains(&item.txid) || !fetched.has_read(entry, item))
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
        let mut known = Unsettled::default();
        known.extend(
            watched.iter().filter_map(|entry| entry.cursor.as_ref()).flat_map(SyncCursor::pending),
        );

        Ok(Self {
            server: client.label().clone(),
            tip,
            histories,
            unspents,
            refused,
            taken_back,
            shared,
            unsigned: BTreeMap::new(),
            damaged: BTreeSet::new(),
            signed: known.signed(),
            remined,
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
            self.withdraw(index, watched);
        }
    }

    /// Takes the height from what no server could show the block of. An address that has it mined
    /// already stays as its cursor has it.
    pub(crate) fn unmine(
        &mut self,
        unproven: &BTreeSet<(Txid, u32)>,
        watched: &mut [WatchedScript<'_>],
    ) {
        let is_unproven = |item: &HistoryEntry| {
            item.height.is_some_and(|height| unproven.contains(&(item.txid, height)))
        };
        for index in 0..self.histories.len() {
            let known = watched[index].cursor.iter().flat_map(SyncCursor::mined);
            let known: BTreeSet<Txid> = known.map(|(txid, _)| txid).collect();
            let mut doubted = self.histories[index].iter().filter(|item| is_unproven(item));
            if self.unspents.contains_key(&index) && doubted.any(|item| known.contains(&item.txid))
            {
                self.withdraw(index, watched);
                continue;
            }
            for item in &mut self.histories[index] {
                if is_unproven(item) {
                    item.height = None;
                }
            }
        }
    }

    fn withdraw(&mut self, index: usize, watched: &mut [WatchedScript<'_>]) {
        if let Some(cursor) = self.remembered.remove(&index) {
            watched[index].cursor = Some(cursor);
        }
        self.refuse(index, watched);
    }

    fn refuse(&mut self, index: usize, watched: &[WatchedScript<'_>]) {
        self.unspents.remove(&index);
        self.histories[index] = watched[index].known_history();
        self.refused.insert(index);
    }

    pub(crate) fn lists(&self, txid: &Txid) -> bool {
        self.histories.iter().flatten().any(|item| item.txid == *txid)
    }

    pub(crate) fn has_failed(&self, txid: &Txid) -> bool {
        self.unsigned.contains_key(txid) || self.damaged.contains(txid)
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
    /// the transactions it shares with the others, and a reorganization when one was mined.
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
                cursor.recheck(&self.remined);
            }
        }
    }

    /// The transactions that could have paid the wallet, by all that any server ever listed. The
    /// server's own histories don't settle it, since it can leave one out.
    ///
    /// `None` when an address was refused, as what paid that one is unknown.
    fn payers(&self, watched: &[WatchedScript<'_>]) -> Option<HashSet<Txid>> {
        let listed = self.histories.iter().flatten().map(|item| item.txid);
        let cursors = watched.iter().filter_map(|entry| entry.cursor.as_ref());
        self.refused.is_empty().then(|| listed.chain(cursors.flat_map(SyncCursor::txids)).collect())
    }

    /// What the cursors remember and no history lists, after this pass.
    fn gone(
        &self,
        watched: &[WatchedScript<'_>],
        heights: &HashMap<Txid, Option<u32>>,
    ) -> Unsettled {
        let mut gone = Unsettled::default();
        for (index, entry) in watched.iter().enumerate() {
            let is_refused = self.refused.contains(&index);
            let known = entry.cursor.iter().flat_map(SyncCursor::pending);
            for tx in known.filter(|tx| !heights.contains_key(&tx.txid)) {
                let unlisted = Unlisted::after(tx.unlisted, self.tip.height, is_refused);
                gone.extend([&CursorPending { unlisted, ..tx.clone() }]);
            }
        }
        gone
    }

    /// Every unverified coin comes first, since a balance and a send need them all, then up to
    /// `limit` of the newest undecoded history.
    pub(crate) fn next_round(
        &self,
        params: &UtxoParams,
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
                    .filter(|txid| !self.has_failed(txid)),
            );
            for item in &self.histories[index] {
                if !fetched.has_read(entry, item) && !self.has_failed(&item.txid) {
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
        let known = heights_of(&self.histories);
        let is_mined = |txid: &&Txid| known.get(*txid).is_some_and(Option::is_some);
        let mined = txids.iter().filter(is_mined).copied().collect();

        let mut mined_at: BTreeSet<(Txid, u32)> = BTreeSet::new();
        for &index in self.unspents.keys() {
            let entry = &watched[index];
            for item in &self.histories[index] {
                if txids.contains(&item.txid) && !fetched.has_read(entry, item) {
                    mined_at.extend(item.height.map(|height| (item.txid, height)));
                }
            }
        }
        let mut doubted = BTreeSet::new();
        if params.can_check_signatures() {
            let gone = self.gone(watched, &known);
            doubted.extend(gone.unchecked_unlisted_for(CONFIRMATION_WATCH_DEPTH));
        }
        txids.extend(&doubted);
        Round { txids, mined_at, later, mined, doubted, payers: self.payers(watched) }
    }
}

/// A forged transaction can spend any coin a server knows of, so without this check it could
/// settle a real payment as replaced and pay the wallet coins that don't exist.
fn failed_among(
    params: &UtxoParams,
    round: &Round,
    txs: &BTreeMap<Txid, &Transaction>,
    prevouts: &PrevoutMap,
    own_scripts: &[&Script],
) -> Vec<Txid> {
    if !params.can_check_signatures() {
        return Vec::new();
    }
    txs.iter()
        .filter(|(txid, _)| round.txids.contains(*txid))
        .filter(|(_, tx)| !is_signed(tx, prevouts, own_scripts, Commitment::Any))
        .map(|(txid, _)| *txid)
        .collect()
}

/// What the wallet saw mined of late and the server lists at the same height, but in another block.
async fn remined_since(
    client: &ElectrumClient,
    watched: &[WatchedScript<'_>],
    histories: &[Vec<HistoryEntry>],
) -> Result<BTreeSet<Txid>, UtxoError> {
    let listed: HashSet<(Txid, Option<u32>)> =
        histories.iter().flatten().map(|item| (item.txid, item.height)).collect();
    let cursors = watched.iter().filter_map(|entry| entry.cursor.as_ref());
    let recent: BTreeSet<(u32, Txid, BlockHash)> = cursors
        .flat_map(SyncCursor::pending)
        .filter(|tx| listed.contains(&(tx.txid, tx.height)))
        .filter_map(|tx| Some((tx.height?, tx.txid, tx.block?)))
        .collect();
    let distinct: BTreeSet<u32> = recent.iter().map(|(height, ..)| *height).collect();
    let heights: Vec<u32> = distinct.into_iter().collect();
    let headers = client.block_headers(&heights).await?;
    let current: BTreeMap<u32, BlockHash> =
        heights.into_iter().zip(headers.iter().map(block::Header::block_hash)).collect();
    let is_remined = |(height, _, block): &(u32, Txid, BlockHash)| current[height] != *block;
    Ok(recent.into_iter().filter(is_remined).map(|(_, txid, _)| txid).collect())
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
    /// What a record needs the block of.
    mined_at: BTreeSet<(Txid, u32)>,
    /// Undecoded history left for the next rounds.
    later: BTreeSet<Txid>,
    /// Those of `txids` in a block.
    mined: BTreeSet<Txid>,
    /// Those of `txids` that were remembered without a check of who signed them, and that no server
    /// has listed for a while. One that no server returns either is given up.
    doubted: BTreeSet<Txid>,
    payers: Option<HashSet<Txid>>,
}

impl Round {
    /// Whether any input of `tx` could spend a coin of the wallet, or its fee could still matter.
    /// Then only its parents say who has to have signed it.
    fn needs_parents(&self, txid: &Txid, tx: &Transaction) -> bool {
        let could_pay = |payers: &HashSet<Txid>| {
            tx.input.iter().any(|txin| payers.contains(&txin.previous_output.txid))
        };
        !self.mined.contains(txid) || self.payers.as_ref().is_none_or(could_pay)
    }

    /// Leaves what `fetched` doesn't hold yet for the next rounds.
    pub(crate) fn put_off(&mut self, fetched: &Fetched) {
        let (read, unread) = take(&mut self.txids).into_iter().partition(|txid| fetched.has(txid));
        self.txids = read;
        self.later.extend::<BTreeSet<Txid>>(unread);
        self.mined_at.retain(|(txid, _)| self.txids.contains(txid));
        self.doubted.retain(|txid| self.txids.contains(txid));
    }

    /// Goes with [`Snapshot::unmine`]. What isn't mined needs all of its parents.
    pub(crate) fn unmine(&mut self, unproven: &BTreeSet<(Txid, u32)>) {
        self.mined_at.retain(|mined| !unproven.contains(mined));
        for (txid, _) in unproven {
            self.mined.remove(txid);
        }
    }

    pub(crate) fn leave_out(&mut self, unread: &BTreeSet<Txid>) {
        self.txids.retain(|txid| !unread.contains(txid));
    }

    /// What a server listed and nobody returned.
    pub(crate) fn withheld(&self, unread: &BTreeSet<Txid>) -> BTreeSet<Txid> {
        unread - &self.doubted
    }
}

#[derive(Debug)]
struct Served {
    tx: Transaction,
    by: EndpointLabel,
}

/// Outlives a pass cut short, so the next one fetches only what is missing. Each transaction
/// was checked against its id, so any server may serve any of them.
///
/// The id doesn't cover a witness, so one that fails the check is fetched again.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    txs: BTreeMap<Txid, Served>,
    /// What a round needs of the parents that it doesn't decode. A payout by an exchange has a
    /// hundred kilobytes of others. `None` when the parent has no such output.
    spent: HashMap<OutPoint, Option<TxOut>>,
    /// The headers of the blocks that hold them.
    pub(crate) included: BTreeMap<(Txid, u32), block::Header>,
    /// Lasts the session, so what confirms isn't fetched twice.
    pub(crate) decoded: BTreeMap<Txid, Arc<Decoded>>,
}

impl Fetched {
    pub(crate) fn add(
        &mut self,
        server: &EndpointLabel,
        served: impl IntoIterator<Item = Transaction>,
    ) {
        let served = served.into_iter().map(|tx| (tx.compute_txid(), tx));
        self.txs.extend(served.map(|(txid, tx)| (txid, Served { tx, by: server.clone() })));
    }

    fn tx(&self, txid: &Txid) -> Option<&Transaction> {
        self.txs.get(txid).map(|served| &served.tx)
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

    pub(crate) fn lacking_blocks(&self, mined: &[(Txid, u32)]) -> Vec<(Txid, u32)> {
        mined.iter().filter(|mined| !self.included.contains_key(*mined)).copied().collect()
    }

    pub(crate) fn missing_blocks(&self, round: &Round) -> Vec<(Txid, u32)> {
        self.lacking_blocks(&Vec::from_iter(round.mined_at.iter().copied()))
    }

    /// What no server could show the block of.
    pub(crate) fn unproven(&self, params: &UtxoParams, round: &Round) -> BTreeSet<(Txid, u32)> {
        let is_unproven = |mined: &&(Txid, u32)| !self.is_proven(params, mined);
        round.mined_at.iter().filter(is_unproven).copied().collect()
    }

    /// Whether a server showed the block that holds it.
    pub(crate) fn is_proven(&self, params: &UtxoParams, mined: &(Txid, u32)) -> bool {
        let has_short_txs = params.block_proof.is_some_and(|proof| proof.has_short_txs);
        let is_ambiguous =
            has_short_txs && self.tx(&mined.0).is_some_and(|tx| tx.base_size() == INNER_NODE_BYTES);
        !is_ambiguous && self.included.contains_key(mined)
    }

    pub(crate) fn pays(&self, params: &UtxoParams, txid: &Txid, script: &Script) -> bool {
        self.tx(txid).is_some_and(|tx| {
            tx.output
                .iter()
                .any(|txout| params.locking(txout.script_pubkey.as_script()).script == script)
        })
    }

    /// Call once the round itself has been asked for, and again for each answer, since a sender
    /// without an address takes a second look.
    pub(crate) fn missing_parents(&self, params: &UtxoParams, round: &Round) -> BTreeSet<Txid> {
        let read = round.txids.iter().filter_map(|txid| Some((txid, self.tx(txid)?)));
        read.flat_map(|(txid, tx)| {
            if round.needs_parents(txid, tx) {
                self.lacking_parents(tx).collect()
            } else {
                Vec::from_iter(self.unnamed_sender(params, tx))
            }
        })
        .collect()
    }

    fn lacking_parents<'a>(&'a self, tx: &'a Transaction) -> impl Iterator<Item = Txid> + 'a {
        tx.input
            .iter()
            .filter(|_| !tx.is_coinbase())
            .map(|txin| txin.previous_output)
            .filter(|spent| !self.has(&spent.txid) && !self.spent.contains_key(spent))
            .map(|spent| spent.txid)
    }

    /// The parent that would name who sent a payment to the wallet, which is all its record takes
    /// from one.
    fn unnamed_sender(&self, params: &UtxoParams, tx: &Transaction) -> Option<Txid> {
        if tx.is_coinbase() || params.is_hogex(tx) {
            return None;
        }
        for txin in tx.input.iter().take(NAMING_INPUTS) {
            let spent = txin.previous_output;
            let known = match self.spent.get(&spent) {
                Some(known) => known.as_ref(),
                None => match self.tx(&spent.txid) {
                    Some(parent) => parent.output.get(spent.vout as usize),
                    None => return Some(spent.txid),
                },
            };
            if known.is_some_and(|txout| params.address_of(&txout.script_pubkey).is_some()) {
                return None;
            }
        }
        None
    }

    fn size_bytes(&self) -> usize {
        self.txs.values().map(|served| served.tx.total_size()).sum()
    }

    pub(crate) fn is_full(&self, limit_bytes: usize) -> bool {
        self.size_bytes() > limit_bytes
    }

    /// Keeps only the spent outputs of what the round doesn't decode. A later round fetches again
    /// what no longer fits.
    pub(crate) fn shrink(&mut self, round: &Round, limit_bytes: usize) {
        let Self { txs, spent, .. } = self;
        let read = round.txids.iter().filter_map(|txid| txs.get(txid));
        for txin in read.flat_map(|served| &served.tx.input) {
            let outpoint = txin.previous_output;
            if let Some(Served { tx: parent, .. }) = txs.get(&outpoint.txid) {
                spent.insert(outpoint, parent.output.get(outpoint.vout as usize).cloned());
            }
        }
        txs.retain(|txid, _| round.txids.contains(txid) || round.later.contains(txid));
        if self.is_full(limit_bytes) {
            self.txs.retain(|txid, _| round.txids.contains(txid));
        }
    }

    /// What of the round no server returned, or not with the parents it needs. Without those
    /// nothing can say who signed it.
    pub(crate) fn unread(&self, round: &Round) -> BTreeSet<Txid> {
        let is_read = |txid: &Txid| {
            let is_whole =
                |tx| !round.needs_parents(txid, tx) || self.lacking_parents(tx).next().is_none();
            self.decoded.contains_key(txid) || self.tx(txid).is_some_and(is_whole)
        };
        round.txids.iter().filter(|txid| !is_read(txid)).copied().collect()
    }

    fn known(&self) -> (BTreeMap<Txid, &Transaction>, PrevoutMap) {
        let mut txs: BTreeMap<Txid, &Transaction> =
            self.decoded.iter().map(|(txid, decoded)| (*txid, &decoded.tx)).collect();
        txs.extend(self.txs.iter().map(|(txid, served)| (*txid, &served.tx)));
        let mut prevouts = PrevoutMap::index(txs.values().copied());
        prevouts.extend(&PrevoutMap::of(
            self.spent.iter().filter_map(|(spent, txout)| Some((*spent, txout.clone()?))),
        ));
        for decoded in self.decoded.values() {
            prevouts.extend(&decoded.prevouts);
        }
        (txs, prevouts)
    }

    /// Rounds go newest first, so a round's parents are often history a later one decodes.
    pub(crate) fn keep_later(&mut self, round: &Round, decoded: BTreeMap<Txid, Arc<Decoded>>) {
        self.decoded = decoded;
        self.txs.retain(|txid, _| round.later.contains(txid));
        self.spent.clear();
        self.included.clear();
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
    let mut failed = Vec::new();
    for txid in failed_among(params, round, &txs, &prevouts, &own_scripts) {
        let height = heights.get(&txid).copied().flatten();
        if snapshot.signed.contains(&txid) {
            snapshot.damaged.insert(txid);
        } else {
            snapshot.unsigned.insert(txid, height);
        }
        let is_by_witness = is_signed_by_witness(txs[&txid], &prevouts, &own_scripts);
        let lister = heights.contains_key(&txid).then_some(&snapshot.server);
        let served = fetched.txs.get(&txid).map(|served| &served.by);
        failed.push(Failed {
            txid,
            servers: lister.into_iter().chain(served).cloned().collect(),
            blame: Blame::of(params, txs[&txid], height.is_some(), is_by_witness),
        });
    }
    snapshot.remembered.clear();
    let snapshot = &*snapshot;
    let funding = Funding {
        params,
        txs: &txs,
        prevouts: &prevouts,
        own_scripts,
        unsigned: &snapshot.unsigned,
        later: &round.later,
        heights: &heights,
    };
    let checked = &(&round.doubted & &round.txids) - &snapshot.unsigned.keys().copied().collect();
    let given_up = &round.doubted - &checked;
    let gone = snapshot.gone(watched, &heights);
    let settled = settled_pending(watched, &gone, &heights, round, &funding);
    let read = Read {
        tip_height: snapshot.tip.height,
        round,
        fetched,
        funding: &funding,
        settled: &settled,
        damaged: &snapshot.damaged,
        checked: &checked,
        given_up: &given_up,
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
                let is_refused = snapshot.refused.contains(&index);
                addresses.push(restored(params, index, entry, cursor, is_refused, &read));
            }
            (None, None) => {}
        }
    }

    let is_caught_up = addresses
        .iter()
        .filter(|address| !snapshot.refused.contains(&address.index))
        .all(|address| !address.cursor.is_partial());
    let waiting =
        heights.iter().filter(|(txid, height)| height.is_none() && !snapshot.has_failed(txid));
    let decoded = waiting.filter_map(|(txid, _)| {
        let known = fetched.decoded.get(txid).cloned();
        let read = known.or_else(|| {
            let tx = txs.get(txid).filter(|_| round.txids.contains(txid))?;
            Some(Arc::new(Decoded::new((*tx).clone(), &prevouts)))
        });
        Some((*txid, read?))
    });
    PassOutcome {
        tip_height: snapshot.tip.height,
        addresses,
        is_caught_up,
        has_refused: !snapshot.refused.is_empty(),
        failed,
        decoded: decoded.collect(),
    }
}

/// A replacement can leave an address out, so nothing new in its history settles the original.
fn restored(
    params: &UtxoParams,
    index: usize,
    entry: &WatchedScript<'_>,
    cursor: &SyncCursor,
    is_refused: bool,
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
    cursor.trust(read.checked);
    cursor.give_up(read.given_up);
    cursor.disown(read.funding.unsigned);
    cursor.note_listed(read.heights, read.tip_height, is_refused);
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
    /// As in [`Snapshot`].
    damaged: &'a BTreeSet<Txid>,
    /// Of [`Round::doubted`], what the wallet signed after all, and the rest.
    checked: &'a BTreeSet<Txid>,
    given_up: &'a BTreeSet<Txid>,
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
    let mut reads_left: BTreeMap<Txid, u8> = BTreeMap::new();
    for item in history {
        let kept = known().find(|tx| tx.txid == item.txid);
        let is_unsigned = unsigned.contains_key(&item.txid);
        // A copy that fails the check is no news about what was read before.
        let is_old = if is_unsigned {
            entry.cursor.as_ref().is_some_and(|cursor| cursor.has_listed(item))
        } else {
            let is_waiting = item.height.is_none() && kept.is_some_and(|tx| tx.height.is_none());
            is_waiting && read.damaged.contains(&item.txid)
        };
        let mut left = entry.cursor.as_ref().and_then(|cursor| cursor.reads_left(&item.txid));
        if round.txids.contains(&item.txid) {
            left = (is_unsigned && item.height.is_some()).then(|| {
                let tx = funding.txs[&item.txid];
                if is_signed_by_witness(tx, funding.prevouts, &funding.own_scripts) {
                    left.unwrap_or(MAX_READS).saturating_sub(1)
                } else {
                    0
                }
            });
        }
        reads_left.extend(left.map(|left| (item.txid, left)));
        if is_old || fetched.has_read(entry, item) {
            remembered.extend(kept.cloned());
        } else if is_unsigned && item.height.is_none() {
            // Counts as read, or the pass would ask for it again until its deadline.
        } else if round.txids.contains(&item.txid) {
            let tx = funding.txs[&item.txid];
            let block = item.height.and_then(|height| fetched.included.get(&(item.txid, height)));
            let confirmed = item.height.map(|height| Confirmed {
                height,
                unix_seconds: block.map(|header| i64::from(header.time)),
            });
            let (record, fee) =
                tx_record(params, &viewpoint, tx, funding.prevouts, confirmed, tip_height);
            remembered.push(CursorPending {
                txid: item.txid,
                direction: record.direction,
                spends: spends_of(tx),
                fee,
                height: item.height,
                block: block
                    .filter(|_| params.block_proof.is_some())
                    .map(block::Header::block_hash),
                unlisted: None,
                is_checked: params.can_check_signatures() && !is_unsigned,
                is_given_up: false,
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
            remembered.push(CursorPending { height: None, block: None, ..left.clone() });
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

    let has_unread_coins = coins.len() + refused.len() < listed.len();
    let build = if read_history.len() < history.len() || has_unread_coins {
        SyncCursor::partial
    } else if refused.is_empty() {
        SyncCursor::new
    } else {
        SyncCursor::misstated
    };
    let mut cursor = build(&coins, &read_history, remembered);
    cursor.trust(read.checked);
    cursor.give_up(read.given_up);
    cursor.read_again(reads_left);
    cursor.note_listed(heights, tip_height, false);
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
        self.spends.iter().any(|outpoint| tx.spends.contains(outpoint))
            && (self.is_mined || (params.can_replace() && is_dearer()))
    }
}

/// The pending transactions that can no longer be mined, or so it looks.
///
/// Only one gone from every history counts. A server that still lists one hasn't seen it replaced.
fn settled_pending(
    watched: &[WatchedScript<'_>],
    gone: &Unsettled,
    heights: &HashMap<Txid, Option<u32>>,
    round: &Round,
    funding: &Funding<'_>,
) -> BTreeSet<Txid> {
    let Funding { params, txs, prevouts, unsigned, .. } = *funding;
    let is_mined = |txid: &Txid| heights.get(txid).is_some_and(Option::is_some);
    // An older version stored forged ones, so one a cursor remembers waits for a pass that reads it.
    let can_settle = |txid: &Txid| !unsigned.contains_key(txid) && !round.later.contains(txid);
    let known = watched.iter().filter_map(|entry| entry.cursor.as_ref());
    let mut rivals: Vec<Rival> = known
        .flat_map(SyncCursor::pending)
        .filter(|tx| tx.is_checked || !params.can_check_signatures())
        .filter(|tx| heights.contains_key(&tx.txid) && can_settle(&tx.txid))
        .map(|tx| Rival { spends: tx.spends.clone(), is_mined: is_mined(&tx.txid), fee: tx.fee })
        .collect();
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
    settled.extend(gone.strangers_unlisted_for(CONFIRMATION_WATCH_DEPTH));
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
    use jelly_electrum::OldBlocks;

    use super::*;
    use crate::fixtures::{BITCOIN, RECEIVED_SAT, Received, received};
    use crate::params::{BlockProof, BumpMethod};
    use crate::test_util::{
        BLOCK_UNIX_SECONDS, FakeChain, MINED_AT, TIP, TestKey, signed_by, test_key, tx_paying,
        tx_spending, tx_spending_each, units,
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

    fn server() -> EndpointLabel {
        EndpointLabel::new("ssl", "electrum.invalid", None)
    }

    async fn run(
        client: &ElectrumClient,
        watched: &[WatchedScript<'_>],
        fetched: &mut Fetched,
        events: &dyn EventSink,
    ) -> Result<PassOutcome, UtxoError> {
        run_on(&BITCOIN, client, watched, fetched, events).await
    }

    async fn run_on(
        params: &UtxoParams,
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
        let round = snapshot.next_round(params, watched, fetched, usize::MAX);
        fetched
            .add(client.label(), client.txs(&fetched.missing(&round)).await?.into_iter().flatten());
        let parents: Vec<Txid> = fetched.missing_parents(params, &round).into_iter().collect();
        fetched.add(client.label(), client.txs(&parents).await?.into_iter().flatten());
        assert!(fetched.unread(&round).is_empty());
        let mined = fetched.missing_blocks(&round);
        let headers = client.inclusions(&mined, OldBlocks::Proven).await?;
        fetched.included.extend(mined.into_iter().zip(headers.into_iter().flatten()));
        let outcome = reconcile(params, watched, &mut snapshot, &round, fetched, events);
        fetched.keep_later(&round, outcome.decoded.clone());
        Ok(outcome)
    }

    #[test]
    fn a_server_answers_only_for_a_copy_that_no_honest_one_has() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let bare = tx_spending(&tx_paying(&[(ours.script_pubkey(), 9_000)]), 0, &[]);
        let mut odd = bare.clone();
        odd.input[0].witness.push([1]);
        let proof = BlockProof { height: 1, root: [0; 32], max_target: 1, has_short_txs: true };
        let proven = UtxoParams { block_proof: Some(proof), ..*BITCOIN };
        for (tx, is_mined, is_by_witness, expected) in [
            (&bare, false, false, [Blame::Servers; 2]),
            (&odd, false, true, [Blame::Servers; 2]),
            (&bare, true, true, [Blame::Servers; 2]),
            (&odd, true, true, [Blame::Unclear; 2]),
            (&bare, true, false, [Blame::Unclear, Blame::Nobody]),
        ] {
            let blamed =
                [&*BITCOIN, &proven].map(|params| Blame::of(params, tx, is_mined, is_by_witness));
            assert_eq!(blamed, expected, "mined: {is_mined}, by witness: {is_by_witness}");
        }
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
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        };
        let sent = [&original, &later].map(|tx| pending(tx, TxDirection::Outgoing)).to_vec();
        let received = vec![pending(&later, TxDirection::Incoming)];
        // One an older version stored could be forged.
        let known = |is_checked| CursorPending {
            height: Some(MINED_AT),
            is_checked,
            ..pending(&replacement, TxDirection::Outgoing)
        };
        let watched_with = |rival: Option<CursorPending>| {
            let sent = sent.iter().cloned().chain(rival).collect();
            [(7, chain.ours.script(), sent), (8, other.script(), received.clone())].map(
                |(address_id, script, pending)| WatchedScript {
                    address_id,
                    script,
                    cursor: Some(SyncCursor::new(&[], &[], pending)),
                    has_listed_coins: true,
                },
            )
        };
        let mut gone = Unsettled::default();
        gone.extend(sent.iter().chain(&received));
        let mined = HistoryEntry { txid: replacement.compute_txid(), height: Some(MINED_AT) };
        let heights = heights_of(&[vec![mined], Vec::new()]);

        let txs = BTreeMap::from([(replacement.compute_txid(), &replacement)]);
        let round = Round {
            txids: txs.keys().copied().collect(),
            mined_at: BTreeSet::new(),
            later: BTreeSet::new(),
            mined: BTreeSet::new(),
            doubted: BTreeSet::new(),
            payers: None,
        };
        let (unsigned, prevouts) = (BTreeMap::new(), PrevoutMap::index([&replacement]));
        let settled = |txs: &BTreeMap<Txid, &Transaction>, rival| {
            let funding = Funding {
                params: &BITCOIN,
                txs,
                prevouts: &prevouts,
                own_scripts: Vec::new(),
                unsigned: &unsigned,
                later: &round.later,
                heights: &heights,
            };
            settled_pending(&watched_with(rival), &gone, &heights, &round, &funding)
        };
        let both = [&original, &later].map(Transaction::compute_txid).into();
        assert_eq!(settled(&txs, None), both);
        assert!(
            settled(&BTreeMap::new(), None).is_empty(),
            "a transaction gone from the history with nothing seen to conflict with it may \
             still confirm"
        );
        assert_eq!(settled(&BTreeMap::new(), Some(known(true))), both);
        assert!(settled(&BTreeMap::new(), Some(known(false))).is_empty());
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
        let params = UtxoParams { bump_method: Some(BumpMethod::ChildPaysForParent), ..*BITCOIN };
        let mut fetched = Fetched::default();
        let outcome = run_on(&params, &client, &watched, &mut fetched, &events).await.unwrap();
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
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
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
            let round = snapshot.next_round(&BITCOIN, &watched, &fetched, 1);
            let served = [&forged[0], &forged[1], &chain.payment, &chain.funding];
            fetched.add(&server(), served.map(Transaction::clone));
            let outcome = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
            let [address] = <[AddressPass; 1]>::try_from(outcome.addresses).unwrap();
            decoded.extend(address.records.into_iter().map(|record| record.txid));
            cursor = address.cursor;
        }
        assert!(!cursor.is_partial(), "each round of one takes the next, not a forged one again");
        assert_eq!(decoded, [BITCOIN.txid(chain.payment.compute_txid())]);
        let unlisted =
            CursorPending { unlisted: Some(Unlisted { blocks: 0, tip_height: TIP }), ..kept };
        assert_eq!(cursor.pending(), [unlisted], "no server lists the send");
    }

    #[tokio::test]
    async fn a_pass_reads_a_damaged_mined_send_once_however_many_rounds_it_takes() {
        let chain = chain();
        let older = tx_paying(&[(chain.ours.script_pubkey(), CHANGE_SAT)]);
        let send = chain.spending(&chain.payment, 0, &[(chain.theirs.script_pubkey(), SENT_SAT)]);
        let mut damaged = send.clone();
        damaged.input[0].witness.clear();
        let mined = |height| i32::try_from(height).expect("a height fits");
        chain.fake.history(&[
            (older.compute_txid(), mined(MINED_AT - 2)),
            (chain.payment.compute_txid(), mined(MINED_AT - 1)),
            (send.compute_txid(), mined(MINED_AT)),
        ]);
        chain.fake.unspent(&[]);
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let mut cursor: Option<SyncCursor> = None;
        for expected in [Some(2), Some(1), Some(0), Some(0)] {
            // Another address changes who shares them, so a pass can have more than one round.
            if let Some(cursor) = &mut cursor {
                let others = [&older, &chain.payment].map(Transaction::compute_txid);
                cursor.forget(&others.into());
            }
            let mut fetched = Fetched::default();
            let watched = chain.watched(cursor.clone());
            let mut snapshot = Snapshot::fetch(&client, &watched, TIP_NOW, &fetched).await.unwrap();
            let mut rounds = 0;
            loop {
                let watched = chain.watched(cursor.clone());
                let round = snapshot.next_round(&BITCOIN, &watched, &fetched, 1);
                fetched.add(
                    &server(),
                    [&older, &chain.payment, &damaged, &chain.funding].map(Clone::clone),
                );
                let outcome =
                    reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
                let [address] = <[AddressPass; 1]>::try_from(outcome.addresses).unwrap();
                cursor = Some(address.cursor);
                rounds += 1;
                if outcome.is_caught_up {
                    break;
                }
                assert!(rounds < 4, "it never ends");
            }
            assert!(rounds > 1);
            assert_eq!(cursor.as_ref().unwrap().reads_left(&send.compute_txid()), expected);
        }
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

        let round = snapshot.next_round(&BITCOIN, &watched, &fetched, 1);
        let wanted = BTreeSet::from([chain.payment.compute_txid(), newer.compute_txid()]);
        assert_eq!(round.txids, wanted, "the coin's transaction and the newest of the rest");
        let served = [&chain.payment, &newer, &chain.funding, &older];
        fetched.add(&server(), served.map(Transaction::clone));
        let first = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
        fetched.keep_later(&round, first.decoded.clone());
        assert_eq!(fetched.txs.len(), 1, "only what a later round decodes is kept");
        let address = &first.addresses[0];
        assert_eq!(address.cursor.balance(), units(RECEIVED_SAT));
        assert_eq!(address.records.len(), 2);
        assert!(!first.progress(&BITCOIN).is_history_complete);
        let stored = SyncCursor::decode(&address.cursor.encode()).expect("a partial cursor");
        assert_eq!(stored, address.cursor);
        assert!(!stored.matches(&stored.history()), "a partial cursor matches no history");

        let watched = chain.watched(Some(stored));
        let round = snapshot.next_round(&BITCOIN, &watched, &fetched, 1);
        assert_eq!(round.txids, BTreeSet::from([older.compute_txid()]));
        assert!(fetched.missing(&round).is_empty(), "the first round's read is reused");
        let last = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
        assert!(last.progress(&BITCOIN).is_history_complete);
        assert_eq!(last.addresses[0].records.len(), 1, "nothing is reported twice");
        assert_eq!(last.addresses[0].cursor.balance(), units(RECEIVED_SAT));
        assert!(last.addresses[0].cursor.matches(&snapshot.histories[0]));
    }

    #[tokio::test]
    async fn a_coin_a_full_round_puts_off_is_neither_lost_nor_called_wrong() {
        let chain = chain();
        let second = tx_paying(&[(chain.ours.script_pubkey(), SENT_SAT)]);
        let listed =
            [(chain.payment.compute_txid(), RECEIVED_SAT), (second.compute_txid(), SENT_SAT)];
        let height = i32::try_from(MINED_AT).unwrap();
        chain.fake.history(&listed.map(|(txid, _)| (txid, height)));
        chain.fake.unspent(&listed.map(|(txid, sat)| (txid, 0, sat, MINED_AT)));
        let client = chain.client().await;
        let events = FakeEventSink::new();
        let mut fetched = Fetched::default();
        let mut watched = chain.watched(None);
        let mut snapshot = Snapshot::fetch(&client, &watched, TIP_NOW, &fetched).await.unwrap();
        let mut balances = Vec::new();
        for tx in [&chain.payment, &second] {
            let mut round = snapshot.next_round(&BITCOIN, &watched, &fetched, usize::MAX);
            assert!(round.txids.contains(&tx.compute_txid()));
            fetched.add(&server(), [tx.clone(), chain.funding.clone()]);
            assert!(fetched.is_full(1) && !fetched.is_full(1_000_000));
            round.put_off(&fetched);
            assert_eq!(round.txids, BTreeSet::from([tx.compute_txid()]));
            let outcome = reconcile(&BITCOIN, &watched, &mut snapshot, &round, &fetched, &events);
            fetched.keep_later(&round, outcome.decoded.clone());
            let [address] = <[AddressPass; 1]>::try_from(outcome.addresses).unwrap();
            assert!(address.refused.is_empty(), "{:?}", address.refused);
            assert_eq!(address.records.len(), 1);
            balances.push((Utxo::total(&address.coins), outcome.is_caught_up));
            watched = chain.watched(Some(address.cursor));
        }
        let whole = units(RECEIVED_SAT + SENT_SAT);
        assert_eq!(balances, [(units(RECEIVED_SAT), false), (whole, true)]);
        assert!(watched[0].cursor.as_ref().unwrap().matches(&snapshot.histories[0]));
    }

    #[test]
    fn a_parent_is_kept_as_the_outputs_the_round_spends() {
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2).script_pubkey();
        let batch = tx_paying(&vec![(theirs.clone(), 1_000); 500]);
        let spent = [3, 9_999].map(|vout| OutPoint { txid: batch.compute_txid(), vout });
        let tx = tx_spending_each(&spent, &[(theirs, 900)]);
        let later = tx_paying(&[(ScriptBuf::new(), 1)]);
        let round = Round {
            txids: BTreeSet::from([tx.compute_txid()]),
            mined_at: BTreeSet::new(),
            later: BTreeSet::from([later.compute_txid()]),
            mined: BTreeSet::new(),
            doubted: BTreeSet::new(),
            payers: None,
        };
        let mut fetched = Fetched::default();
        fetched.add(&server(), [tx.clone()]);
        assert_eq!(fetched.missing_parents(&BITCOIN, &round), [batch.compute_txid()].into());
        assert_eq!(fetched.unread(&round), round.txids);
        fetched.add(&server(), [batch.clone(), later.clone()]);
        fetched.shrink(&round, usize::MAX);

        assert!(fetched.missing_parents(&BITCOIN, &round).is_empty());
        assert!(fetched.unread(&round).is_empty(), "nobody can have output 9,999");
        assert_eq!(fetched.size_bytes(), tx.total_size() + later.total_size());
        let (_, prevouts) = fetched.known();
        assert_eq!(prevouts.get(spent[0]), Some(&batch.output[3]));
        assert_eq!(prevouts.get(spent[1]), None);

        // Another output of the same parent takes another look at it.
        let other = tx_spending(&batch, 4, &[(ScriptBuf::new(), 900)]);
        let round = Round { txids: BTreeSet::from([other.compute_txid()]), ..round };
        fetched.add(&server(), [other]);
        assert_eq!(fetched.missing_parents(&BITCOIN, &round), [batch.compute_txid()].into());
        fetched.shrink(&round, 0);
        assert!(!fetched.has(&later.compute_txid()), "it is fetched again in its own round");
    }
}
