use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::mem;
use std::ops::RangeInclusive;

use jelly_core::{Amount, Clock};
use monero_wallet::WalletOutput;
use monero_wallet::transaction::Timelock;

use crate::balance::{MoneroBalance, sum};
use crate::decoys::OutputPlace;
use crate::params::{
    LOCK_WINDOW, REORG_WINDOW, RETURNED_TX_BLOCKS, TRUSTED_REORG_BLOCKS, UNMINED_GRACE_BLOCKS,
};
use crate::pending::{InFlight, Sender, TerminalSend};
use crate::pool::Unmined;
use crate::subaddress::Subaddress;
use crate::tx_key::TxKey;
use crate::watched::Watched;
use crate::window::{Lookahead, Window};

/// An unreadable clock reads as the epoch, so a time-locked output stays locked.
pub(crate) fn timelock_now_secs(clock: &dyn Clock) -> u64 {
    clock.now_secs().ok().and_then(|secs| u64::try_from(secs).ok()).unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Spend {
    pub txid: [u8; 32],
    pub height: u64,
    /// A reorganization removed its block, which put the transaction back in the mempool.
    pub is_orphaned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockRef {
    pub height: u64,
    pub hash: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockLink {
    pub height: u64,
    pub hash: [u8; 32],
    pub previous: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recorded {
    Fresh,
    /// A second output under a key already seen, the burning bug. Only one of them is
    /// spendable.
    Raised {
        by: u64,
    },
    Burnt,
    /// The output itself was recorded before, and counts for this much.
    Known {
        amount: u64,
    },
}

pub(crate) struct OwnedOutput {
    output: WalletOutput,
    height: u64,
    timestamp_secs: u64,
    key_image: [u8; 32],
    spend: Option<Spend>,
    reported_to: Option<i64>,
}

impl fmt::Debug for OwnedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedOutput")
            .field("transaction", &hex::encode(self.output.transaction()))
            .field("index_in_transaction", &self.output.index_in_transaction())
            .field("height", &self.height)
            .field("is_spent", &self.spend.is_some())
            .finish_non_exhaustive()
    }
}

impl OwnedOutput {
    pub(crate) const fn new(
        output: WalletOutput,
        height: u64,
        timestamp_secs: u64,
        key_image: [u8; 32],
        spend: Option<Spend>,
    ) -> Self {
        Self { output, height, timestamp_secs, key_image, spend, reported_to: None }
    }

    #[must_use]
    pub(crate) const fn with_reported_to(mut self, address_id: Option<i64>) -> Self {
        self.reported_to = address_id;
        self
    }

    pub(crate) const fn output(&self) -> &WalletOutput {
        &self.output
    }

    pub(crate) const fn height(&self) -> u64 {
        self.height
    }

    pub(crate) const fn timestamp_secs(&self) -> u64 {
        self.timestamp_secs
    }

    pub(crate) const fn key_image(&self) -> [u8; 32] {
        self.key_image
    }

    pub(crate) const fn spend(&self) -> Option<Spend> {
        self.spend
    }

    fn mined_spend(&self) -> Option<Spend> {
        self.spend.filter(|spend| !spend.is_orphaned)
    }

    pub(crate) const fn reported_to(&self) -> Option<i64> {
        self.reported_to
    }

    pub(crate) fn amount(&self) -> u64 {
        self.output.commitment().amount
    }

    pub(crate) fn place(&self) -> OutputPlace {
        OutputPlace { height: self.height, index: self.output.index_on_blockchain() }
    }

    fn id(&self) -> ([u8; 32], u64) {
        (self.output.transaction(), self.output.index_in_transaction())
    }

    /// wallet2's rule for two outputs under one key. A spend of either burns both.
    fn outweighs(&self, counted: &Self) -> bool {
        counted.spend.is_none() && self.amount() > counted.amount()
    }

    pub(crate) fn subaddress(&self) -> Subaddress {
        subaddress_of(&self.output)
    }

    /// A coinbase output's sixty-block lock is an additional timelock, so this covers
    /// it.
    fn is_time_locked(&self, tip: u64, now_secs: u64) -> bool {
        match self.output.additional_timelock() {
            Timelock::None => false,
            Timelock::Block(block) => block as u64 > tip.saturating_add(1),
            Timelock::Time(time) => time > now_secs,
        }
    }

    fn is_unlocked(&self, tip: u64, now_secs: u64) -> bool {
        is_unlocked_at(self.height, tip) && !self.is_time_locked(tip, now_secs)
    }
}

const fn is_unlocked_at(output_height: u64, tip: u64) -> bool {
    tip.saturating_add(1) >= output_height.saturating_add(LOCK_WINDOW)
}

/// The scanner reports the primary address, `(0, 0)`, as `None`.
pub(crate) fn subaddress_of(output: &WalletOutput) -> Subaddress {
    output
        .subaddress()
        .map_or(Subaddress::PRIMARY, |index| Subaddress::new(index.account(), index.address()))
}

pub(crate) struct DoubtedOutput {
    key_image: [u8; 32],
    id: ([u8; 32], u64),
    pub height: u64,
}

/// What the sends blob holds.
///
/// No `Debug`, because the rings are keyed by key image.
#[derive(Default)]
pub(crate) struct Sends {
    in_flight: BTreeMap<[u8; 32], InFlight>,
    terminal: Vec<TerminalSend>,
    /// Outlives each [`TerminalSend`], since a rescan has to file the send there again and a
    /// recipient can ask for a proof at any time.
    senders: BTreeMap<[u8; 32], Sender>,
    /// Member positions in ascending order, by the spent output's key image.
    rings: BTreeMap<[u8; 32], Vec<u64>>,
    /// Never persisted.
    first_attempts: BTreeSet<[u8; 32]>,
    /// Never persisted.
    resent_at: BTreeMap<[u8; 32], u64>,
    /// Never persisted. Offers no node has answered, which are made again.
    open_offers: BTreeSet<[u8; 32]>,
    /// Never persisted. What each send in flight pays the wallet itself, in piconero. That is its
    /// change, and the payment too where it goes to an address of the wallet.
    returns: BTreeMap<[u8; 32], BTreeMap<Subaddress, u64>>,
}

impl Sends {
    pub(crate) fn new(
        in_flight: Vec<InFlight>,
        terminal: Vec<TerminalSend>,
        senders: BTreeMap<[u8; 32], Sender>,
        rings: BTreeMap<[u8; 32], Vec<u64>>,
    ) -> Self {
        let mut sends = Self { terminal, senders, rings, ..Self::default() };
        for send in in_flight {
            sends.track(send);
        }
        sends
    }

    pub(crate) fn in_flight(&self) -> impl Iterator<Item = &InFlight> {
        self.in_flight.values()
    }

    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub(crate) fn terminal(&self) -> &[TerminalSend] {
        &self.terminal
    }

    pub(crate) const fn senders(&self) -> &BTreeMap<[u8; 32], Sender> {
        &self.senders
    }

    pub(crate) const fn rings(&self) -> &BTreeMap<[u8; 32], Vec<u64>> {
        &self.rings
    }

    pub(crate) fn track(&mut self, send: InFlight) {
        self.in_flight.insert(send.txid, send);
    }

    pub(crate) fn forget(&mut self, txid: &[u8; 32]) -> Option<InFlight> {
        self.returns.remove(txid);
        self.in_flight.remove(txid)
    }

    pub(crate) fn without_returns(&self) -> impl Iterator<Item = &InFlight> {
        self.in_flight.values().filter(|send| !self.returns.contains_key(&send.txid))
    }

    pub(crate) fn note_returns(&mut self, txid: [u8; 32], returns: BTreeMap<Subaddress, u64>) {
        if self.in_flight.contains_key(&txid) {
            self.returns.insert(txid, returns);
        }
    }

    pub(crate) fn begin_first_attempt(&mut self, send: InFlight) {
        self.first_attempts.insert(send.txid);
        self.track(send);
    }

    pub(crate) fn end_first_attempt(&mut self, txid: &[u8; 32]) {
        self.first_attempts.remove(txid);
    }

    /// A send still in its first attempt may not be durable yet, and a resend would make a
    /// refusal of that attempt prove nothing.
    pub(crate) fn to_follow_up(&self) -> impl Iterator<Item = &InFlight> {
        self.in_flight.values().filter(|send| !self.first_attempts.contains(&send.txid))
    }

    /// Once per tip, because a restricted node hides a transaction for minutes while
    /// Dandelion++ relays it.
    pub(crate) fn claim_resend(&mut self, txid: [u8; 32], tip: u64) -> bool {
        self.resent_at.insert(txid, tip) != Some(tip)
    }

    /// Returns the height noted before.
    pub(crate) fn open_offer(&mut self, txid: &[u8; 32], at_height: Option<u64>) -> Option<u64> {
        let send = self.in_flight.get_mut(txid)?;
        self.open_offers.insert(*txid);
        mem::replace(&mut send.offered_at_height, at_height)
    }

    pub(crate) fn is_offer_open(&self, txid: &[u8; 32]) -> bool {
        self.open_offers.contains(txid)
    }

    pub(crate) fn close_offer(&mut self, txid: &[u8; 32]) {
        self.open_offers.remove(txid);
    }

    pub(crate) fn remember_rings(&mut self, chosen: BTreeMap<[u8; 32], Vec<u64>>) -> bool {
        let mut has_changed = false;
        for (key_image, positions) in chosen {
            if self.rings.get(&key_image) != Some(&positions) {
                self.rings.insert(key_image, positions);
                has_changed = true;
            }
        }
        has_changed
    }

    pub(crate) fn sent_from(&self, txid: &[u8; 32]) -> Option<Subaddress> {
        self.in_flight
            .get(txid)
            .map(|send| send.subaddress)
            .or_else(|| {
                self.terminal.iter().find(|send| send.txid == *txid).map(|send| send.subaddress)
            })
            .or_else(|| self.senders.get(txid).map(|sender| sender.subaddress))
    }

    pub(crate) fn tx_key(&self, txid: &[u8; 32]) -> Option<&TxKey> {
        let in_flight = self.in_flight.get(txid).and_then(|send| send.tx_key.as_ref());
        let terminal = self.terminal.iter().find(|send| send.txid == *txid);
        in_flight
            .or_else(|| terminal?.tx_key.as_ref())
            .or_else(|| self.senders.get(txid)?.tx_key.as_ref())
    }

    fn reserved_key_images(&self) -> impl Iterator<Item = &[u8; 32]> {
        self.in_flight.values().flat_map(|send| &send.key_images)
    }
}

/// Every block from `restore_height` up to `next_height` was scanned, with no gap. Those below
/// `rescan_height` were scanned for every subaddress in `lookahead`, and so were the rest unless
/// it's set.
///
/// The `by_*` tables derive from `outputs`, and [`ScanState::reindex`] rebuilds them,
/// so a restore trusts only the vector.
pub(crate) struct ScanState {
    public_spend: [u8; 32],
    restore_height: u64,
    next_height: u64,
    node_tip_height: u64,
    lookahead_major: u32,
    lookahead_minor: u32,
    /// Where reading the scanned blocks again, for a wider window, goes on.
    rescan_height: Option<u64>,
    /// The last subaddress of each account that ever had a row, so one that the user removed
    /// isn't taken for one the wallet never knew.
    listed: BTreeMap<u32, u32>,
    outputs: Vec<OwnedOutput>,
    /// Only the output that counts, where several share one key.
    by_key_image: HashMap<[u8; 32], usize>,
    by_id: HashMap<([u8; 32], u64), usize>,
    /// Oldest first, at most [`REORG_WINDOW`].
    recent_blocks: VecDeque<BlockRef>,
    sends: Sends,
    /// The scan blob carries this, so a committed scan acknowledges the terminal sends
    /// up to it.
    settled_through: u64,
    /// By transaction id. None of these is one the wallet sent itself.
    unmined: BTreeMap<[u8; 32], Unmined>,
    /// Never persisted. A pass compares it to tell that its batch predates a reset.
    generation: u64,
    /// Never persisted. The ring node that didn't find an output, by the output's key image.
    doubted: BTreeMap<[u8; 32], String>,
}

impl fmt::Debug for ScanState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanState")
            .field("restore_height", &self.restore_height)
            .field("next_height", &self.next_height)
            .field("tip_height", &self.tip_height())
            .field("lookahead", &self.lookahead())
            .field("rescan_height", &self.rescan_height)
            .field("outputs", &self.outputs.len())
            .field("recent_blocks", &self.recent_blocks.len())
            .field("unmined", &self.unmined.len())
            .field("in_flight_sends", &self.sends.in_flight.values())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl ScanState {
    pub(crate) fn new(public_spend: [u8; 32], restore_height: u64, lookahead: (u32, u32)) -> Self {
        Self {
            public_spend,
            restore_height,
            next_height: restore_height,
            node_tip_height: 0,
            lookahead_major: lookahead.0,
            lookahead_minor: lookahead.1,
            rescan_height: None,
            listed: BTreeMap::new(),
            outputs: Vec::new(),
            by_key_image: HashMap::new(),
            by_id: HashMap::new(),
            recent_blocks: VecDeque::new(),
            sends: Sends::default(),
            settled_through: 0,
            unmined: BTreeMap::new(),
            generation: 0,
            doubted: BTreeMap::new(),
        }
    }

    pub(crate) const fn public_spend(&self) -> [u8; 32] {
        self.public_spend
    }

    pub(crate) const fn restore_height(&self) -> u64 {
        self.restore_height
    }

    pub(crate) const fn next_height(&self) -> u64 {
        self.next_height
    }

    pub(crate) const fn advance_to(&mut self, height: u64) {
        if height > self.next_height {
            self.next_height = height;
        }
    }

    /// Never below the last block scanned, so a node that is behind locks no output again.
    pub(crate) fn tip_height(&self) -> u64 {
        self.recent_blocks
            .back()
            .map_or(self.node_tip_height, |last| last.height.max(self.node_tip_height))
    }

    pub(crate) const fn set_tip_height(&mut self, height: u64) {
        self.node_tip_height = height;
    }

    pub(crate) const fn has_scanned(&self, from: u64, to: u64) -> bool {
        self.restore_height <= from && to < self.next_height
    }

    pub(crate) const fn lookahead(&self) -> (u32, u32) {
        (self.lookahead_major, self.lookahead_minor)
    }

    pub(crate) const fn rescan_height(&self) -> Option<u64> {
        self.rescan_height
    }

    pub(crate) fn rescan_from(&mut self, height: u64) {
        self.rescan_height = (height < self.next_height).then_some(height);
    }

    /// What a scan looks for from now on. It follows payments and rows past the lookahead, which
    /// blocks already scanned may not have been read for.
    pub(crate) fn window(&self, lookahead: Lookahead) -> Window {
        let mut window = Window::new(self.lookahead(), lookahead);
        for (&major, &minor) in &self.listed {
            window.follow(Subaddress::new(major, minor));
        }
        for output in &self.outputs {
            window.follow(output.subaddress());
        }
        window
    }

    pub(crate) const fn listed(&self) -> &BTreeMap<u32, u32> {
        &self.listed
    }

    pub(crate) fn note_listed(&mut self, subaddress: Subaddress) {
        let last = self.listed.entry(subaddress.major).or_default();
        *last = subaddress.minor.max(*last);
    }

    /// The subaddresses up to the last one paid that never had a row. An account past the first
    /// counts only while it holds coins.
    pub(crate) fn unlisted(&self) -> BTreeMap<u32, RangeInclusive<u32>> {
        let mut last_paid: BTreeMap<u32, (u32, bool)> = BTreeMap::new();
        for output in &self.outputs {
            let Subaddress { major, minor } = output.subaddress();
            let (last, holds_coins) = last_paid.entry(major).or_default();
            *last = minor.max(*last);
            *holds_coins |= output.spend.is_none();
        }
        last_paid
            .into_iter()
            .filter(|&(major, (_, holds_coins))| major == 0 || holds_coins)
            .map(|(major, (last, _))| {
                let first = self.listed.get(&major).map_or(0, |listed| listed.saturating_add(1));
                (major, first..=last)
            })
            .filter(|(_, minors)| !minors.is_empty())
            .collect()
    }

    pub(crate) fn outputs(&self) -> &[OwnedOutput] {
        &self.outputs
    }

    pub(crate) fn recent_blocks(&self) -> impl Iterator<Item = &BlockRef> {
        self.recent_blocks.iter()
    }

    pub(crate) const fn sends(&self) -> &Sends {
        &self.sends
    }

    pub(crate) const fn sends_mut(&mut self) -> &mut Sends {
        &mut self.sends
    }

    pub(crate) fn restore_sends(&mut self, sends: Sends) {
        self.sends = sends;
    }

    pub(crate) const fn unmined(&self) -> &BTreeMap<[u8; 32], Unmined> {
        &self.unmined
    }

    pub(crate) fn note_unmined(&mut self, txid: [u8; 32], unmined: Unmined) {
        self.unmined.insert(txid, unmined);
    }

    /// The transactions a reorganization is about to take out of their blocks from `floor` up.
    pub(crate) fn return_to_pool(&mut self, watched: &Watched, floor: u64) {
        let mut rows: BTreeMap<[u8; 32], BTreeSet<i64>> = BTreeMap::new();
        let mut funding: BTreeMap<[u8; 32], &OwnedOutput> = BTreeMap::new();
        let mut spent: BTreeMap<[u8; 32], BTreeSet<[u8; 32]>> = BTreeMap::new();
        for output in &self.outputs {
            if output.height >= floor {
                rows.entry(output.output.transaction()).or_default().extend(output.reported_to);
            }
            if let Some(spend) = output.mined_spend().filter(|spend| spend.height >= floor) {
                spent.entry(spend.txid).or_default().insert(output.key_image);
                let largest = funding.entry(spend.txid).or_insert(output);
                if output.amount() > largest.amount() {
                    *largest = output;
                }
            }
        }
        for (txid, output) in funding {
            rows.entry(txid).or_default().extend(watched.attribute(output.subaddress()));
        }
        let seen_at_height = self.tip_height();
        for (txid, address_ids) in rows {
            if self.sends.sent_from(&txid).is_none() {
                let (spends, pays) = (spent.remove(&txid).unwrap_or_default(), BTreeMap::new());
                self.note_unmined(txid, Unmined { seen_at_height, address_ids, spends, pays });
            }
        }
    }

    /// Lets go of what a block holds or no pool does. Returns the rows that are left without a
    /// transaction.
    pub(crate) fn settle_unmined(&mut self, pooled: &BTreeSet<[u8; 32]>) -> Vec<([u8; 32], i64)> {
        let tip = self.tip_height();
        let mut gone = Vec::new();
        for (txid, mut unmined) in mem::take(&mut self.unmined) {
            // Its coins stay held for as long as a pool may keep it, and the row says why.
            if self.has_orphaned_spend(&txid) && !self.has_mined(&txid) {
                self.unmined.insert(txid, unmined);
                continue;
            }
            if self.has_mined(&txid) {
                let has_spent = self.has_mined_spend(&txid);
                let kept: BTreeSet<i64> = self
                    .counted_outputs()
                    .filter(|output| output.output.transaction() == txid)
                    .filter_map(OwnedOutput::reported_to)
                    .collect();
                unmined.address_ids.retain(|id| !has_spent && !kept.contains(id));
            } else if pooled.contains(&txid) {
                unmined.seen_at_height = tip;
                self.unmined.insert(txid, unmined);
                continue;
            } else if tip.saturating_sub(unmined.seen_at_height) < UNMINED_GRACE_BLOCKS {
                self.unmined.insert(txid, unmined);
                continue;
            }
            gone.extend(unmined.address_ids.into_iter().map(|address_id| (txid, address_id)));
        }
        gone
    }

    /// The unmined transactions that another one ruled out by spending a coin of theirs, in a block
    /// deeper than any reorganization has reached. Each comes with a block remembered at or above
    /// that one, whose id covers it.
    pub(crate) fn displaced_unmined(&self) -> Vec<([u8; 32], BlockRef)> {
        let Some(last) = self.recent_blocks.back() else { return Vec::new() };
        let covering = |(txid, unmined): (&[u8; 32], &Unmined)| {
            let others = unmined
                .spends
                .iter()
                .filter_map(|image| self.spend_of(image))
                .filter(|spend| spend.txid != *txid);
            let height = others.map(|spend| spend.height).min()?;
            let is_deep = last.height.saturating_sub(height) >= TRUSTED_REORG_BLOCKS;
            let block = self.recent_blocks.iter().find(|block| block.height >= height)?;
            is_deep.then_some((*txid, *block))
        };
        self.unmined.iter().filter_map(covering).collect()
    }

    /// Frees the coins only it spends. Returns the rows that are left without a transaction.
    pub(crate) fn give_up_unmined(&mut self, txid: &[u8; 32]) -> BTreeSet<i64> {
        self.release_spends(|spend| spend.is_orphaned && spend.txid == *txid);
        self.unmined.remove(txid).map_or_else(BTreeSet::new, |unmined| unmined.address_ids)
    }

    fn has_mined_spend(&self, txid: &[u8; 32]) -> bool {
        self.outputs
            .iter()
            .any(|output| output.mined_spend().is_some_and(|spend| spend.txid == *txid))
    }

    pub(crate) fn has_mined(&self, txid: &[u8; 32]) -> bool {
        self.has_mined_spend(txid)
            || self.outputs.iter().any(|output| output.output.transaction() == *txid)
    }

    /// What the wallet has or expects under a key, in piconero. Another output there adds only
    /// what it holds beyond this.
    pub(crate) fn counted_under(&self, key_image: &[u8; 32], other_than: &[u8; 32]) -> u64 {
        let mined = self.by_key_image.get(key_image).map_or(0, |&position| {
            let output = &self.outputs[position];
            if output.spend.is_some() { u64::MAX } else { output.amount() }
        });
        let unmined = self
            .unmined
            .iter()
            .filter(|&(txid, _)| txid != other_than)
            .filter_map(|(_, unmined)| unmined.pays.get(key_image).copied());
        unmined.fold(mined, u64::max)
    }

    /// A coin of the wallet's that no block has spent.
    pub(crate) fn unspent(&self, key_image: &[u8; 32]) -> Option<&OwnedOutput> {
        let output = &self.outputs[*self.by_key_image.get(key_image)?];
        output.mined_spend().is_none().then_some(output)
    }

    /// Inputs of the wallet's sends and of what another copy of it sent.
    pub(crate) fn reserved_key_images(&self) -> HashSet<[u8; 32]> {
        let elsewhere = self.unmined.values().flat_map(|unmined| &unmined.spends);
        self.sends.reserved_key_images().chain(elsewhere).copied().collect()
    }

    pub(crate) const fn settled_through(&self) -> u64 {
        self.settled_through
    }

    pub(crate) const fn settle_through(&mut self, checkpoint: u64) {
        if checkpoint > self.settled_through {
            self.settled_through = checkpoint;
        }
    }

    /// Returns whether it acknowledged a terminal send.
    pub(crate) fn replace_scan(&mut self, mut committed: Self) -> bool {
        let Sends { terminal, senders, .. } = &mut self.sends;
        let before = terminal.len();
        terminal.retain(|send| {
            let is_kept = send.checkpoint > committed.settled_through
                || (!send.is_failed && !has_spend(&committed.outputs, send.txid));
            if !is_kept {
                let sender = Sender { subaddress: send.subaddress, tx_key: send.tx_key.clone() };
                senders.insert(send.txid, sender);
            }
            is_kept
        });
        let has_acknowledged = before != terminal.len();
        committed.sends = mem::take(&mut self.sends);
        committed.doubted = mem::take(&mut self.doubted);
        for (&major, &minor) in &self.listed {
            committed.note_listed(Subaddress::new(major, minor));
        }
        committed.generation = self.generation;
        *self = committed;
        has_acknowledged
    }

    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) const fn synced_height(&self) -> u64 {
        if self.next_height > self.restore_height {
            self.next_height - 1
        } else {
            self.restore_height
        }
    }

    /// Only growth makes the scanned blocks worth reading again, because an index inside the
    /// window was visible to each of them. What they held stays until then.
    pub(crate) fn cover(&mut self, (major, minor): (u32, u32)) -> bool {
        if major <= self.lookahead_major && minor <= self.lookahead_minor {
            return false;
        }
        self.lookahead_major = major.max(self.lookahead_major);
        self.lookahead_minor = minor.max(self.lookahead_minor);
        self.rescan_from(self.restore_height);
        if self.rescan_height.is_none() {
            // A first batch on its way was asked for with the narrower window.
            self.generation += 1;
        }
        true
    }

    /// Goes past `wanted`, so a run of new subaddresses costs one rescan.
    pub(crate) fn widen(&mut self, wanted: Subaddress, lookahead: Lookahead) -> bool {
        let wider = |current: u32, wanted: u32, step: u32| {
            if wanted < current { current } else { wanted.saturating_add(step.max(1)) }
        };
        self.cover((
            wider(self.lookahead_major, wanted.major, lookahead.major),
            wider(self.lookahead_minor, wanted.minor, lookahead.minor),
        ))
    }

    /// Keeps the sends and rings, because a rescan doesn't undo a broadcast.
    pub(crate) fn reset_scan(&mut self) {
        self.next_height = self.restore_height;
        self.rescan_height = None;
        self.outputs.clear();
        self.recent_blocks.clear();
        self.reindex();
        self.generation += 1;
    }

    /// An output below the old birthday may be spent in a block already scanned, so a
    /// lower birthday restarts the scan. So does one past the frontier, because the
    /// blocks it skips may spend an output already found.
    pub(crate) fn set_restore_height(&mut self, height: u64) {
        let has_gap = height < self.restore_height || height > self.next_height;
        self.restore_height = height;
        if has_gap {
            self.reset_scan();
        } else if let Some(rescan) = self.rescan_height {
            self.rescan_from(rescan.max(height));
        }
    }

    /// Whether the blocks belong to another branch than the ones remembered.
    pub(crate) fn has_forked_from(&self, links: &[BlockLink]) -> bool {
        links.iter().any(|link| {
            let replaced = |height, hash| self.hash_at(height).is_some_and(|known| known != hash);
            replaced(link.height, link.hash)
                || link.height.checked_sub(1).is_some_and(|parent| replaced(parent, link.previous))
        })
    }

    /// The lowest of `hashes`, which count from `from`, that isn't the id of the block remembered
    /// there.
    pub(crate) fn first_replaced(&self, from: u64, hashes: &[[u8; 32]]) -> Option<BlockRef> {
        (from..).zip(hashes).find_map(|(height, &hash)| {
            self.hash_at(height)
                .is_some_and(|known| known != hash)
                .then_some(BlockRef { height, hash })
        })
    }

    fn hash_at(&self, height: u64) -> Option<[u8; 32]> {
        self.recent_blocks.iter().find(|block| block.height == height).map(|block| block.hash)
    }

    /// A fork with nothing remembered under it may reach any depth.
    pub(crate) fn has_block_below(&self, height: u64) -> bool {
        self.recent_blocks.front().is_some_and(|oldest| oldest.height < height)
    }

    pub(crate) fn txids_from(&self, height: u64) -> BTreeSet<[u8; 32]> {
        let received = self
            .outputs
            .iter()
            .filter(|output| output.height >= height)
            .map(|output| output.output.transaction());
        let spent = self
            .outputs
            .iter()
            .filter_map(OwnedOutput::mined_spend)
            .filter(|spend| spend.height >= height)
            .map(|spend| spend.txid);
        received.chain(spent).collect()
    }

    /// Never moves the frontier forward, so a reset between locating a fork and
    /// rewinding to it stands.
    pub(crate) fn rewind_to(&mut self, height: u64) {
        let floor = height.max(self.restore_height);
        self.outputs.retain(|output| output.height < floor);
        for output in &mut self.outputs {
            if let Some(spend) = &mut output.spend
                && spend.height >= floor
            {
                spend.is_orphaned = true;
            }
        }
        self.recent_blocks.retain(|block| block.height < floor);
        self.next_height = self.next_height.min(floor);
        if let Some(rescan) = self.rescan_height {
            self.rescan_from(rescan);
        }
        self.reindex();
    }

    pub(crate) fn note_block(&mut self, block: BlockRef) {
        if self.recent_blocks.back().is_some_and(|last| last.height >= block.height) {
            self.recent_blocks.retain(|known| known.height < block.height);
        }
        self.recent_blocks.push_back(block);
        while self.recent_blocks.len() as u64 > REORG_WINDOW {
            self.recent_blocks.pop_front();
        }
    }

    pub(crate) fn record_output(&mut self, output: OwnedOutput) -> Recorded {
        if let Some(&known) = self.by_id.get(&output.id()) {
            let is_counted = self.by_key_image.get(&output.key_image) == Some(&known);
            return Recorded::Known { amount: if is_counted { output.amount() } else { 0 } };
        }
        let recorded = match self.by_key_image.get(&output.key_image) {
            None => Recorded::Fresh,
            Some(&position) => {
                let counted = &self.outputs[position];
                if output.outweighs(counted) {
                    Recorded::Raised { by: output.amount() - counted.amount() }
                } else {
                    Recorded::Burnt
                }
            }
        };
        let position = self.outputs.len();
        self.outputs.push(output);
        self.index_at(position);
        recorded
    }

    /// `None` when the output isn't the wallet's, or another transaction spent it.
    pub(crate) fn mark_spent(
        &mut self,
        key_image: &[u8; 32],
        txid: [u8; 32],
        height: u64,
    ) -> Option<usize> {
        let index = *self.by_key_image.get(key_image)?;
        let output = &mut self.outputs[index];
        let spend = Spend { txid, height, is_orphaned: false };
        if output.mined_spend().is_some_and(|known| known != spend) {
            return None;
        }
        output.spend = Some(spend);
        Some(index)
    }

    /// An orphaned transaction can still be mined again while a mempool holds it.
    pub(crate) fn release_orphaned_spends(&mut self) {
        let Some(scanned) = self.recent_blocks.back().map(|last| last.height) else { return };
        self.release_spends(|spend| {
            spend.is_orphaned && scanned.saturating_sub(spend.height) >= RETURNED_TX_BLOCKS
        });
    }

    fn release_spends(&mut self, is_over: impl Fn(Spend) -> bool) {
        let mut has_released = false;
        for output in &mut self.outputs {
            if output.spend.is_some_and(&is_over) {
                output.spend = None;
                has_released = true;
            }
        }
        if has_released {
            self.reindex();
        }
    }

    /// Each position comes with what its output added beyond a smaller one under its key.
    pub(crate) fn take_unreported(&mut self, watched: &Watched) -> Vec<(usize, u64)> {
        let mut unreported = BTreeSet::new();
        for (position, output) in self.outputs.iter_mut().enumerate() {
            let address_id = watched.address_id_of(output.subaddress());
            if output.reported_to != address_id {
                output.reported_to = address_id;
                if address_id.is_some() {
                    unreported.insert(position);
                }
            }
        }
        if unreported.is_empty() {
            return Vec::new();
        }
        let mut counted: HashMap<[u8; 32], u64> = HashMap::new();
        let mut taken = Vec::with_capacity(unreported.len());
        for (position, output) in self.outputs.iter().enumerate() {
            let held = counted.entry(output.key_image).or_default();
            let added = output.amount().saturating_sub(*held);
            *held = if output.spend.is_some() { u64::MAX } else { *held + added };
            if added > 0 && unreported.contains(&position) {
                taken.push((position, added));
            }
        }
        taken
    }

    pub(crate) fn doubt_index(&mut self, key_image: [u8; 32], ring_endpoint: &str) {
        self.doubted.insert(key_image, ring_endpoint.to_owned());
    }

    pub(crate) fn doubted(&self) -> Vec<(DoubtedOutput, String)> {
        self.doubted
            .iter()
            .filter_map(|(&key_image, ring_endpoint)| {
                let output = &self.outputs[*self.by_key_image.get(&key_image)?];
                let doubted = DoubtedOutput { key_image, id: output.id(), height: output.height };
                Some((doubted, ring_endpoint.clone()))
            })
            .collect()
    }

    pub(crate) fn settle_doubt(&mut self, doubted: &DoubtedOutput) {
        self.doubted.remove(&doubted.key_image);
    }

    /// A node gives only a block's first position, so if one output moved, the whole block did.
    pub(crate) fn correct_indexes(
        &mut self,
        doubted: &DoubtedOutput,
        reread: Vec<OwnedOutput>,
    ) -> bool {
        let moves = |known: &OwnedOutput, reread: &OwnedOutput| {
            known.output.index_on_blockchain() != reread.output.index_on_blockchain()
        };
        let has_moved = reread.iter().any(|output| {
            output.id() == doubted.id
                && self.by_id.get(&doubted.id).is_some_and(|&at| moves(&self.outputs[at], output))
        });
        if has_moved {
            for output in reread {
                if let Some(&position) = self.by_id.get(&output.id()) {
                    self.outputs[position].output = output.output;
                }
            }
        }
        has_moved
    }

    pub(crate) fn retire_landed(&mut self, txid: &[u8; 32]) {
        self.retire(txid, false);
    }

    pub(crate) fn retire_failed(&mut self, txid: &[u8; 32]) {
        self.retire(txid, true);
    }

    fn retire(&mut self, txid: &[u8; 32], is_failed: bool) {
        let checkpoint = self
            .sends
            .terminal
            .iter()
            .map(|send| send.checkpoint)
            .fold(self.settled_through, u64::max)
            + 1;
        self.sends.resent_at.remove(txid);
        self.sends.close_offer(txid);
        if let Some(send) = self.sends.forget(txid) {
            self.sends.terminal.push(TerminalSend {
                txid: send.txid,
                subaddress: send.subaddress,
                amount_piconero: send.amount_piconero,
                recipient: send.recipient.clone(),
                tx_key: send.tx_key.clone(),
                checkpoint,
                is_failed,
            });
        }
    }

    /// Nothing else can land for them. Without this their coins would wait for
    /// [`ScanState::release_orphaned_spends`].
    pub(crate) fn release_spends_of_failed_sends(&mut self) {
        let failed: HashSet<[u8; 32]> = self
            .sends
            .terminal
            .iter()
            .filter(|send| send.is_failed)
            .map(|send| send.txid)
            .collect();
        self.release_spends(|spend| spend.is_orphaned && failed.contains(&spend.txid));
    }

    pub(crate) fn has_orphaned_spend(&self, txid: &[u8; 32]) -> bool {
        self.outputs.iter().any(|output| {
            output.spend.is_some_and(|spend| spend.is_orphaned && spend.txid == *txid)
        })
    }

    /// A send abandoned for its budget can still land.
    pub(crate) fn mark_landed_terminal_sends(&mut self) {
        for send in &mut self.sends.terminal {
            if send.is_failed && has_spend(&self.outputs, send.txid) {
                send.is_failed = false;
            }
        }
    }

    /// Whether a block is too deep for a reorganization to remove.
    pub(crate) fn is_buried(&self, height: u64) -> bool {
        self.tip_height().saturating_sub(height) >= REORG_WINDOW
    }

    /// An output whose spend is buried can't be spent again.
    pub(crate) fn prune_rings(&mut self) -> bool {
        let mut rings = mem::take(&mut self.sends.rings);
        let before = rings.len();
        rings.retain(|key_image, _| {
            self.spend_of(key_image).is_none_or(|spend| !self.is_buried(spend.height))
        });
        self.sends.rings = rings;
        self.sends.rings.len() != before
    }

    pub(crate) fn spend_of(&self, key_image: &[u8; 32]) -> Option<Spend> {
        let index = *self.by_key_image.get(key_image)?;
        self.outputs[index].mined_spend()
    }

    pub(crate) fn balances(&self, tip: u64, now_secs: u64) -> BTreeMap<Subaddress, MoneroBalance> {
        let mut balances: BTreeMap<Subaddress, MoneroBalance> = BTreeMap::new();
        let mut replaced: HashSet<[u8; 32]> = HashSet::new();
        for send in self.sends.in_flight() {
            let Some(returns) = self.sends.returns.get(&send.txid) else { continue };
            // A block that holds the send, or another spend of its coins, says it all.
            if self.has_mined(&send.txid) || send.has_settled(self) {
                continue;
            }
            replaced.extend(&send.key_images);
            for (&subaddress, &amount_piconero) in returns {
                let balance = balances.entry(subaddress).or_default();
                balance.confirming = sum(balance.confirming, Amount::from(amount_piconero));
            }
        }
        let reserved = self.reserved_key_images();
        for output in self.counted_outputs() {
            if output.mined_spend().is_some() || replaced.contains(&output.key_image) {
                continue;
            }
            let balance = balances.entry(output.subaddress()).or_default();
            let part = if output.spend.is_some() || reserved.contains(&output.key_image) {
                &mut balance.reserved
            } else if output.is_time_locked(tip, now_secs) {
                &mut balance.maturing
            } else if is_unlocked_at(output.height, tip) {
                &mut balance.spendable
            } else {
                &mut balance.confirming
            };
            *part = sum(*part, Amount::from(output.amount()));
        }
        balances
    }

    pub(crate) fn account_balance(&self, major: u32, tip: u64, now_secs: u64) -> MoneroBalance {
        self.balances(tip, now_secs)
            .into_iter()
            .filter(|(subaddress, _)| subaddress.major == major)
            .fold(MoneroBalance::default(), |account, (_, balance)| account.plus(balance))
    }

    fn counted_outputs(&self) -> impl Iterator<Item = &OwnedOutput> {
        self.outputs
            .iter()
            .enumerate()
            .filter(|(position, output)| self.by_key_image.get(&output.key_image) == Some(position))
            .map(|(_, output)| output)
    }

    /// Largest first, which minimizes inputs and so the fee, at some privacy cost against
    /// wallet2's randomized selection. The index tie-break makes it deterministic, so a
    /// rebuild picks the same inputs and conflicts with the transaction it replaces
    /// instead of adding to it.
    pub(crate) fn spendable_outputs(
        &self,
        major: u32,
        tip: u64,
        now_secs: u64,
    ) -> Vec<&OwnedOutput> {
        let reserved = self.reserved_key_images();
        let mut chosen: Vec<&OwnedOutput> = self
            .counted_outputs()
            .filter(|output| output.subaddress().major == major)
            .filter(|output| output.spend.is_none())
            .filter(|output| output.is_unlocked(tip, now_secs))
            .filter(|output| !reserved.contains(&output.key_image))
            .collect();
        chosen.sort_unstable_by(|a, b| {
            b.amount()
                .cmp(&a.amount())
                .then_with(|| a.output.index_on_blockchain().cmp(&b.output.index_on_blockchain()))
        });
        chosen
    }

    pub(crate) fn has_unlocked_since(&self, major: u32, height: u64, now_secs: u64) -> bool {
        let tip = self.tip_height();
        height < tip
            && self
                .spendable_outputs(major, tip, now_secs)
                .iter()
                .any(|output| !output.is_unlocked(height, now_secs))
    }

    /// `None` for duplicate outputs, which [`ScanState::record_output`] refuses while
    /// scanning but a blob could still hold.
    pub(crate) fn with_scanned(
        mut self,
        recent_blocks: VecDeque<BlockRef>,
        outputs: Vec<OwnedOutput>,
    ) -> Option<Self> {
        self.recent_blocks = recent_blocks;
        self.outputs = outputs;
        self.reindex();
        let is_distinct = self.by_id.len() == self.outputs.len();
        is_distinct.then_some(self)
    }

    fn reindex(&mut self) {
        self.by_key_image.clear();
        self.by_id.clear();
        for position in 0..self.outputs.len() {
            self.index_at(position);
        }
    }

    fn index_at(&mut self, position: usize) {
        let output = &self.outputs[position];
        self.by_id.insert(output.id(), position);
        if let Some(&counted) = self.by_key_image.get(&output.key_image)
            && !output.outweighs(&self.outputs[counted])
        {
            return;
        }
        self.by_key_image.insert(output.key_image, position);
    }
}

fn has_spend(outputs: &[OwnedOutput], txid: [u8; 32]) -> bool {
    outputs.iter().any(|output| output.spend.is_some_and(|spend| spend.txid == txid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::{decode_scan, encode_scan};
    use crate::fixtures::{PUBLIC_SPEND, in_flight, recorded_outputs};

    fn state() -> ScanState {
        ScanState::new(PUBLIC_SPEND, 100, (4, 4))
    }

    #[test]
    fn terminal_checkpoints_are_distinct_and_acknowledged_only_by_a_committed_scan() {
        let mut state = state();
        for marker in [1, 2, 3] {
            let mut send = in_flight([marker; 32], Vec::new());
            send.subaddress = Subaddress::new(0, u32::from(marker));
            state.sends_mut().track(send);
        }
        state.retire_failed(&[1; 32]);
        let mut earlier = ScanState::new(PUBLIC_SPEND, 100, (4, 4));
        earlier.settle_through(1);
        state.retire_failed(&[2; 32]);
        assert_eq!(
            state.sends().terminal().iter().map(|send| send.checkpoint).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(state.replace_scan(earlier));
        assert_eq!(state.sends().terminal().len(), 1);
        assert_eq!(state.sends().sent_from(&[2; 32]), Some(Subaddress::new(0, 2)));
        assert_eq!(state.sends().in_flight_count(), 1);
        state.reset_scan();
        assert_eq!(state.sends().terminal().len(), 1);
        assert_eq!(state.sends().in_flight_count(), 1);
        state.retire_landed(&[3; 32]);
        let mut reset = ScanState::new(PUBLIC_SPEND, 100, (4, 4));
        reset.settle_through(3);
        assert!(state.replace_scan(reset));
        assert_eq!(
            state.sends().terminal().len(),
            1,
            "a reset watermark alone cannot acknowledge a spend"
        );
        assert_eq!(state.sends().sent_from(&[3; 32]), Some(Subaddress::new(0, 3)));
    }

    #[test]
    fn a_send_reported_failed_is_marked_landed_once_the_scan_sees_its_own_spend() {
        let mut state = state();
        let outputs = recorded_outputs();
        let image = outputs[0].key_image();
        for owned in outputs {
            state.record_output(owned);
        }
        for marker in [1, 2] {
            state.sends_mut().track(in_flight([marker; 32], vec![image]));
            state.retire_failed(&[marker; 32]);
        }
        state.mark_landed_terminal_sends();
        assert!(state.sends().terminal().iter().all(|send| send.is_failed), "nothing spent yet");

        state.mark_spent(&image, [1; 32], 200);
        state.mark_landed_terminal_sends();
        assert_eq!(
            state.sends().terminal().iter().map(|send| send.is_failed).collect::<Vec<_>>(),
            vec![false, true],
            "only the send whose own spend the scan saw landed"
        );
    }

    #[test]
    fn a_ring_outlives_a_rescan_and_goes_once_its_spend_is_past_any_reorganization() {
        let mut state = state();
        let outputs = recorded_outputs();
        let image = outputs[0].key_image();
        for owned in outputs {
            state.record_output(owned);
        }
        let unknown = [0xee; 32];
        assert!(
            state
                .sends_mut()
                .remember_rings(BTreeMap::from([(image, vec![1, 2, 3]), (unknown, vec![4])]))
        );
        assert!(
            !state.sends_mut().remember_rings(BTreeMap::from([(image, vec![1, 2, 3])])),
            "nothing new"
        );

        state.reset_scan();
        let committed = ScanState::new(PUBLIC_SPEND, 100, (4, 4));
        state.replace_scan(committed);
        assert_eq!(state.sends().rings().len(), 2, "a rescan does not unsee a ring");
        for owned in recorded_outputs() {
            state.record_output(owned);
        }

        let tip = 1_000;
        state.set_tip_height(tip);
        assert!(!state.prune_rings(), "an unspent output keeps its ring");
        state.mark_spent(&image, [7; 32], tip - REORG_WINDOW + 1);
        assert!(!state.prune_rings(), "a reorganization could still undo the spend");
        state.set_tip_height(tip + 1);
        assert!(state.prune_rings());
        assert_eq!(
            state.sends().rings().keys().collect::<Vec<_>>(),
            [&unknown],
            "an unknown output keeps its ring"
        );
    }

    /// The offsets follow `WalletOutput::write`, with the transaction id first and the amount
    /// after the index (8), blockchain index (8), key (32), key offset (32), and mask (32).
    fn twin(owned: &OwnedOutput, amount: u64) -> OwnedOutput {
        let mut bytes = Vec::new();
        owned.output().write(&mut bytes).expect("writing to a Vec cannot fail");
        bytes[..32].copy_from_slice(&[0xee; 32]);
        bytes[144..152].copy_from_slice(&amount.to_le_bytes());
        let output = WalletOutput::read(&mut bytes.as_slice()).expect("the twin decodes");
        assert_eq!(output.commitment().amount, amount);
        OwnedOutput::new(output, owned.height() + 1, 0, owned.key_image(), None)
    }

    #[test]
    fn bug_the_larger_of_two_outputs_under_one_key_is_the_one_that_counts() {
        let mut state = state();
        let first = recorded_outputs().swap_remove(0);
        let larger = first.amount() * 1_000;
        let second = twin(&first, larger);
        state.record_output(first);
        state.record_output(second);
        // wallet2's `process_new_transaction` replaces an unspent output with a larger one.
        assert_eq!(
            state.account_balance(0, 1_000, 0).total(),
            Amount::from(larger),
            "expected the larger output to count, since the smaller one under its key burns it \
             if spent first"
        );
    }

    #[test]
    fn the_smaller_output_under_a_key_counts_again_once_a_reorganization_removes_the_larger() {
        let mut state = state();
        let first = recorded_outputs().swap_remove(0);
        let (small, height) = (first.amount(), first.height());
        let second = twin(&first, small * 1_000);
        state.restore_height = 0;
        state.record_output(first);
        assert_eq!(state.record_output(second), Recorded::Raised { by: small * 999 });
        state.rewind_to(height + 1);
        assert_eq!(state.account_balance(0, 1_000, 0).total(), Amount::from(small));
    }

    #[test]
    fn a_coin_a_reorganized_send_spent_is_held_until_no_mempool_can_still_keep_the_send() {
        let mut state = state();
        state.restore_height = 0;
        let owned = recorded_outputs().swap_remove(0);
        let (image, amount) = (owned.key_image(), Amount::from(owned.amount()));
        state.record_output(owned);
        state.mark_spent(&image, [7; 32], 200);
        state.rewind_to(200);
        assert_eq!(state.spend_of(&image), None, "the send is in no block");

        for (scanned, spendable) in
            [(200 + RETURNED_TX_BLOCKS - 1, Amount::ZERO), (200 + RETURNED_TX_BLOCKS, amount)]
        {
            state.note_block(BlockRef { height: scanned, hash: [1; 32] });
            state.release_orphaned_spends();
            let balance = state.account_balance(0, scanned, 0);
            assert_eq!((balance.total(), balance.spendable()), (amount, spendable), "{scanned}");
        }
    }

    #[test]
    fn the_lock_window_boundary_is_ten_confirmations() {
        assert!(!is_unlocked_at(100, 100));
        assert!(!is_unlocked_at(100, 108));
        assert!(is_unlocked_at(100, 109));
        assert!(is_unlocked_at(100, 110));
    }

    /// The time lock is the varint after the amount.
    fn time_locked(height: u64, additional: Timelock) -> OwnedOutput {
        let first = recorded_outputs().swap_remove(0);
        let mut bytes = Vec::new();
        first.output().write(&mut bytes).expect("writing to a Vec cannot fail");
        bytes.splice(152..153, additional.serialize());
        let output = WalletOutput::read(&mut bytes.as_slice()).expect("the output decodes");
        assert_eq!(output.additional_timelock(), additional);
        OwnedOutput::new(output, height, 0, first.key_image(), None)
    }

    #[test]
    fn a_time_locked_and_a_mined_output_unlock_when_the_chain_says_so() {
        const TIP: u64 = 3_000_000;
        const NOW: u64 = 1_800_000_000;
        // monerod's `v2_coinbase_tx_7f88a52a.bin`.
        const MINED: u64 = 3_000_000;
        let old = TIP - 1_000;
        let block = |height: u64| Timelock::Block(usize::try_from(height).expect("a height"));
        for (height, additional, tip, now_secs, is_spendable) in [
            (old, Timelock::None, TIP, NOW, true),
            (old, block(TIP), TIP, NOW, true),
            (old, block(TIP + 1), TIP, NOW, true),
            (old, block(TIP + 2), TIP, NOW, false),
            (old, Timelock::Time(NOW - 1), TIP, NOW, true),
            (old, Timelock::Time(NOW + 3_600), TIP, NOW, false),
            (old, Timelock::Time(NOW - 1), TIP, 0, false),
            (old, block(1), old + 8, NOW, false),
            (old, block(1), old + 9, NOW, true),
            (MINED, block(MINED + 60), MINED + 58, NOW, false),
            (MINED, block(MINED + 60), MINED + 59, NOW, true),
        ] {
            let mut state = state();
            let owned = time_locked(height, additional);
            let amount = Amount::from(owned.amount());
            state.record_output(owned);
            let balance = state.account_balance(0, tip, now_secs);
            let case = format!("{additional:?} at height {height} and tip {tip}");
            assert_eq!(balance.total(), amount, "{case}");
            assert_eq!(balance.locked().is_zero(), is_spendable, "{case}");
            assert_eq!(
                state.spendable_outputs(0, tip, now_secs).len(),
                usize::from(is_spendable),
                "{case}"
            );
        }
    }

    #[test]
    fn a_mining_reward_matures_while_a_young_payment_confirms() {
        const MINED: u64 = 3_000_000;
        let reward = Timelock::Block(usize::try_from(MINED + 60).expect("a height"));
        for (additional, tip, is_confirming, is_maturing) in [
            (Timelock::None, MINED + 8, true, false),
            (Timelock::None, MINED + 9, false, false),
            (reward, MINED + 8, false, true),
            (reward, MINED + 58, false, true),
            (reward, MINED + 59, false, false),
        ] {
            let mut state = state();
            state.record_output(time_locked(MINED, additional));
            let balance = state.account_balance(0, tip, 0);
            let held = (!balance.confirming.is_zero(), !balance.maturing.is_zero());
            assert_eq!(held, (is_confirming, is_maturing), "{additional:?} at {tip}");
        }
    }

    /// Its other coin is free only once the send is given up, and its change never comes.
    #[test]
    fn a_send_whose_coin_went_into_another_transaction_returns_nothing() {
        let mut state = state();
        let [taken, left]: [OwnedOutput; 2] =
            recorded_outputs().try_into().expect("two coins of the account");
        let (images, amount) = ([taken.key_image(), left.key_image()], left.amount());
        let returns = BTreeMap::from([(taken.subaddress(), 1)]);
        state.record_output(taken);
        state.record_output(left);
        state.sends_mut().track(in_flight([9; 32], images.to_vec()));
        state.sends_mut().note_returns([9; 32], returns);
        assert_eq!(state.account_balance(0, 1_000, 0).total(), Amount::from(1), "on its way");
        state.mark_spent(&images[0], [7; 32], 200);
        let balance = state.account_balance(0, 1_000, 0);
        assert_eq!((balance.total(), balance.reserved), (Amount::from(amount), balance.total()));
    }

    /// The first is what earlier versions stored.
    #[test]
    fn a_returned_send_is_ruled_out_only_by_a_deep_spend_of_a_coin_noted_with_it() {
        let [taken, left]: [OwnedOutput; 2] =
            recorded_outputs().try_into().expect("two coins of the account");
        let images = [taken.key_image(), left.key_image()];
        let (returned, other) = ([9; 32], [7; 32]);
        let mut state = state();
        for output in [taken, left] {
            state.record_output(output);
        }
        for image in &images {
            state.mark_spent(image, returned, 200);
        }
        state.rewind_to(200);
        state.mark_spent(&images[0], other, 200);
        for (spends, last, is_ruled_out) in [
            (BTreeSet::new(), 220, false),
            (BTreeSet::from(images), 219, false),
            (BTreeSet::from(images), 220, true),
        ] {
            state.recent_blocks.clear();
            for height in 200..=last {
                state.note_block(BlockRef { height, hash: [1; 32] });
            }
            let (address_ids, pays) = (BTreeSet::from([7]), BTreeMap::new());
            let case = format!("{} coins noted, last block {last}", spends.len());
            state
                .note_unmined(returned, Unmined { seen_at_height: 200, address_ids, spends, pays });
            let stored = encode_scan(&state);
            let mut restored = decode_scan(&stored, PUBLIC_SPEND).expect("it restores");
            let block = BlockRef { height: 200, hash: [1; 32] };
            let expected = if is_ruled_out { vec![(returned, block)] } else { Vec::new() };
            assert_eq!(restored.displaced_unmined(), expected, "{case}");
            assert_eq!(restored.settle_unmined(&BTreeSet::new()), [], "{case}: it waits its week");
            assert!(restored.has_orphaned_spend(&returned), "{case}: the other coin is held");
        }
        assert_eq!(state.give_up_unmined(&returned), BTreeSet::from([7]));
        assert_eq!(state.unspent(&images[1]).map(OwnedOutput::spend), Some(None));
        assert_eq!(state.spend_of(&images[0]).map(|spend| spend.txid), Some(other));
    }

    /// As after a birthday was raised past the coins it spent.
    #[test]
    fn the_change_of_a_send_whose_coins_are_unknown_counts_once() {
        let mut state = state();
        let change = recorded_outputs().swap_remove(0);
        let (txid, amount) = (change.output().transaction(), change.amount());
        state.sends_mut().track(in_flight(txid, vec![[1; 32]]));
        let returns = BTreeMap::from([(change.subaddress(), amount)]);
        state.sends_mut().note_returns(txid, returns.clone());
        let total = |state: &ScanState| state.account_balance(0, 1_000, 0).total();
        assert_eq!(total(&state), Amount::from(amount), "on its way");
        state.record_output(change);
        assert_eq!(total(&state), Amount::from(amount), "in a block");
        state.retire_landed(&txid);
        state.sends_mut().note_returns(txid, returns);
        assert_eq!(total(&state), Amount::from(amount), "final");
        assert_eq!(state.sends().without_returns().count(), 0);
    }

    #[test]
    fn a_second_output_under_a_spent_key_adds_nothing() {
        let first = || recorded_outputs().swap_remove(0);
        let amount = first().amount();
        for (is_twin_first, twin_amount) in
            [(false, amount * 1_000), (false, amount), (true, amount * 1_000)]
        {
            let mut state = state();
            let twin = twin(&first(), twin_amount);
            let image = twin.key_image();
            let (before, after) = if is_twin_first { (twin, first()) } else { (first(), twin) };
            state.record_output(before);
            state.mark_spent(&image, [7; 32], 200);
            assert_eq!(state.record_output(after), Recorded::Burnt);

            let blob = encode_scan(&state);
            let restored = decode_scan(&blob, PUBLIC_SPEND).expect("it restores");
            for state in [&state, &restored] {
                let balance = state.account_balance(0, 1_000, 0);
                assert_eq!(balance.total(), Amount::ZERO, "{twin_amount}");
                assert!(state.spendable_outputs(0, 1_000, 0).is_empty(), "{twin_amount}");
            }
        }
    }

    #[test]
    fn an_equal_twin_of_an_unspent_output_counts_once() {
        let mut state = state();
        let first = recorded_outputs().swap_remove(0);
        let amount = first.amount();
        let second = twin(&first, amount);
        state.record_output(first);
        assert_eq!(state.record_output(second), Recorded::Burnt);
        assert_eq!(state.account_balance(0, 1_000, 0).total(), Amount::from(amount));
        assert_eq!(state.spendable_outputs(0, 1_000, 0).len(), 1);
    }

    #[test]
    fn widening_grows_by_the_lookahead_so_a_run_costs_one_rescan() {
        const LOOKAHEAD: Lookahead = Lookahead { major: 10, minor: 20 };
        let mut state = state();
        state.advance_to(500);
        assert!(!state.widen(Subaddress::PRIMARY, LOOKAHEAD), "already inside the window");
        assert_eq!(state.rescan_height(), None);
        assert!(state.widen(Subaddress::new(4, 0), LOOKAHEAD));
        assert_eq!((state.lookahead(), state.rescan_height()), ((14, 4), Some(100)));
        state.rescan_from(300);
        assert!(!state.widen(Subaddress::new(13, 3), LOOKAHEAD), "one rescan covers a whole run");
        assert_eq!(state.rescan_height(), Some(300), "and it goes on");
        assert!(state.widen(Subaddress::new(0, 4), LOOKAHEAD));
        assert_eq!((state.lookahead(), state.rescan_height()), ((14, 24), Some(100)));
        state.rescan_from(500);
        assert_eq!(state.rescan_height(), None, "every scanned block was read again");
    }

    #[test]
    fn a_window_that_grows_before_the_first_block_leaves_nothing_to_read_again() {
        let mut state = state();
        let generation = state.generation();
        assert!(state.widen(Subaddress::new(0, 9), Lookahead { major: 1, minor: 1 }));
        assert_eq!(state.rescan_height(), None);
        assert_ne!(state.generation(), generation, "but a batch on its way is discarded");
    }

    #[test]
    fn a_rescan_follows_the_frontier_and_the_birthday() {
        let mut state = state();
        state.advance_to(500);
        state.cover((9, 9));
        state.rescan_from(400);
        state.rewind_to(450);
        assert_eq!((state.next_height(), state.rescan_height()), (450, Some(400)));
        state.set_restore_height(420);
        assert_eq!(state.rescan_height(), Some(420));
        state.rewind_to(420);
        assert_eq!(state.rescan_height(), None);
        state.advance_to(500);
        state.cover((10, 9));
        state.set_restore_height(50);
        assert_eq!(state.rescan_height(), None, "the whole scan starts again");
    }

    fn paid_to(account: u32, address: u32) -> OwnedOutput {
        let first = recorded_outputs().swap_remove(0);
        let mut bytes = Vec::new();
        first.output().write(&mut bytes).expect("writing to a Vec cannot fail");
        // The subaddress flag follows the time lock, and the index follows the flag.
        let index = [&[1][..], &account.to_le_bytes(), &address.to_le_bytes()].concat();
        bytes.splice(153..154, index);
        let tag = [account.to_le_bytes(), address.to_le_bytes()].concat();
        bytes[..8].copy_from_slice(&tag);
        let output = WalletOutput::read(&mut bytes.as_slice()).expect("the output decodes");
        let mut image = [0; 32];
        image[..8].copy_from_slice(&tag);
        OwnedOutput::new(output, 100, 0, image, None)
    }

    #[test]
    fn a_paid_subaddress_is_unlisted_until_a_row_at_or_past_it_was_there() {
        let mut state = state();
        assert!(state.unlisted().is_empty());
        for (account, address) in [(0, 1), (0, 3), (2, 1), (5, 0)] {
            state.record_output(paid_to(account, address));
        }
        let (mut spent, mut five) = ([0; 32], [0; 32]);
        spent[0] = 2;
        spent[4] = 1;
        five[0] = 5;
        state.mark_spent(&spent, [7; 32], 200).expect("the coin of account 2");
        assert_eq!(
            state.unlisted(),
            BTreeMap::from([(0, 0..=3), (5, 0..=0)]),
            "account 2 holds nothing any more"
        );
        state.note_listed(Subaddress::new(0, 1));
        assert_eq!(state.unlisted().get(&0), Some(&(2..=3)));
        state.note_listed(Subaddress::new(0, 3));
        state.note_listed(Subaddress::new(0, 0));
        state.note_listed(Subaddress::new(5, 0));
        assert!(state.unlisted().is_empty(), "a row that was there once counts");

        let mut later = ScanState::new(PUBLIC_SPEND, 100, (4, 4));
        later.record_output(paid_to(0, 4));
        state.replace_scan(later);
        assert_eq!(state.unlisted(), BTreeMap::from([(0, 4..=4)]), "a stored scan forgets no row");
        state.mark_spent(&five, [7; 32], 200);
    }

    #[test]
    fn a_lower_birthday_restarts_the_scan_and_a_higher_one_keeps_it() {
        let mut state = state();
        state.advance_to(5_000);
        state.set_restore_height(1_000);
        assert_eq!(state.restore_height(), 1_000);
        assert_eq!(state.next_height(), 5_000, "a higher birthday loses nothing");

        state.set_restore_height(50);
        assert_eq!(state.next_height(), 50, "a lower birthday uncovers a gap, so rescan");

        state.set_restore_height(2_000);
        assert_eq!(state.next_height(), 2_000, "the frontier skips what the birthday excludes");
    }

    #[test]
    fn the_chain_check_finds_the_exact_fork_height() {
        let mut state = state();
        for height in 100..110 {
            state.note_block(BlockRef { height: height.into(), hash: [height; 32] });
        }
        let same = BlockLink { height: 105, hash: [105; 32], previous: [104; 32] };
        assert!(!state.has_forked_from(&[same]));

        let changed = BlockLink { height: 105, hash: [0xee; 32], previous: [104; 32] };
        assert!(state.has_forked_from(&[same, changed]));

        let orphaned = BlockLink { height: 110, hash: [110; 32], previous: [0xee; 32] };
        assert!(state.has_forked_from(&[orphaned]), "a different parent forks below");

        let unknown = BlockLink { height: 400, hash: [1; 32], previous: [2; 32] };
        assert!(!state.has_forked_from(&[unknown]), "nothing to compare against");

        let branch = |fork: u8| -> Vec<[u8; 32]> {
            (98..112).map(|height| [if height < fork { height } else { 0xee }; 32]).collect()
        };
        let replaced = |height| Some(BlockRef { height, hash: [0xee; 32] });
        assert_eq!(state.first_replaced(98, &branch(107)), replaced(107));
        assert_eq!(state.first_replaced(98, &branch(98)), replaced(100), "the oldest remembered");
        assert_eq!(state.first_replaced(98, &branch(110)), None);
    }

    #[test]
    fn a_fork_at_the_oldest_block_remembered_has_nothing_under_it() {
        let mut state = state();
        assert!(!state.has_block_below(105), "nothing is remembered yet");
        for height in 100..110 {
            state.note_block(BlockRef { height, hash: [1; 32] });
        }
        assert!(state.has_block_below(101));
        assert!(!state.has_block_below(100), "the oldest block has nothing remembered under it");
    }

    #[test]
    fn the_recent_window_is_bounded_and_replaces_a_reorganized_height() {
        let mut state = state();
        for height in 0..2 * REORG_WINDOW {
            state.note_block(BlockRef { height, hash: [1; 32] });
        }
        assert_eq!(state.recent_blocks().count() as u64, REORG_WINDOW);

        state.note_block(BlockRef { height: 200, hash: [9; 32] });
        assert_eq!(state.hash_at(200), Some([9; 32]));
        assert_eq!(state.hash_at(201), None, "everything above it went");
    }

    #[test]
    fn a_debug_line_carries_no_key_offset_key_image_or_signed_byte() {
        let outputs = recorded_outputs();
        assert!(!outputs.is_empty(), "the fixture pays its account");
        let mut secrets = Vec::new();
        let mut key_images = Vec::new();
        for owned in &outputs {
            let key_image = owned.key_image();
            let key_offset = <[u8; 32]>::from(owned.output().key_offset());
            secrets.extend([
                hex::encode(key_image),
                format!("{key_image:?}"),
                hex::encode(key_offset),
                format!("{key_offset:?}"),
            ]);
            key_images.push(key_image);
        }
        let raw = vec![0xabu8; 64];
        secrets.push(format!("{raw:?}"));

        let mut state = state();
        for owned in outputs {
            assert_eq!(state.record_output(owned), Recorded::Fresh);
        }
        let mut send = in_flight([0xcd; 32], key_images);
        send.raw = raw;
        state.sends_mut().track(send);

        let rendered = format!("{state:?} {:?}", state.outputs());
        for secret in &secrets {
            assert!(!rendered.contains(secret.as_str()), "{rendered}");
        }
        assert!(!rendered.contains("171, 171"), "{rendered}");
        assert!(rendered.contains(&hex::encode([0xcd; 32])), "a send is named by its txid");
    }
}
