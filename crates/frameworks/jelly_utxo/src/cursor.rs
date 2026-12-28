use std::collections::{BTreeMap, BTreeSet, HashSet};

use bitcoin::hashes::Hash as _;
use bitcoin::{OutPoint, Txid};
use jelly_core::{Amount, TxDirection, confirmations};
use jelly_electrum::{HistoryDigest, HistoryEntry};

use crate::pass::CONFIRMATION_WATCH_DEPTH;
use crate::script::SpendableScript;
use crate::utxo::{Origin, Utxo, to_u64};

/// Any version but these two decodes as unreadable state, not as a missing cursor.
const CURSOR_VERSION: u32 = 7;

/// Didn't say which transactions the wallet's addresses share, so each of those is read again.
const UNSHARED_VERSION: u32 = 6;

const COIN_BYTES: usize = 1 + 32 + 4 + 8 + 4;
const PENDING_BYTES: usize = 32 + 1 + 4;
const FEE_BYTES: usize = 8;
const HEIGHT_BYTES: usize = 4;
const OUTPOINT_BYTES: usize = 32 + 4;

const PARTIAL: u8 = 2;

const CONFIRMED: u8 = 0b001;
const COINBASE: u8 = 0b010;
const PEGOUT: u8 = 0b100;
const OWN: u8 = 0b1000;
const TOKENS: u8 = 0b1_0000;

const INCOMING: u8 = 0;
const OUTGOING: u8 = 1;
const SELF_TRANSFER: u8 = 2;
const HAS_FEE: u8 = 0b100;
const MINED: u8 = 0b1000;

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
}

/// On disk, little-endian throughout:
///
/// ```text
/// version   u32
/// flags     u8            0: no digest, 1: a digest follows, 2: partial, without one
/// digest    [u8; 32]      present only when flags is 1
/// count     u32
/// coins     count * { flags u8, txid [u8; 32], vout u32, value u64, height u32 }
/// count     u32
/// history   count * { txid [u8; 32], height u32 }
/// count     u32
/// pending   count * { txid [u8; 32], flags u8, fee u64 if flagged, height u32 if flagged,
///                     count u32, spends count * { txid [u8; 32], vout u32 } }
/// count     u32
/// shared    count * { txid [u8; 32], address id i64 }
/// ```
///
/// Coin flag bits are 0 for confirmed, 1 for coinbase, 2 for peg-out, 3 for the wallet's
/// own transaction, and 4 for tokens. A history height of zero means the mempool, since
/// no wallet's history holds the genesis block. The low two pending flag bits are the
/// direction, 0 for incoming, 1 for outgoing, and 2 for a self-transfer. Bit 2 is for a fee and
/// bit 3 for a height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncCursor {
    /// Not the protocol's `status` hash, since servers order entries within a block
    /// differently and a failover would invalidate every cursor.
    digest: Option<HistoryDigest>,
    /// Holds every coin but only part of the history, so no history matches it.
    is_partial: bool,
    coins: Vec<CursorUtxo>,
    seen: BTreeMap<Txid, Option<u32>>,
    pending: Vec<CursorPending>,
    /// The wallet's other addresses in each seen transaction when it was read. They decide what
    /// this address's record says it moved and paid.
    shared: BTreeSet<(Txid, i64)>,
}

impl SyncCursor {
    pub(crate) fn new(
        digest: Option<HistoryDigest>,
        coins: &[Utxo],
        history: &[HistoryEntry],
        pending: Vec<CursorPending>,
    ) -> Self {
        Self {
            digest,
            is_partial: false,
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
        self.digest = None;
        self.is_partial = true;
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
        if self.coins.len() < count {
            self.digest = None;
        }
    }

    pub(crate) fn settle(&mut self, txids: &BTreeSet<Txid>) {
        self.pending.retain(|tx| !txids.contains(&tx.txid));
    }

    pub(crate) fn partial(
        coins: &[Utxo],
        history: &[HistoryEntry],
        pending: Vec<CursorPending>,
    ) -> Self {
        Self { is_partial: true, ..Self::new(None, coins, history, pending) }
    }

    pub(crate) const fn is_partial(&self) -> bool {
        self.is_partial
    }

    pub(crate) fn is_seen_at(&self, txid: Txid, height: u32) -> bool {
        self.seen.get(&txid) == Some(&Some(height))
    }

    pub(crate) fn mined(&self) -> impl Iterator<Item = (Txid, u32)> {
        self.seen.iter().filter_map(|(txid, height)| Some((*txid, (*height)?)))
    }

    /// The settled transactions that `history` doesn't call mined.
    pub(crate) fn unsettled_by(&self, history: &[HistoryEntry], tip_height: u32) -> BTreeSet<Txid> {
        let mined: HashSet<Txid> =
            history.iter().filter(|item| item.height.is_some()).map(|item| item.txid).collect();
        self.mined()
            .filter(|(txid, height)| {
                confirmations(Some(u64::from(*height)), u64::from(tip_height))
                    >= CONFIRMATION_WATCH_DEPTH
                    && !mined.contains(txid)
            })
            .map(|(txid, _)| txid)
            .collect()
    }

    pub(crate) fn history(&self) -> Vec<HistoryEntry> {
        self.seen
            .iter()
            .map(|(txid, height)| HistoryEntry { txid: *txid, height: *height })
            .collect()
    }

    #[cfg(test)]
    pub(crate) const fn digest(&self) -> Option<HistoryDigest> {
        self.digest
    }

    pub(crate) fn coins(&self) -> &[CursorUtxo] {
        &self.coins
    }

    pub(crate) fn pending(&self) -> &[CursorPending] {
        &self.pending
    }

    pub(crate) fn remember(&mut self, tx: &CursorPending) -> bool {
        if self.pending.iter().any(|known| known.txid == tx.txid) {
            return false;
        }
        self.pending.push(tx.clone());
        true
    }

    pub(crate) fn matches(&self, digest: Option<HistoryDigest>) -> bool {
        !self.is_partial && self.digest == digest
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
        encoded.push(if self.is_partial { PARTIAL } else { u8::from(self.digest.is_some()) });
        if let Some(digest) = self.digest {
            encoded.extend_from_slice(digest.as_bytes());
        }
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
            encoded.push(direction | fee_bit | mined_bit);
            if let Some(fee) = fee {
                encoded.extend_from_slice(&fee.to_le_bytes());
            }
            if let Some(height) = tx.height {
                encoded.extend_from_slice(&height.to_le_bytes());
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
        encoded
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader { bytes };
        let version = u32::from_le_bytes(reader.take::<4>()?);
        if !matches!(version, CURSOR_VERSION | UNSHARED_VERSION) {
            return None;
        }
        let [flags] = reader.take::<1>()?;
        let digest = match flags {
            0 | PARTIAL => None,
            1 => Some(HistoryDigest::from_bytes(reader.take::<{ HistoryDigest::LEN }>()?)),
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
            let direction = match flags & !(HAS_FEE | MINED) {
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
            pending.push(CursorPending { txid, direction, spends, fee, height });
        }
        let mut shared = BTreeSet::new();
        if version == CURSOR_VERSION {
            for _ in 0..u32::from_le_bytes(reader.take::<4>()?) {
                let txid = Txid::from_byte_array(reader.take::<32>()?);
                if !shared.insert((txid, i64::from_le_bytes(reader.take::<8>()?))) {
                    return None;
                }
            }
        }
        if reader.remaining() != 0 {
            return None;
        }
        Some(Self { digest, is_partial: flags == PARTIAL, coins, seen, pending, shared })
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
        let digest = HistoryDigest::from_bytes([9u8; 32]);
        let pending = vec![CursorPending {
            txid: fixture_txid(4),
            direction: TxDirection::SelfTransfer,
            spends: vec![
                OutPoint { txid: fixture_txid(3), vout: 0 },
                OutPoint { txid: fixture_txid(6), vout: 2 },
            ],
            fee: None,
            height: None,
        }];
        let mut cursor = SyncCursor::new(Some(digest), &coins, &history, pending.clone());
        cursor.share(&BTreeSet::from([(fixture_txid(3), 8), (fixture_txid(9), 8)]));
        assert_eq!(cursor.shared, BTreeSet::from([(fixture_txid(3), 8)]), "only what it has seen");

        let bytes = cursor.encode();
        let back = SyncCursor::decode(&bytes).expect("it decodes");
        assert_eq!(back, cursor);
        assert_eq!(back.digest(), Some(digest));
        assert_eq!(back.balance(), units(123_456 + 7_890 + 1_000));
        assert_eq!(back.restore(ours.script()), coins);
        assert_eq!(back.pending(), pending.as_slice());
        assert!(back.matches(Some(digest)));
        assert!(!back.matches(None));
        assert!(back.is_seen_at(fixture_txid(3), TIP - 5));
        assert!(!back.is_seen_at(fixture_txid(3), TIP - 4), "seen, but at another height");
        assert!(!back.is_seen_at(fixture_txid(4), TIP - 5), "seen only in the mempool");
        assert!(!back.is_seen_at(fixture_txid(5), TIP - 5), "never seen");

        assert_eq!(bytes.len(), 4 + 1 + 32 + 4 + 3 * 49 + 4 + 2 * 36 + 4 + 37 + 2 * 36 + 4 + 40);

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

    #[test]
    fn a_pending_transaction_keeps_the_fee_and_the_height_it_was_read_with() {
        let pending = [
            (None, None),
            (Some(units(700)), None),
            (None, Some(TIP)),
            (Some(units(0)), Some(TIP)),
        ]
        .into_iter()
        .zip(1..)
        .map(|((fee, height), seed)| CursorPending {
            txid: fixture_txid(seed),
            direction: TxDirection::Outgoing,
            spends: vec![OutPoint { txid: fixture_txid(9), vout: 0 }],
            fee,
            height,
        })
        .collect();
        let cursor = SyncCursor::new(None, &[], &[], pending);
        assert_eq!(SyncCursor::decode(&cursor.encode()), Some(cursor));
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
        };
        let digest = HistoryDigest::from_bytes([9u8; 32]);
        let bytes = hex::decode(UNSHARED_CURSOR).unwrap();
        let back = SyncCursor::decode(&bytes).expect("the version before still reads");
        assert_eq!(back, SyncCursor::new(Some(digest), &[coin], &history, vec![pending]));
        let shared = BTreeSet::from([(fixture_txid(4), 8)]);
        assert_eq!(back.reshared(&history, &shared), BTreeSet::from([fixture_txid(4)]));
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
        });
        let seen = [mined(3), mined(4), mined(6)];
        let mut cursor = SyncCursor::new(None, &coins, &seen, pending.to_vec());
        cursor.share(&BTreeSet::from([3, 4, 6].map(|seed| (fixture_txid(seed), 8))));
        // Transaction 6 left every history, and only its pending entry can tell it was replaced.
        let shared = BTreeSet::from([3, 4, 5].map(|seed| (fixture_txid(seed), 9)));
        let same = BTreeSet::from([(fixture_txid(3), 8), (fixture_txid(4), 8)]);
        assert!(cursor.reshared(&history, &same).is_empty());
        let changed = cursor.reshared(&history, &shared);
        assert_eq!(changed, BTreeSet::from([3, 4].map(fixture_txid)), "5 was never read");

        cursor.forget(&BTreeSet::from([fixture_txid(4)]));
        assert!(cursor.is_partial());
        assert!(cursor.is_seen_at(fixture_txid(3), TIP));
        assert!(!cursor.is_seen_at(fixture_txid(4), TIP));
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
        let cursor = SyncCursor::new(None, &coins, &[], Vec::new());
        let back = SyncCursor::decode(&cursor.encode()).expect("it decodes");
        assert_eq!(back.restore(ours.script()), coins);
    }

    #[test]
    fn a_coin_count_larger_than_the_bytes_is_refused_before_anything_is_allocated() {
        let mut bytes = SyncCursor::new(None, &[], &[], Vec::new()).encode();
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
        }];
        let mut bytes = SyncCursor::new(None, &[], &[], pending).encode();
        let spend_count = bytes.len() - 2 * 4;
        bytes[spend_count..spend_count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(SyncCursor::decode(&bytes).is_none());
    }

    #[test]
    fn an_empty_history_has_a_cursor_with_no_digest() {
        let cursor = SyncCursor::new(None, &[], &[], Vec::new());
        let bytes = cursor.encode();
        assert_eq!(bytes.len(), 4 + 1 + 4 + 4 + 4 + 4);
        assert_eq!(SyncCursor::decode(&bytes), Some(cursor.clone()));
        assert!(cursor.matches(None));
        assert_eq!(cursor.balance(), Amount::ZERO);
        assert!(cursor.coins().is_empty());
    }
}
