use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use bitcoin::hashes::Hash as _;
use bitcoin::{BlockHash, OutPoint, Txid};
use jelly_core::{Amount, TxDirection, confirmations};
use jelly_electrum::HistoryEntry;

use crate::pass::CONFIRMATION_WATCH_DEPTH;
use crate::script::SpendableScript;
use crate::utxo::{Origin, Utxo, to_u64};

/// Any version but these decodes as unreadable state, not as a missing cursor.
const CURSOR_VERSION: u32 = 8;

/// Kept a hash of the history, and not for how long a transaction went unlisted.
const DIGEST_VERSION: u32 = 7;

/// Didn't say which transactions the wallet's addresses share, so each of those is read again.
const UNSHARED_VERSION: u32 = 6;

/// How often a pass reads a mined transaction whose witness fails the check. Another server can have
/// the right one, but an odd one that nodes no longer relay never passes.
pub(crate) const MAX_READS: u8 = 3;

const DIGEST_BYTES: usize = 32;

const COIN_BYTES: usize = 1 + 32 + 4 + 8 + 4;
const PENDING_BYTES: usize = 32 + 1 + 4;
const FEE_BYTES: usize = 8;
const HEIGHT_BYTES: usize = 4;
const OUTPOINT_BYTES: usize = 32 + 4;

const WHOLE: u8 = 0;
const MISSTATED: u8 = 1;
const PARTIAL: u8 = 2;

/// What versions 6 and 7 write for a history that is whole, before its digest. They leave the
/// digest out when a coin was misstated, and also when the history is empty.
const DIGESTED: u8 = 1;

const CONFIRMED: u8 = 0b001;
const COINBASE: u8 = 0b010;
const PEGOUT: u8 = 0b100;
const OWN: u8 = 0b1000;
const TOKENS: u8 = 0b1_0000;

const INCOMING: u8 = 0;
const OUTGOING: u8 = 1;
const SELF_TRANSFER: u8 = 2;
const DIRECTION: u8 = 0b11;
const HAS_FEE: u8 = 0b100;
const MINED: u8 = 0b1000;
const UNLISTED: u8 = 0b1_0000;
const HAS_BLOCK: u8 = 0b10_0000;
const CHECKED: u8 = 0b100_0000;
const GIVEN_UP: u8 = 0b1000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorUtxo {
    pub(crate) outpoint: OutPoint,
    pub(crate) value: Amount,
    pub(crate) height: Option<u32>,
    pub(crate) origin: Origin,
    pub(crate) has_tokens: bool,
}

/// Can also be a mined transaction that a reorganization could still take back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorPending {
    pub(crate) txid: Txid,
    pub(crate) direction: TxDirection,
    pub(crate) spends: Vec<OutPoint>,
    /// The whole transaction's, whoever paid it.
    pub(crate) fee: Option<Amount>,
    pub(crate) height: Option<u32>,
    /// The one that showed it at `height`. A reorganization can leave it at that height in another.
    pub(crate) block: Option<BlockHash>,
    /// `None` while a history of the wallet lists it.
    pub(crate) unlisted: Option<Unlisted>,
    /// A pass found that the wallet signed for each of its coins this spends. Versions 6 and 7
    /// never looked, and no version can on Bitcoin Cash.
    pub(crate) is_checked: bool,
    /// Never checked, and no server had it any more once a pass asked. A forged one looks the same,
    /// so it neither holds a coin nor counts in a bump, but a real one can still end as replaced.
    pub(crate) is_given_up: bool,
}

impl CursorPending {
    /// Whether no server lists it yet, and none has failed to for long.
    pub(crate) fn is_new(&self) -> bool {
        self.unlisted.is_some_and(|unlisted| unlisted.blocks < CONFIRMATION_WATCH_DEPTH)
    }

    /// Only for one from the wallet's `Unsettled`. An address that gets the change of a send sees a
    /// payment come in.
    pub(crate) fn is_from_strangers(&self) -> bool {
        self.direction == TxDirection::Incoming
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unlisted {
    /// Leaves out those that passed while every server refused the address.
    pub(crate) blocks: u32,
    /// The highest tip counted so far, since two servers can be a block apart.
    pub(crate) tip_height: u32,
}

impl Unlisted {
    /// After another pass that didn't list the transaction.
    pub(crate) fn after(known: Option<Self>, tip_height: u32, is_refused: bool) -> Option<Self> {
        let Some(known) = known else {
            return (!is_refused).then_some(Self { blocks: 0, tip_height });
        };
        let passed = if is_refused { 0 } else { tip_height.saturating_sub(known.tip_height) };
        Some(Self {
            blocks: known.blocks.saturating_add(passed),
            tip_height: known.tip_height.max(tip_height),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coverage {
    Whole,
    /// All of the history, but a server misstated a coin, so another has to list them again.
    Misstated,
    /// Every coin but only part of the history.
    Partial,
}

/// On disk, little-endian throughout:
///
/// ```text
/// version   u32
/// coverage  u8            0: whole, 1: whole but for a misstated coin, 2: partial
/// count     u32
/// coins     count * { flags u8, txid [u8; 32], vout u32, value u64, height u32 }
/// count     u32
/// history   count * { txid [u8; 32], height u32 }
/// count     u32
/// pending   count * { txid [u8; 32], flags u8, fee u64 if flagged, height u32 if flagged,
///                     unlisted { blocks u32, highest tip u32 } if flagged,
///                     block hash [u8; 32] if flagged, count u32,
///                     spends count * { txid [u8; 32], vout u32 } }
/// count     u32
/// shared    count * { txid [u8; 32], address id i64 }
/// count     u32
/// reads     count * { txid [u8; 32], left u8 }
/// ```
///
/// Coin flag bits are 0 for confirmed, 1 for coinbase, 2 for peg-out, 3 for the wallet's
/// own transaction, and 4 for tokens. A history height of zero means the mempool, since
/// no wallet's history holds the genesis block. The low two pending flag bits are the
/// direction, 0 for incoming, 1 for outgoing, and 2 for a self-transfer. Bit 2 is for a fee, bit 3
/// for a height, bit 4 for how long it is unlisted, bit 5 for its block, bit 6 for a checked
/// signature, and bit 7 for one that was given up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncCursor {
    coverage: Coverage,
    coins: Vec<CursorUtxo>,
    seen: BTreeMap<Txid, Option<u32>>,
    pending: Vec<CursorPending>,
    /// The wallet's other addresses in each seen transaction when it was read. They decide what
    /// this address's record says it moved and paid.
    shared: BTreeSet<(Txid, i64)>,
    /// How many more passes read a mined transaction although it is listed as before. All of
    /// [`MAX_READS`] when an older version stored it unchecked or another block has it now, and
    /// fewer once its signature failed the check.
    reads_left: BTreeMap<Txid, u8>,
}

impl SyncCursor {
    pub(crate) fn new(
        coins: &[Utxo],
        history: &[HistoryEntry],
        pending: Vec<CursorPending>,
    ) -> Self {
        Self {
            coverage: Coverage::Whole,
            coins: coins
                .iter()
                .map(|coin| CursorUtxo {
                    outpoint: coin.outpoint(),
                    value: coin.value(),
                    height: coin.height(),
                    origin: coin.origin(),
                    has_tokens: coin.has_tokens(),
                })
                .collect(),
            seen: history.iter().map(|item| (item.txid, item.height)).collect(),
            pending,
            shared: BTreeSet::new(),
            reads_left: BTreeMap::new(),
        }
    }

    pub(crate) fn share(&mut self, shared: &BTreeSet<(Txid, i64)>) {
        self.shared =
            shared.iter().filter(|(txid, _)| self.seen.contains_key(txid)).copied().collect();
    }

    /// The seen transactions of `history` whose other addresses are no longer the ones in
    /// `shared`.
    pub(crate) fn reshared(
        &self,
        history: &[HistoryEntry],
        shared: &BTreeSet<(Txid, i64)>,
    ) -> BTreeSet<Txid> {
        let changed: BTreeSet<Txid> =
            self.shared.symmetric_difference(shared).map(|(txid, _)| *txid).collect();
        history
            .iter()
            .map(|item| item.txid)
            .filter(|txid| changed.contains(txid) && self.seen.contains_key(txid))
            .collect()
    }

    /// Leaves `txids` for the next round to read again.
    pub(crate) fn forget(&mut self, txids: &BTreeSet<Txid>) {
        self.coverage = Coverage::Partial;
        self.coins.retain(|coin| !txids.contains(&coin.outpoint.txid));
        self.seen.retain(|txid, _| !txids.contains(txid));
        self.settle(txids);
    }

    /// Forgets what transactions the wallet never signed left here. One with a height keeps its
    /// coins.
    pub(crate) fn disown(&mut self, unsigned: &BTreeMap<Txid, Option<u32>>) {
        self.pending.retain(|tx| !unsigned.contains_key(&tx.txid));
        let count = self.coins.len();
        self.coins.retain(|coin| unsigned.get(&coin.outpoint.txid) != Some(&None));
        if self.coins.len() < count && self.coverage == Coverage::Whole {
            self.coverage = Coverage::Misstated;
        }
    }

    pub(crate) fn settle(&mut self, txids: &BTreeSet<Txid>) {
        self.pending.retain(|tx| !txids.contains(&tx.txid));
    }

    /// `history` leaves out some of what the server listed.
    pub(crate) fn partial(
        coins: &[Utxo],
        history: &[HistoryEntry],
        pending: Vec<CursorPending>,
    ) -> Self {
        Self { coverage: Coverage::Partial, ..Self::new(coins, history, pending) }
    }

    /// `coins` leaves out one the server listed.
    pub(crate) fn misstated(
        coins: &[Utxo],
        history: &[HistoryEntry],
        pending: Vec<CursorPending>,
    ) -> Self {
        Self { coverage: Coverage::Misstated, ..Self::new(coins, history, pending) }
    }

    pub(crate) fn is_partial(&self) -> bool {
        self.coverage == Coverage::Partial
    }

    /// Whether the last history had `item` just so.
    pub(crate) fn has_listed(&self, item: &HistoryEntry) -> bool {
        self.seen.get(&item.txid) == Some(&item.height)
    }

    /// Whether no pass has to read `item` any more.
    pub(crate) fn is_seen(&self, item: &HistoryEntry) -> bool {
        self.has_listed(item) && self.reads_left(&item.txid).is_none_or(|left| left == 0)
    }

    pub(crate) fn recheck(&mut self, txids: &BTreeSet<Txid>) {
        for txid in txids.iter().filter(|txid| self.seen.contains_key(*txid)) {
            self.reads_left.entry(*txid).or_insert(MAX_READS);
        }
    }

    pub(crate) fn reads_left(&self, txid: &Txid) -> Option<u8> {
        self.reads_left.get(txid).copied()
    }

    pub(crate) fn read_again(&mut self, reads_left: BTreeMap<Txid, u8>) {
        self.reads_left = reads_left;
    }

    /// Notes which pending transactions no history of the wallet lists, as `heights` has them all.
    pub(crate) fn note_listed(
        &mut self,
        heights: &HashMap<Txid, Option<u32>>,
        tip_height: u32,
        is_refused: bool,
    ) {
        for tx in &mut self.pending {
            let is_listed = heights.contains_key(&tx.txid);
            tx.is_given_up &= !is_listed;
            tx.unlisted =
                if is_listed { None } else { Unlisted::after(tx.unlisted, tip_height, is_refused) };
        }
    }

    pub(crate) fn mined(&self) -> impl Iterator<Item = (Txid, u32)> {
        self.seen.iter().filter_map(|(txid, height)| Some((*txid, (*height)?)))
    }

    /// The settled transactions that `history` doesn't call mined. One that nobody signed was never
    /// settled.
    pub(crate) fn unsettled_by(&self, history: &[HistoryEntry], tip_height: u32) -> BTreeSet<Txid> {
        let mined: HashSet<Txid> =
            history.iter().filter(|item| item.height.is_some()).map(|item| item.txid).collect();
        self.mined()
            .filter(|(txid, height)| {
                confirmations(Some(u64::from(*height)), u64::from(tip_height))
                    >= CONFIRMATION_WATCH_DEPTH
                    && !mined.contains(txid)
                    && self.reads_left(txid).is_none_or(|left| left == MAX_READS)
            })
            .map(|(txid, _)| txid)
            .collect()
    }

    /// Every transaction that this remembers, or that it knows a coin of.
    pub(crate) fn txids(&self) -> impl Iterator<Item = Txid> {
        let spent = self.pending.iter().flat_map(|tx| &tx.spends).map(|outpoint| outpoint.txid);
        let held = self.coins.iter().map(|coin| coin.outpoint.txid);
        self.seen.keys().copied().chain(spent).chain(held)
    }

    pub(crate) fn history(&self) -> Vec<HistoryEntry> {
        self.seen
            .iter()
            .map(|(txid, height)| HistoryEntry { txid: *txid, height: *height })
            .collect()
    }

    pub(crate) fn coins(&self) -> &[CursorUtxo] {
        &self.coins
    }

    pub(crate) fn pending(&self) -> &[CursorPending] {
        &self.pending
    }

    /// Leaves out one that is mined so deep that a pass has dropped it.
    pub(crate) fn remember(&mut self, tx: CursorPending) {
        if let Some(known) = self.pending.iter_mut().find(|known| known.txid == tx.txid) {
            known.is_checked |= tx.is_checked;
            known.is_given_up &= !tx.is_checked;
        } else if self.seen.get(&tx.txid).copied().flatten().is_none() {
            self.pending.push(tx);
        }
    }

    pub(crate) fn trust(&mut self, checked: &BTreeSet<Txid>) {
        for tx in &mut self.pending {
            tx.is_checked |= checked.contains(&tx.txid);
        }
    }

    pub(crate) fn give_up(&mut self, given_up: &BTreeSet<Txid>) {
        for tx in &mut self.pending {
            tx.is_given_up |= given_up.contains(&tx.txid);
        }
    }

    /// Whether every server that lists `history` agrees with all that is stored here. No digest of
    /// the protocol's helps, since servers order the entries within a block differently.
    pub(crate) fn matches(&self, history: &[HistoryEntry]) -> bool {
        self.coverage == Coverage::Whole
            && self.seen.len() == history.len()
            && history.iter().all(|item| self.is_seen(item))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn balance(&self) -> Amount {
        crate::utxo::sum(self.coins.iter().map(|coin| coin.value))
    }

    pub(crate) fn restore(&self, script: &SpendableScript) -> Vec<Utxo> {
        self.coins
            .iter()
            .map(|coin| {
                Utxo::new(coin.outpoint, coin.value, script.clone(), coin.height, coin.origin)
                    .holding_tokens(coin.has_tokens)
            })
            .collect()
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let count = |entries: usize| {
            u32::try_from(entries).expect("a cursor list holds under 2^32 entries")
        };
        let mut encoded = Vec::new();
        encoded.extend_from_slice(&CURSOR_VERSION.to_le_bytes());
        encoded.push(match self.coverage {
            Coverage::Whole => WHOLE,
            Coverage::Misstated => MISSTATED,
            Coverage::Partial => PARTIAL,
        });
        encoded.extend_from_slice(&count(self.coins.len()).to_le_bytes());
        for coin in &self.coins {
            let origin = match coin.origin {
                Origin::Ordinary => 0,
                Origin::Coinbase => COINBASE,
                Origin::Pegout => PEGOUT,
                Origin::Own => OWN,
            };
            let confirmed_bit = if coin.height.is_some() { CONFIRMED } else { 0 };
            let tokens_bit = if coin.has_tokens { TOKENS } else { 0 };
            encoded.push(origin | confirmed_bit | tokens_bit);
            encoded.extend_from_slice(&coin.outpoint.txid.to_byte_array());
            encoded.extend_from_slice(&coin.outpoint.vout.to_le_bytes());
            let value = to_u64(coin.value).expect("a coin holds one output's value");
            encoded.extend_from_slice(&value.to_le_bytes());
            encoded.extend_from_slice(&coin.height.unwrap_or(0).to_le_bytes());
        }
        encoded.extend_from_slice(&count(self.seen.len()).to_le_bytes());
        for (txid, height) in &self.seen {
            encoded.extend_from_slice(&txid.to_byte_array());
            encoded.extend_from_slice(&height.unwrap_or(0).to_le_bytes());
        }
        encoded.extend_from_slice(&count(self.pending.len()).to_le_bytes());
        for tx in &self.pending {
            encoded.extend_from_slice(&tx.txid.to_byte_array());
            let direction = match tx.direction {
                TxDirection::Incoming => INCOMING,
                TxDirection::Outgoing => OUTGOING,
                TxDirection::SelfTransfer => SELF_TRANSFER,
            };
            // Only a transaction no node would take pays a fee this large.
            let fee = tx.fee.and_then(|fee| to_u64(fee).ok());
            let fee_bit = if fee.is_some() { HAS_FEE } else { 0 };
            let mined_bit = if tx.height.is_some() { MINED } else { 0 };
            let unlisted_bit = if tx.unlisted.is_some() { UNLISTED } else { 0 };
            let block_bit = if tx.block.is_some() { HAS_BLOCK } else { 0 };
            let checked_bit = if tx.is_checked { CHECKED } else { 0 };
            let given_up_bit = if tx.is_given_up { GIVEN_UP } else { 0 };
            encoded.push(
                direction
                    | fee_bit
                    | mined_bit
                    | unlisted_bit
                    | block_bit
                    | checked_bit
                    | given_up_bit,
            );
            if let Some(fee) = fee {
                encoded.extend_from_slice(&fee.to_le_bytes());
            }
            if let Some(height) = tx.height {
                encoded.extend_from_slice(&height.to_le_bytes());
            }
            if let Some(Unlisted { blocks, tip_height }) = tx.unlisted {
                encoded.extend_from_slice(&blocks.to_le_bytes());
                encoded.extend_from_slice(&tip_height.to_le_bytes());
            }
            if let Some(block) = tx.block {
                encoded.extend_from_slice(&block.to_byte_array());
            }
            encoded.extend_from_slice(&count(tx.spends.len()).to_le_bytes());
            for outpoint in &tx.spends {
                encoded.extend_from_slice(&outpoint.txid.to_byte_array());
                encoded.extend_from_slice(&outpoint.vout.to_le_bytes());
            }
        }
        encoded.extend_from_slice(&count(self.shared.len()).to_le_bytes());
        for (txid, address_id) in &self.shared {
            encoded.extend_from_slice(&txid.to_byte_array());
            encoded.extend_from_slice(&address_id.to_le_bytes());
        }
        encoded.extend_from_slice(&count(self.reads_left.len()).to_le_bytes());
        for (txid, left) in &self.reads_left {
            encoded.extend_from_slice(&txid.to_byte_array());
            encoded.push(*left);
        }
        encoded
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader { bytes };
        let version = u32::from_le_bytes(reader.take::<4>()?);
        let [flags] = reader.take::<1>()?;
        let coverage = match (version, flags) {
            (CURSOR_VERSION, WHOLE) => Coverage::Whole,
            (CURSOR_VERSION, MISSTATED) | (DIGEST_VERSION | UNSHARED_VERSION, 0) => {
                Coverage::Misstated
            }
            (DIGEST_VERSION | UNSHARED_VERSION, DIGESTED) => {
                reader.take::<DIGEST_BYTES>()?;
                Coverage::Whole
            }
            (CURSOR_VERSION | DIGEST_VERSION | UNSHARED_VERSION, PARTIAL) => Coverage::Partial,
            _ => return None,
        };
        let count = u32::from_le_bytes(reader.take::<4>()?) as usize;
        // Bounds the allocation by what the bytes could describe.
        if reader.remaining() < count.checked_mul(COIN_BYTES)? {
            return None;
        }
        let mut coins = Vec::with_capacity(count);
        for _ in 0..count {
            let [flags] = reader.take::<1>()?;
            let origin = match flags & !(CONFIRMED | TOKENS) {
                0 => Origin::Ordinary,
                COINBASE => Origin::Coinbase,
                PEGOUT => Origin::Pegout,
                OWN => Origin::Own,
                _ => return None,
            };
            let txid = Txid::from_byte_array(reader.take::<32>()?);
            let vout = u32::from_le_bytes(reader.take::<4>()?);
            let value = Amount::from(u64::from_le_bytes(reader.take::<8>()?));
            let height = u32::from_le_bytes(reader.take::<4>()?);
            coins.push(CursorUtxo {
                outpoint: OutPoint { txid, vout },
                value,
                height: (flags & CONFIRMED != 0).then_some(height),
                origin,
                has_tokens: flags & TOKENS != 0,
            });
        }
        let seen_count = u32::from_le_bytes(reader.take::<4>()?) as usize;
        let mut seen = BTreeMap::new();
        for _ in 0..seen_count {
            let txid = Txid::from_byte_array(reader.take::<32>()?);
            let height = u32::from_le_bytes(reader.take::<4>()?);
            if seen.insert(txid, (height != 0).then_some(height)).is_some() {
                return None;
            }
        }
        let pending_count = u32::from_le_bytes(reader.take::<4>()?) as usize;
        if reader.remaining() < pending_count.checked_mul(PENDING_BYTES)? {
            return None;
        }
        let mut pending = Vec::with_capacity(pending_count);
        for _ in 0..pending_count {
            let txid = Txid::from_byte_array(reader.take::<32>()?);
            let [flags] = reader.take::<1>()?;
            let direction = match flags & DIRECTION {
                INCOMING => TxDirection::Incoming,
                OUTGOING => TxDirection::Outgoing,
                SELF_TRANSFER => TxDirection::SelfTransfer,
                _ => return None,
            };
            let fee = if flags & HAS_FEE == 0 {
                None
            } else {
                Some(Amount::from(u64::from_le_bytes(reader.take::<FEE_BYTES>()?)))
            };
            let height = if flags & MINED == 0 {
                None
            } else {
                Some(u32::from_le_bytes(reader.take::<HEIGHT_BYTES>()?))
            };
            let unlisted = if flags & UNLISTED == 0 {
                None
            } else {
                Some(Unlisted {
                    blocks: u32::from_le_bytes(reader.take::<4>()?),
                    tip_height: u32::from_le_bytes(reader.take::<HEIGHT_BYTES>()?),
                })
            };
            let block = if flags & HAS_BLOCK == 0 {
                None
            } else {
                Some(BlockHash::from_byte_array(reader.take::<32>()?))
            };
            let spend_count = u32::from_le_bytes(reader.take::<4>()?) as usize;
            if reader.remaining() < spend_count.checked_mul(OUTPOINT_BYTES)? {
                return None;
            }
            let mut spends = Vec::with_capacity(spend_count);
            for _ in 0..spend_count {
                let txid = Txid::from_byte_array(reader.take::<32>()?);
                let vout = u32::from_le_bytes(reader.take::<4>()?);
                spends.push(OutPoint { txid, vout });
            }
            pending.push(CursorPending {
                txid,
                direction,
                spends,
                fee,
                height,
                block,
                unlisted,
                is_checked: flags & CHECKED != 0,
                is_given_up: flags & GIVEN_UP != 0,
            });
        }
        let mut shared = BTreeSet::new();
        if version != UNSHARED_VERSION {
            for _ in 0..u32::from_le_bytes(reader.take::<4>()?) {
                let txid = Txid::from_byte_array(reader.take::<32>()?);
                if !shared.insert((txid, i64::from_le_bytes(reader.take::<8>()?))) {
                    return None;
                }
            }
        }
        let mut reads_left = BTreeMap::new();
        if version == CURSOR_VERSION {
            for _ in 0..u32::from_le_bytes(reader.take::<4>()?) {
                let txid = Txid::from_byte_array(reader.take::<32>()?);
                let [left] = reader.take::<1>()?;
                if reads_left.insert(txid, left).is_some() {
                    return None;
                }
            }
        } else {
            let mined = pending.iter().filter(|tx| tx.height.is_some());
            reads_left.extend(mined.map(|tx| (tx.txid, MAX_READS)));
        }
        if reader.remaining() != 0 {
            return None;
        }
        Some(Self { coverage, coins, seen, pending, shared, reads_left })
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.bytes.split_first_chunk::<N>()?;
        self.bytes = rest;
        Some(*head)
    }

    const fn remaining(&self) -> usize {
        self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::ScriptKind;
    use serde_json::Value;

    use super::*;
    use crate::fixtures::{BITCOIN, LITECOIN, confirmed, incoming, unconfirmed};
    use crate::test_util::{TIP, fixture_txid, test_key, units};

    fn entry(seed: usize, height: Option<u32>) -> HistoryEntry {
        HistoryEntry { txid: fixture_txid(seed), height }
    }

    #[test]
    fn a_cursor_round_trips_and_an_unreadable_one_is_refused() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let coins = vec![
            confirmed(&ours, 3, 123_456),
            unconfirmed(&ours, 4, 7_890),
            incoming(&ours, 5, 1_000),
        ];
        let history = [entry(3, Some(TIP - 5)), entry(4, None)];
        let pending = vec![CursorPending {
            txid: fixture_txid(4),
            direction: TxDirection::SelfTransfer,
            spends: vec![
                OutPoint { txid: fixture_txid(3), vout: 0 },
                OutPoint { txid: fixture_txid(6), vout: 2 },
            ],
            fee: None,
            height: None,
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        }];
        let mut cursor = SyncCursor::new(&coins, &history, pending.clone());
        cursor.share(&BTreeSet::from([(fixture_txid(3), 8), (fixture_txid(9), 8)]));
        assert_eq!(cursor.shared, BTreeSet::from([(fixture_txid(3), 8)]), "only what it has seen");

        let bytes = cursor.encode();
        let back = SyncCursor::decode(&bytes).expect("it decodes");
        assert_eq!(back, cursor);
        assert_eq!(back.balance(), units(123_456 + 7_890 + 1_000));
        assert_eq!(back.restore(ours.script()), coins);
        assert_eq!(back.pending(), pending.as_slice());
        assert!(back.is_seen(&history[0]) && back.is_seen(&history[1]));
        assert!(!back.is_seen(&entry(3, Some(TIP - 4))), "seen, but at another height");
        assert!(!back.is_seen(&entry(4, Some(TIP - 5))), "seen only in the mempool");
        assert!(!back.is_seen(&entry(5, None)), "never seen");

        assert_eq!(bytes.len(), 4 + 1 + 4 + 3 * 49 + 4 + 2 * 36 + 4 + 37 + 2 * 36 + 4 + 40 + 4);

        assert!(SyncCursor::decode(b"").is_none());
        assert!(SyncCursor::decode(b"not a cursor").is_none());
        assert!(SyncCursor::decode(&bytes[..bytes.len() - 1]).is_none());
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(SyncCursor::decode(&trailing).is_none());
        let mut wrong_version = bytes;
        wrong_version[..4].copy_from_slice(&(CURSOR_VERSION + 1).to_le_bytes());
        assert!(SyncCursor::decode(&wrong_version).is_none());
    }

    /// Servers order the entries within a block, and those in the mempool, as they like.
    #[test]
    fn only_a_whole_cursor_matches_and_only_the_history_it_was_read_from() {
        let history = [entry(3, Some(TIP)), entry(4, Some(TIP)), entry(5, None)];
        let mut reversed = history;
        reversed.reverse();
        let whole = SyncCursor::new(&[], &history, Vec::new());
        assert!(whole.matches(&history) && whole.matches(&reversed));
        for other in [
            vec![history[0], history[1]],
            vec![history[0], history[1], entry(5, Some(TIP))],
            vec![history[0], history[1], entry(6, None)],
            [history.as_slice(), &[entry(6, None)]].concat(),
        ] {
            assert!(!whole.matches(&other), "{other:?}");
        }
        for build in [SyncCursor::partial, SyncCursor::misstated] {
            for read in [&history[..], &[]] {
                let cursor = build(&[], read, Vec::new());
                assert!(!cursor.matches(read), "{cursor:?}");
                assert_eq!(SyncCursor::decode(&cursor.encode()), Some(cursor));
            }
        }
    }

    #[test]
    fn a_pending_transaction_keeps_what_it_was_read_with() {
        let mut pending = Vec::new();
        for fee in [None, Some(units(0)), Some(units(700))] {
            for height in [None, Some(TIP)] {
                for unlisted in [None, Some(Unlisted { blocks: 3, tip_height: TIP })] {
                    let is_checked = pending.len() % 3 == 0;
                    let is_given_up = !is_checked && pending.len() % 2 == 0;
                    pending.push(CursorPending {
                        txid: fixture_txid(pending.len()),
                        direction: TxDirection::Outgoing,
                        spends: vec![OutPoint { txid: fixture_txid(9), vout: 0 }],
                        fee,
                        height,
                        block: height.map(|_| BlockHash::from_byte_array([7; 32])),
                        unlisted,
                        is_checked,
                        is_given_up,
                    });
                }
            }
        }
        let cursor = SyncCursor::new(&[], &[], pending);
        assert_eq!(SyncCursor::decode(&cursor.encode()), Some(cursor));
    }

    #[test]
    fn a_transaction_is_unlisted_for_the_blocks_in_which_somebody_could_look() {
        let pending = CursorPending {
            txid: fixture_txid(1),
            direction: TxDirection::Incoming,
            spends: Vec::new(),
            fee: None,
            height: None,
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        };
        let mut cursor = SyncCursor::new(&[], &[], vec![pending]);
        let listed = HashMap::from([(fixture_txid(1), None)]);
        let refused = [(false, true, 9, None)];
        let counted = [
            (false, false, 10, Some((0, 10))),
            (false, false, 12, Some((2, 12))),
            (false, false, 11, Some((2, 12))),
            (false, false, 12, Some((2, 12))),
            (false, true, 15, Some((2, 15))),
            (false, false, 16, Some((3, 16))),
            (true, false, 17, None),
            (false, false, 18, Some((0, 18))),
        ];
        for (is_listed, is_refused, tip_height, expected) in refused.into_iter().chain(counted) {
            let heights = if is_listed { listed.clone() } else { HashMap::new() };
            cursor.note_listed(&heights, tip_height, is_refused);
            let unlisted = cursor.pending()[0].unlisted;
            let read = unlisted.map(|unlisted| (unlisted.blocks, unlisted.tip_height));
            assert_eq!(read, expected, "{tip_height}");
        }
    }

    /// Written by v0.4.0's encoder.
    const UNSHARED_CURSOR: &str = "06000000010909090909090909090909090909090909090909090909090909090909090909010000\
         000903ab0000000000000000000000000000000000000000000000000000000000000100000040e2\
         010000000000fb340c000200000003ab000000000000000000000000000000000000000000000000\
         000000000000fb340c0004ab00000000000000000000000000000000000000000000000000000000\
         0000000000000100000004ab00000000000000000000000000000000000000000000000000000000\
         0000010100000006ab00000000000000000000000000000000000000000000000000000000000002\
         000000";

    #[test]
    fn a_cursor_from_before_the_shared_transactions_reads_each_of_them_again() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let coin = Utxo::new(
            OutPoint { txid: fixture_txid(3), vout: 1 },
            units(123_456),
            ours.script().clone(),
            Some(TIP - 5),
            Origin::Own,
        );
        let history = [entry(3, Some(TIP - 5)), entry(4, None)];
        let pending = CursorPending {
            txid: fixture_txid(4),
            direction: TxDirection::Outgoing,
            spends: vec![OutPoint { txid: fixture_txid(6), vout: 2 }],
            fee: None,
            height: None,
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        };
        let bytes = hex::decode(UNSHARED_CURSOR).unwrap();
        let back = SyncCursor::decode(&bytes).expect("the version before still reads");
        assert_eq!(back, SyncCursor::new(&[coin], &history, vec![pending]));
        let shared = BTreeSet::from([(fixture_txid(4), 8)]);
        assert_eq!(back.reshared(&history, &shared), BTreeSet::from([fixture_txid(4)]));
    }

    /// Written before one could be given up.
    const EARLIER_CURSOR: &str = "0800000000000000000200000003ab00000000000000000000000000000000000000000000000000\
         0000000000fb340c0004ab0000000000000000000000000000000000000000000000000000000000\
         00000000000200000004ab0000000000000000000000000000000000000000000000000000000000\
         0045bc020000000000000100000006ab000000000000000000000000000000000000000000000000\
         0000000000000200000005ab00000000000000000000000000000000000000000000000000000000\
         000015bc020000000000000700000000350c000100000006ab000000000000000000000000000000\
         000000000000000000000000000000020000000000000000000000";

    #[test]
    fn a_transaction_is_given_up_until_a_server_shows_it_or_the_wallet_sends_it() {
        let read = SyncCursor::decode(&hex::decode(EARLIER_CURSOR).unwrap()).unwrap();
        let flags = |cursor: &SyncCursor| -> Vec<(bool, bool)> {
            cursor.pending().iter().map(|tx| (tx.is_checked, tx.is_given_up)).collect()
        };
        assert_eq!(flags(&read), [(true, false), (false, false)]);
        let mut cursor = read.clone();
        cursor.give_up(&[5, 6].map(fixture_txid).into());
        let stored = SyncCursor::decode(&cursor.encode()).unwrap();
        assert_eq!(flags(&stored), [(true, false), (false, true)]);

        let mut listed = stored.clone();
        listed.note_listed(&HashMap::from([(fixture_txid(5), None)]), TIP, false);
        assert_eq!(flags(&listed)[1], (false, false));
        let mut unlisted = stored.clone();
        unlisted.note_listed(&HashMap::new(), TIP + 1, false);
        assert_eq!(flags(&unlisted)[1], (false, true));
        let mut sent = stored;
        let again = CursorPending { is_checked: true, ..read.pending()[1].clone() };
        sent.remember(again);
        assert_eq!(flags(&sent)[1], (true, false));
    }

    const RELEASED: &str = include_str!("../tests/vectors/released_cursors.json");

    fn released(version: &str, name: &str) -> SyncCursor {
        let file: Value = serde_json::from_str(RELEASED).unwrap();
        let rows = file[version].as_array().unwrap();
        let row = rows.iter().find(|row| row["name"] == name).unwrap();
        let bytes = hex::decode(row["cursor"].as_str().unwrap()).unwrap();
        SyncCursor::decode(&bytes).unwrap_or_else(|| panic!("{version} {name}"))
    }

    #[test]
    fn a_cursor_a_released_version_wrote_says_what_it_said_there() {
        for version in ["0.4.0", "0.5.0"] {
            // Only 0.5.0 noted a misstated coin, and that a mined transaction can be taken back.
            let has_to_read =
                |name| version == "0.5.0" && ["misstated", "forged_mined"].contains(&name);
            for (name, coins, heights) in [
                ("settled", vec![(500_000, Some(799_900))], vec![Some(799_900)]),
                ("misstated", vec![], vec![Some(799_900)]),
                ("incoming", vec![(500_000, None)], vec![None]),
                ("send", vec![(399_000, None)], vec![None, Some(799_900)]),
                ("send_unlisted", vec![(500_000, Some(799_900))], vec![Some(799_900)]),
                ("forged_pending", vec![(390_000, None)], vec![None, None, Some(799_900)]),
                (
                    "forged_mined",
                    vec![(390_000, Some(799_998))],
                    vec![None, Some(799_900), Some(799_998)],
                ),
                ("shared", vec![(60_000, Some(799_900))], vec![Some(799_900)]),
            ] {
                let cursor = released(version, name);
                let held = cursor.coins().iter();
                let held: Vec<(u64, Option<u32>)> =
                    held.map(|coin| (to_u64(coin.value).unwrap(), coin.height)).collect();
                assert_eq!(held, coins, "{version} {name}");
                let history = cursor.history();
                let mut seen: Vec<Option<u32>> = history.iter().map(|item| item.height).collect();
                seen.sort_unstable();
                assert_eq!(seen, heights, "{version} {name}");
                assert_eq!(cursor.matches(&history), !has_to_read(name), "{version} {name}");
                assert_eq!(cursor.shared.is_empty(), version == "0.4.0" || name != "shared");
                let mut pending = cursor.pending().iter();
                assert!(pending.all(|tx| tx.unlisted.is_none() && !tx.is_checked));
                assert_eq!(SyncCursor::decode(&cursor.encode()), Some(cursor), "{name}");
            }
        }
    }

    #[test]
    fn a_mined_transaction_is_read_again_as_often_as_the_cursor_says() {
        let history = [entry(3, Some(TIP)), entry(4, Some(TIP)), entry(5, Some(TIP))];
        let mut cursor = SyncCursor::new(&[], &history, Vec::new());
        cursor.read_again(BTreeMap::from([(fixture_txid(3), 1), (fixture_txid(4), 0)]));
        cursor.recheck(&[3, 5, 6].map(fixture_txid).into());
        let stored = SyncCursor::decode(&cursor.encode()).unwrap();
        assert_eq!(stored, cursor);
        assert_eq!(history.map(|item| stored.is_seen(&item)), [false, true, false]);
        assert!(history.iter().all(|item| stored.has_listed(item)) && !stored.matches(&history));
        let left = [3, 4, 5, 6].map(|seed| stored.reads_left(&fixture_txid(seed)));
        assert_eq!(left, [Some(1), Some(0), Some(MAX_READS), None]);
        let gone = stored.unsettled_by(&[], TIP + CONFIRMATION_WATCH_DEPTH);
        assert_eq!(gone, [fixture_txid(5)].into(), "the other two failed the check");
    }

    #[test]
    fn a_partial_cursor_of_an_older_version_is_still_partial() {
        let whole = SyncCursor::new(&[], &[entry(3, Some(TIP))], Vec::new()).encode();
        let mut older = whole[..whole.len() - 4].to_vec();
        older[..4].copy_from_slice(&DIGEST_VERSION.to_le_bytes());
        older[4] = PARTIAL;
        assert!(SyncCursor::decode(&older).expect("it reads").is_partial());
        older[4] = DIGESTED;
        assert!(SyncCursor::decode(&older).is_none(), "a digest has to follow");
        older[4] = 3;
        assert!(SyncCursor::decode(&older).is_none());
    }

    #[test]
    fn only_a_listed_transaction_whose_other_addresses_changed_is_read_again() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let mined = |seed| entry(seed, Some(TIP));
        let history = [3, 4, 5].map(mined);
        let coins = [confirmed(&ours, 3, 1_000), confirmed(&ours, 4, 2_000)];
        let pending = [4, 6].map(|seed| CursorPending {
            txid: fixture_txid(seed),
            direction: TxDirection::Outgoing,
            spends: Vec::new(),
            fee: None,
            height: None,
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        });
        let seen = [mined(3), mined(4), mined(6)];
        let mut cursor = SyncCursor::new(&coins, &seen, pending.to_vec());
        cursor.share(&BTreeSet::from([3, 4, 6].map(|seed| (fixture_txid(seed), 8))));
        // Transaction 6 left every history, and only its pending entry can tell it was replaced.
        let shared = BTreeSet::from([3, 4, 5].map(|seed| (fixture_txid(seed), 9)));
        let same = BTreeSet::from([(fixture_txid(3), 8), (fixture_txid(4), 8)]);
        assert!(cursor.reshared(&history, &same).is_empty());
        let changed = cursor.reshared(&history, &shared);
        assert_eq!(changed, BTreeSet::from([3, 4].map(fixture_txid)), "5 was never read");

        cursor.forget(&BTreeSet::from([fixture_txid(4)]));
        assert!(cursor.is_partial());
        assert!(cursor.is_seen(&mined(3)));
        assert!(!cursor.is_seen(&mined(4)));
        assert_eq!(cursor.balance(), units(1_000), "its coin is verified again");
        assert_eq!(cursor.pending(), &pending[1..]);
        assert_eq!(SyncCursor::decode(&cursor.encode()), Some(cursor));
    }

    #[test]
    fn a_maturing_coin_keeps_its_origin_through_the_cursor() {
        let ours = test_key(&LITECOIN, ScriptKind::P2wpkh, 1);
        let coins: Vec<Utxo> = [Origin::Coinbase, Origin::Pegout]
            .into_iter()
            .zip(0u32..)
            .map(|(origin, vout)| {
                Utxo::new(
                    OutPoint { txid: fixture_txid(5), vout },
                    units(190_000),
                    ours.script().clone(),
                    Some(TIP),
                    origin,
                )
            })
            .collect();
        let cursor = SyncCursor::new(&coins, &[], Vec::new());
        let back = SyncCursor::decode(&cursor.encode()).expect("it decodes");
        assert_eq!(back.restore(ours.script()), coins);
    }

    #[test]
    fn a_coin_count_larger_than_the_bytes_is_refused_before_anything_is_allocated() {
        let mut bytes = SyncCursor::new(&[], &[], Vec::new()).encode();
        bytes[4 + 1..4 + 1 + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(SyncCursor::decode(&bytes).is_none());
    }

    #[test]
    fn a_spend_count_larger_than_the_bytes_is_refused_before_anything_is_allocated() {
        let pending = vec![CursorPending {
            txid: fixture_txid(1),
            direction: TxDirection::Outgoing,
            spends: Vec::new(),
            fee: None,
            height: None,
            block: None,
            unlisted: None,
            is_checked: false,
            is_given_up: false,
        }];
        let mut bytes = SyncCursor::new(&[], &[], pending).encode();
        let spend_count = bytes.len() - 3 * 4;
        bytes[spend_count..spend_count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(SyncCursor::decode(&bytes).is_none());
    }

    #[test]
    fn an_empty_history_has_a_cursor_that_matches_it() {
        let cursor = SyncCursor::new(&[], &[], Vec::new());
        let bytes = cursor.encode();
        assert_eq!(bytes.len(), 4 + 1 + 4 + 4 + 4 + 4 + 4);
        assert_eq!(SyncCursor::decode(&bytes), Some(cursor.clone()));
        assert!(cursor.matches(&[]));
        assert_eq!(cursor.balance(), Amount::ZERO);
        assert!(cursor.coins().is_empty());
    }
}
