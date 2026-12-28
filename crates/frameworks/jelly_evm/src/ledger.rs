use std::collections::{BTreeMap, BTreeSet};

use alloy::primitives::{Address, B256, Bytes};
use jelly_core::AssetId;

use crate::error::EvmError;
use crate::fee::FeePair;
use crate::payload::{EvmPayload, Intent};
use crate::rpc::{Landing, Receipt};
use crate::sent_set::TakenNonce;
use crate::sign::Envelope;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Never stored, because a held slot means nothing after a restart.
    Held,
    Signed {
        envelope: Envelope,
        /// Times the bytes went out, or may have.
        attempts: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tracked {
    pub(crate) payload: EvmPayload,
    pub(crate) signed_unix_secs: Option<i64>,
    pub(crate) taken_nonce: Option<TakenNonce>,
    /// A height at which its nonce was still free.
    pub(crate) unmined_height: Option<u64>,
    pub(crate) state: State,
    /// Set once a record is emitted for the inclusion, and cleared when a reorg removes
    /// it, so the next inclusion is reported again.
    pub(crate) landing: Option<Landing>,
}

impl Tracked {
    pub(crate) const fn held(payload: EvmPayload) -> Self {
        Self {
            payload,
            signed_unix_secs: None,
            taken_nonce: None,
            unmined_height: None,
            state: State::Held,
            landing: None,
        }
    }

    pub(crate) fn signed(
        payload: EvmPayload,
        signed_unix_secs: Option<i64>,
        envelope: Envelope,
    ) -> Self {
        let state = State::Signed { envelope, attempts: 0 };
        Self { signed_unix_secs, state, ..Self::held(payload) }
    }

    pub(crate) const fn intent(&self) -> Intent {
        self.payload.intent()
    }

    pub(crate) const fn nonce(&self) -> u64 {
        self.payload.tx().nonce
    }

    pub(crate) const fn txid(&self) -> Option<B256> {
        match self.state {
            State::Held => None,
            State::Signed { ref envelope, .. } => Some(envelope.txid),
        }
    }

    pub(crate) const fn sent(&self) -> Option<&Envelope> {
        match self.state {
            State::Held | State::Signed { attempts: 0, .. } => None,
            State::Signed { ref envelope, .. } => Some(envelope),
        }
    }

    pub(crate) const fn is_sent(&self) -> bool {
        self.sent().is_some()
    }

    fn holds(&self, from: Address, nonce: u64) -> bool {
        self.intent().from == from && self.nonce() == nonce
    }

    /// Changes nothing. The caller records the result with [`Ledger::land`] only once
    /// the records this produced are delivered.
    pub(crate) fn observe<'r>(&self, receipt: Option<&'r Receipt>) -> Observation<'r> {
        let found = receipt.and_then(|receipt| Some((receipt, receipt.landing()?)));
        match (self.landing, found) {
            (None, None) => Observation::StillPending,
            // A reorg removed the inclusion. The transaction may still land, so the
            // slot stays held.
            (Some(_), None) => Observation::Unlanded,
            (None, Some((receipt, landing))) => {
                Observation::Landed { receipt, landing, should_report: true }
            }
            (Some(previous), Some((receipt, landing))) => {
                Observation::Landed { receipt, landing, should_report: !previous.is_same(landing) }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InFlight {
    pub(crate) txid: B256,
    pub(crate) from: Address,
}

/// What a node counts of a sender's transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) pending: u64,
    pub(crate) mined: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Outgoing {
    pub(crate) native_wei: u128,
    pub(crate) token_units: u128,
    pub(crate) sends: u128,
}

/// How the build at a nonce stands to the sender's other transactions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Position {
    /// The chain or this wallet already counts a transaction there.
    pub(crate) is_used: bool,
    /// The lowest unused nonce below it that no transaction of this wallet fills.
    pub(crate) gap: Option<u64>,
    /// The lowest one sent below it that the chain doesn't count yet, and its recipient.
    pub(crate) earlier: Option<(u64, Address)>,
    /// The lowest one sent above it.
    pub(crate) later: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct Restored {
    pub(crate) entries: Vec<Tracked>,
    pub(crate) settled: Vec<Settled>,
    pub(crate) settled_to: Vec<(Address, u64)>,
}

/// A sent slot stays held until a receipt or a definite refusal settles it, because a
/// transport failure proves nothing and a retry at a new nonce could pay twice.
#[derive(Debug)]
pub(crate) struct Ledger {
    entries: Vec<Tracked>,
    settled: Vec<Settled>,
    /// The nonce after each sender's highest settled one, which a node that trails the chain
    /// still counts as free. A restart lowers it to the judged nonce, which clears one a deep
    /// reorg made wrong.
    settled_to: BTreeMap<Address, u64>,
    /// Sends whose first attempt no endpoint has answered yet. One that is refused was never a
    /// payment.
    first_attempts: BTreeSet<B256>,
}

impl Ledger {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
            settled: Vec::new(),
            settled_to: BTreeMap::new(),
            first_attempts: BTreeSet::new(),
        }
    }

    pub(crate) const fn len(&self) -> usize {
        self.entries.len()
    }

    fn holds(&self, from: Address, nonce: u64) -> bool {
        self.entries.iter().any(|entry| entry.holds(from, nonce))
    }

    pub(crate) fn has_landed(&self, from: Address, nonce: u64) -> bool {
        let mut holders = self.entries.iter().filter(|entry| entry.holds(from, nonce));
        holders.any(|entry| entry.landing.is_some())
    }

    pub(crate) fn settled_to(&self, from: Address) -> u64 {
        self.settled_to.get(&from).copied().unwrap_or(0)
    }

    fn first_free(&self, from: Address, counted: u64) -> u64 {
        (self.settled_to(from).max(counted)..=u64::MAX)
            .find(|&nonce| !self.holds(from, nonce))
            .unwrap_or(u64::MAX)
    }

    /// Fills a hole below the sends it holds, whoever left it, because none of them is mined
    /// before that.
    pub(crate) fn next_nonce(&self, from: Address, counts: Counts) -> u64 {
        self.first_free(from, counts.pending.max(counts.mined))
    }

    pub(crate) fn position(&self, from: Address, nonce: u64, mined: u64) -> Position {
        let unused = self.settled_to(from).max(mined);
        let sent = || self.outbound(from, None).map(|(entry, _)| entry);
        Position {
            is_used: nonce < unused,
            gap: Some(self.first_free(from, mined)).filter(|gap| *gap < nonce),
            earlier: sent()
                .filter(|entry| (unused..nonce).contains(&entry.nonce()) && entry.landing.is_none())
                .min_by_key(|entry| entry.nonce())
                .map(|entry| (entry.nonce(), entry.intent().to)),
            later: sent().map(Tracked::nonce).filter(|later| *later > nonce).min(),
        }
    }

    /// The balance already reflects the sends below the mined count. Only one transaction can take
    /// a nonce, so each nonce counts for the dearest of its sends.
    ///
    /// A send above a hole the build at `nonce` leaves open can't be mined, and a node's pool
    /// leaves it out of what the sender spends.
    pub(crate) fn outgoing(
        &self,
        from: Address,
        asset: AssetId,
        counts: Counts,
        nonce: u64,
    ) -> Result<Outgoing, EvmError> {
        let mut hole = self.next_nonce(from, counts);
        if hole == nonce {
            hole = self.first_free(from, nonce.saturating_add(1));
        }
        let mut by_nonce: BTreeMap<u64, (u128, u128)> = BTreeMap::new();
        for (entry, _) in self.outbound(from, None) {
            if entry.nonce() < counts.mined || entry.nonce() == nonce || entry.nonce() > hole {
                continue;
            }
            let is_payment = entry.payload.calldata().is_none() && entry.intent().to != from;
            let token_units = match asset {
                AssetId::Token(_) if is_payment && entry.intent().asset == asset => {
                    entry.intent().amount.base_units()
                }
                AssetId::Native(_) | AssetId::Token(_) => 0,
            };
            let (dearest_wei, most_units) = by_nonce.entry(entry.nonce()).or_default();
            *dearest_wei = entry.payload.max_cost_wei()?.max(*dearest_wei);
            *most_units = token_units.max(*most_units);
        }
        Ok(by_nonce.into_values().fold(Outgoing::default(), |total, (native_wei, token_units)| {
            Outgoing {
                native_wei: total.native_wei.saturating_add(native_wei),
                token_units: total.token_units.saturating_add(token_units),
                sends: total.sends + 1,
            }
        }))
    }

    pub(crate) fn has_sent(&self) -> bool {
        self.entries.iter().any(Tracked::is_sent)
    }

    /// What the sends at and above the mined count will likely take of `asset`, to show it apart
    /// from the balance. A nonce counts for the dearest of its sends, as in [`Self::outgoing`].
    ///
    /// Without a base fee, a send counts for all that it may pay.
    pub(crate) fn expected(
        &self,
        from: Address,
        asset: AssetId,
        mined: u64,
        base_fee_wei_per_gas: Option<u128>,
    ) -> Result<u128, EvmError> {
        let mut by_nonce: BTreeMap<u64, u128> = BTreeMap::new();
        for (entry, _) in self.outbound(from, None).filter(|(entry, _)| entry.nonce() >= mined) {
            let intent = entry.intent();
            let moved = if intent.asset == asset && intent.to != from {
                intent.amount.base_units()
            } else {
                0
            };
            let taken = match asset {
                AssetId::Token(_) => moved,
                AssetId::Native(_) => {
                    let gas_limit = entry.payload.tx().gas_limit;
                    let fee = entry.payload.fee()?;
                    let fee_wei = match base_fee_wei_per_gas {
                        Some(base_fee) => fee.expected_cost_wei(gas_limit, base_fee)?,
                        None => fee.max_cost_wei(gas_limit)?,
                    };
                    fee_wei.saturating_add(moved)
                }
            };
            let dearest = by_nonce.entry(entry.nonce()).or_default();
            *dearest = taken.max(*dearest);
        }
        Ok(by_nonce.into_values().fold(0, u128::saturating_add))
    }

    pub(crate) fn replacement_floor(
        &self,
        from: Address,
        nonce: u64,
    ) -> Result<Option<FeePair>, EvmError> {
        let mut floor: Option<FeePair> = None;
        for entry in self.entries.iter().filter(|pending| pending.holds(from, nonce)) {
            let candidate = entry.payload.fee()?.replacement_floor()?;
            floor = Some(match floor {
                None => candidate,
                Some(current) => current.raised_to(candidate),
            });
        }
        Ok(floor)
    }

    pub(crate) fn hold(&mut self, entry: Tracked) {
        self.entries.push(entry);
    }

    /// Takes a fresh slot when the reservation expired, because a signed transaction is
    /// about to be sent and must be watched.
    pub(crate) fn record_signed(&mut self, signed: Tracked) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|entry| !entry.is_sent() && entry.payload == signed.payload)
        {
            *existing = signed;
            return;
        }
        self.hold(signed);
    }

    /// Whether the send is still tracked. One that isn't must not go out.
    pub(crate) fn mark_sent(&mut self, txid: B256) -> bool {
        let entry = self.entries.iter_mut().find(|entry| entry.txid() == Some(txid));
        let Some(State::Signed { attempts, .. }) = entry.map(|entry| &mut entry.state) else {
            return false;
        };
        *attempts = attempts.saturating_add(1);
        true
    }

    /// Whether this is the first one.
    pub(crate) fn begin_attempt(&mut self, txid: B256) -> bool {
        !self.was_sent(txid) && self.first_attempts.insert(txid)
    }

    pub(crate) fn end_first_attempt(&mut self, txid: B256) {
        self.first_attempts.remove(&txid);
    }

    pub(crate) fn is_in_first_attempt(&self, txid: B256) -> bool {
        self.first_attempts.contains(&txid)
    }

    /// `None` when a later send took the same nonce, because the user took this one back.
    pub(crate) fn resend(&mut self, txid: B256) -> Option<Bytes> {
        let index = self.entries.iter().position(|entry| entry.txid() == Some(txid))?;
        let (entry, later) = self.entries[index..].split_first()?;
        let raw = entry.sent()?.raw.clone();
        if later
            .iter()
            .any(|other| other.is_sent() && other.holds(entry.intent().from, entry.nonce()))
        {
            return None;
        }
        self.mark_sent(txid).then_some(raw)
    }

    pub(crate) fn release_held(&mut self, from: Address, nonce: u64) {
        self.entries.retain(|entry| entry.is_sent() || !entry.holds(from, nonce));
    }

    /// For an attempt that left the send in no mempool. It proves nothing about the others.
    pub(crate) fn release_only_attempt(&mut self, txid: B256) -> bool {
        let is_only_attempt = self
            .entry(txid)
            .is_some_and(|entry| matches!(entry.state, State::Signed { attempts: 1, .. }));
        is_only_attempt && self.release(txid)
    }

    pub(crate) fn release(&mut self, txid: B256) -> bool {
        let Some(index) = self.entries.iter().position(|entry| entry.txid() == Some(txid)) else {
            return false;
        };
        self.entries.remove(index);
        true
    }

    /// The nonce is spent with or without `receipt`.
    pub(crate) fn retire(&mut self, txid: B256, receipt: Option<Receipt>, committed: u64) {
        let Some((index, tracked)) =
            self.entries.iter().enumerate().find(|(_, entry)| entry.txid() == Some(txid))
        else {
            return;
        };
        let from = tracked.intent().from;
        let checkpoint = self
            .settled
            .iter()
            .filter(|entry| entry.tracked.intent().from == from)
            .map(|entry| entry.checkpoint)
            .fold(committed, u64::max)
            .saturating_add(1);
        let tracked = self.entries.remove(index);
        self.settle(Settled { tracked, txid, receipt, checkpoint });
    }

    fn settle(&mut self, entry: Settled) {
        let settled_to = self.settled_to.entry(entry.tracked.intent().from).or_default();
        *settled_to = entry.tracked.nonce().saturating_add(1).max(*settled_to);
        self.settled.push(entry);
    }

    pub(crate) fn settlements(&self) -> &[Settled] {
        &self.settled
    }

    /// A settlement with a receipt also waits until the stored native nonce is past it,
    /// because until then it still explains the balance.
    pub(crate) fn acknowledge(
        &mut self,
        from: Address,
        committed: u64,
        native_nonce: Option<u64>,
        is_income_stored: impl Fn(&Settled) -> bool,
    ) -> bool {
        let before = self.settled.len();
        self.settled.retain(|entry| {
            entry.tracked.intent().from != from
                || entry.checkpoint > committed
                || (entry.receipt.is_some()
                    && native_nonce.is_none_or(|nonce| nonce <= entry.tracked.nonce()))
                || !is_income_stored(entry)
        });
        self.settled.len() < before
    }

    pub(crate) fn retain_senders(&mut self, senders: &[Address]) {
        self.entries.retain(|entry| senders.contains(&entry.intent().from));
        self.settled.retain(|entry| senders.contains(&entry.tracked.intent().from));
        self.settled_to.retain(|sender, _| senders.contains(sender));
    }

    pub(crate) fn watching(&self) -> Vec<InFlight> {
        self.entries
            .iter()
            .filter_map(|entry| {
                entry
                    .sent()
                    .map(|envelope| InFlight { txid: envelope.txid, from: entry.intent().from })
            })
            .collect()
    }

    pub(crate) fn is_waiting_for_a_block(&self) -> bool {
        self.entries.iter().any(|entry| entry.is_sent() && entry.landing.is_none())
    }

    pub(crate) fn was_sent(&self, txid: B256) -> bool {
        self.entry(txid).is_some_and(Tracked::is_sent)
            || self.settled.iter().any(|entry| entry.txid == txid)
    }

    pub(crate) fn entry(&self, txid: B256) -> Option<&Tracked> {
        self.entries.iter().find(|entry| entry.txid() == Some(txid))
    }

    pub(crate) fn note_taken_nonce(&mut self, txid: B256, taken: Option<TakenNonce>) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.txid() == Some(txid)) {
            entry.taken_nonce = taken;
        }
    }

    pub(crate) fn land(&mut self, txid: B256, landing: Option<Landing>) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.txid() == Some(txid)) {
            entry.landing = landing;
        }
    }

    /// Returns the sender whose stored sends are now out of date, and whether the send was marked
    /// before.
    pub(crate) fn mark_unmined(
        &mut self,
        txid: B256,
        height: u64,
        step_blocks: u64,
    ) -> Option<(Address, bool)> {
        let entry = self.entries.iter_mut().find(|entry| entry.txid() == Some(txid))?;
        if entry.unmined_height.is_some_and(|known| known.abs_diff(height) < step_blocks) {
            return None;
        }
        let was_marked = entry.unmined_height.replace(height).is_some();
        Some((entry.intent().from, was_marked))
    }

    pub(crate) fn outbound(
        &self,
        from: Address,
        reserving: Option<B256>,
    ) -> impl Iterator<Item = (&Tracked, &Envelope)> {
        self.entries.iter().filter(move |entry| entry.intent().from == from).filter_map(
            move |entry| match entry.state {
                State::Signed { ref envelope, .. }
                    if entry.is_sent() || reserving == Some(envelope.txid) =>
                {
                    Some((entry, envelope))
                }
                State::Held | State::Signed { .. } => None,
            },
        )
    }

    pub(crate) fn restore(&mut self, Restored { entries, settled, settled_to }: Restored) {
        for entry in settled {
            if !self.settled.iter().any(|known| known.txid == entry.txid) {
                self.settle(entry);
            }
        }
        for (from, to) in settled_to {
            let known = self.settled_to.entry(from).or_default();
            *known = to.max(*known);
        }
        for entry in entries {
            if self.entries.iter().any(|known| known.txid() == entry.txid()) {
                continue;
            }
            self.entries.push(entry);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Observation<'r> {
    StillPending,
    Unlanded,
    Landed { receipt: &'r Receipt, landing: Landing, should_report: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settled {
    pub(crate) tracked: Tracked,
    pub(crate) txid: B256,
    pub(crate) receipt: Option<Receipt>,
    pub(crate) checkpoint: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{address, held, payload, payment, sent_ledger, signed, txid_of};

    fn receipt_at(landing: Landing) -> Receipt {
        Receipt { status: Some(1), ..Receipt::unstated(B256::ZERO, landing) }
    }

    fn observe_and_land<'r>(
        ledger: &mut Ledger,
        txid: B256,
        receipt: Option<&'r Receipt>,
    ) -> Observation<'r> {
        let observed = ledger.entry(txid).expect("a tracked send").observe(receipt);
        ledger.land(txid, receipt.and_then(Receipt::landing));
        observed
    }

    const fn at(count: u64) -> Counts {
        Counts { pending: count, mined: count }
    }

    /// The table of `MetaMask`'s nonce tracker.
    #[test]
    fn the_next_nonce_is_the_first_one_from_the_count_on_that_no_send_holds() {
        let owner = address(1);
        for (held_nonces, settled, count, next) in [
            (3..=31, 0, 3, 32),
            (6..=8, 0, 6, 9),
            (0..=1, 0, 5, 5),
            (0..=4, 0, 3, 5),
            (64..=73, 0, 64, 74),
            (5..=9, 0, 0, 0),
            (100..=100, 10, 50, 50),
            (12..=14, 12, 7, 15),
        ] {
            let mut ledger = Ledger::new();
            ledger.settled_to.insert(owner, settled);
            for nonce in held_nonces.clone() {
                ledger.hold(held(owner, nonce, 1_000));
            }
            assert_eq!(ledger.next_nonce(owner, at(count)), next, "{held_nonces:?} at {count}");
        }
        assert_eq!(Ledger::new().next_nonce(owner, at(0)), 0);
        let counts = Counts { pending: 7, mined: 9 };
        assert_eq!(Ledger::new().next_nonce(owner, counts), 9, "the two came from two nodes");
    }

    #[test]
    fn a_position_names_what_a_build_waits_for_and_what_waits_for_it() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        for (nonce, seed) in [(6, 1), (7, 2), (9, 3)] {
            ledger.record_signed(signed(owner, nonce, 1_000, seed));
            ledger.mark_sent(txid_of(seed));
        }
        let payee = address(9);
        for (nonce, mined, expected) in [
            (5, 5, Position { later: Some(6), ..Position::default() }),
            (
                8,
                5,
                Position {
                    is_used: false,
                    gap: Some(5),
                    earlier: Some((6, payee)),
                    later: Some(9),
                },
            ),
            (8, 6, Position { earlier: Some((6, payee)), later: Some(9), ..Position::default() }),
            (10, 6, Position { gap: Some(8), earlier: Some((6, payee)), ..Position::default() }),
            (10, 10, Position::default()),
            (0, 0, Position { later: Some(6), ..Position::default() }),
            (4, 5, Position { is_used: true, later: Some(6), ..Position::default() }),
        ] {
            assert_eq!(ledger.position(owner, nonce, mined), expected, "{nonce} at {mined}");
        }
    }

    #[test]
    fn the_next_nonce_is_the_first_slot_neither_the_node_nor_this_ledger_claims() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        assert_eq!(ledger.next_nonce(owner, at(5)), 5, "with nothing held the node decides");

        ledger.hold(held(owner, 5, 1_000));
        assert_eq!(ledger.next_nonce(owner, at(5)), 6, "a held slot the node cannot know about");
        ledger.hold(held(owner, 6, 1_000));
        assert_eq!(ledger.next_nonce(owner, at(5)), 7);

        assert_eq!(ledger.next_nonce(address(2), at(5)), 5, "another sender has its own slots");
        assert_eq!(ledger.next_nonce(owner, at(20)), 20, "a node that moved on wins");
    }

    #[test]
    fn a_slot_given_back_below_a_held_one_is_filled_first() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        for nonce in [5, 6, 7] {
            ledger.hold(held(owner, nonce, 1_000));
        }
        assert_eq!(ledger.next_nonce(owner, at(2)), 2, "nothing says that nonce 2 is used");

        ledger.release_held(owner, 6);
        assert_eq!(ledger.len(), 2);
        assert_eq!(ledger.next_nonce(owner, at(5)), 6, "the node's count stops below the gap");
        assert_eq!(ledger.next_nonce(owner, at(7)), 8, "a count past the gap says it was filled");
        ledger.hold(held(owner, 6, 1_000));
        assert_eq!(ledger.next_nonce(owner, at(5)), 8, "a filled gap is no gap");

        ledger.release_held(owner, 7);
        assert_eq!(ledger.len(), 2);
        assert_eq!(
            ledger.next_nonce(owner, at(5)),
            7,
            "a slot with nothing above it was never a gap"
        );
    }

    #[test]
    fn a_build_at_an_occupied_slot_has_to_outbid_everything_holding_it() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        assert_eq!(ledger.replacement_floor(owner, 5).expect("no floor"), None);

        ledger.hold(held(owner, 5, 1_000));
        ledger.hold(held(owner, 5, 2_000));
        let floor = ledger.replacement_floor(owner, 5).expect("a floor").expect("occupied");
        assert_eq!(floor.max_fee_per_gas(), 2_200, "the highest of the two, a tenth higher");
        assert_eq!(ledger.replacement_floor(owner, 6).expect("no floor"), None);
    }

    #[test]
    fn a_replacement_floor_takes_the_highest_cap_and_the_highest_tip_separately() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        for (cap, tip) in [(2_000, 10), (1_000, 500)] {
            let fee = FeePair::new(cap, tip).expect("a pair");
            ledger.hold(Tracked::held(payload(payment(owner, owner), 5, fee)));
        }

        let floor = ledger.replacement_floor(owner, 5).expect("a floor").expect("occupied");
        assert_eq!(floor.max_fee_per_gas(), 2_200);
        assert_eq!(floor.max_priority_fee_per_gas(), 550);
    }

    #[test]
    fn a_held_slot_is_released_by_a_discard_and_a_sent_one_never_is() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        ledger.hold(held(owner, 5, 1_000));
        ledger.release_held(owner, 5);
        assert_eq!(ledger.len(), 0);

        let txid = txid_of(7);
        ledger.record_signed(signed(owner, 6, 1_000, 7));
        ledger.mark_sent(txid);
        assert!(ledger.entry(txid).is_some_and(Tracked::is_sent));
        ledger.release_held(owner, 6);
        assert_eq!(ledger.len(), 1, "a sent transaction keeps its slot");
    }

    #[test]
    fn signing_fills_in_the_transaction_id_of_the_slot_the_build_took() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        let txid = txid_of(3);
        ledger.hold(held(owner, 5, 1_000));

        ledger.record_signed(signed(owner, 5, 1_000, 3));
        assert_eq!(ledger.len(), 1, "the slot was filled in, not doubled");
        assert_eq!(ledger.watching().len(), 0, "nothing is watched before it is sent");
        ledger.mark_sent(txid);
        assert_eq!(ledger.watching(), vec![InFlight { txid, from: owner }]);
    }

    #[test]
    fn a_sent_slot_is_released_only_after_a_single_attempt() {
        let txid = txid_of(4);
        let mut ledger = sent_ledger(4);
        assert_eq!(ledger.watching().len(), 1);
        assert!(ledger.release_only_attempt(txid));
        assert_eq!(ledger.len(), 0);

        let mut ledger = sent_ledger(4);
        assert!(ledger.mark_sent(txid));
        assert!(!ledger.release_only_attempt(txid), "the first attempt may have been taken");
        assert_eq!(ledger.len(), 1);
    }

    #[test]
    fn a_signed_unsent_slot_does_not_become_available_to_another_build() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        let txid = txid_of(3);
        ledger.record_signed(signed(owner, 5, 1_000, 3));

        assert_eq!(ledger.next_nonce(owner, at(5)), 6);
        ledger.mark_sent(txid);
        assert_eq!(ledger.watching(), vec![InFlight { txid, from: owner }]);
    }

    #[test]
    fn an_inclusion_is_reported_once_and_a_reorganized_one_is_reported_again() {
        let txid = txid_of(8);
        let mut ledger = sent_ledger(8);

        assert_eq!(observe_and_land(&mut ledger, txid, None), Observation::StillPending);

        let first = Landing { height: 20, block_hash: Some(B256::repeat_byte(1)) };
        let first_receipt = receipt_at(first);
        assert_eq!(
            observe_and_land(&mut ledger, txid, Some(&first_receipt)),
            Observation::Landed { receipt: &first_receipt, landing: first, should_report: true }
        );
        assert_eq!(
            observe_and_land(&mut ledger, txid, Some(&first_receipt)),
            Observation::Landed { receipt: &first_receipt, landing: first, should_report: false },
            "the same inclusion is not reported twice"
        );

        assert_eq!(observe_and_land(&mut ledger, txid, None), Observation::Unlanded);
        let second = Landing { height: 21, block_hash: Some(B256::repeat_byte(2)) };
        let second_receipt = receipt_at(second);
        assert_eq!(
            observe_and_land(&mut ledger, txid, Some(&second_receipt)),
            Observation::Landed { receipt: &second_receipt, landing: second, should_report: true },
            "a new inclusion after a reorg is reported"
        );

        let moved = Landing { height: 21, block_hash: Some(B256::repeat_byte(3)) };
        let moved_receipt = receipt_at(moved);
        assert_eq!(
            observe_and_land(&mut ledger, txid, Some(&moved_receipt)),
            Observation::Landed { receipt: &moved_receipt, landing: moved, should_report: true },
            "the same height in another block is another inclusion"
        );
    }

    #[test]
    fn a_receipt_without_a_block_is_no_inclusion() {
        let txid = txid_of(8);
        let ledger = sent_ledger(8);
        let unmined =
            Receipt { block_number: None, ..receipt_at(Landing { height: 0, block_hash: None }) };
        let entry = ledger.entry(txid).expect("a tracked send");
        assert_eq!(entry.observe(Some(&unmined)), Observation::StillPending);
    }

    #[test]
    fn a_send_retired_without_a_receipt_leaves_its_nonce_spent() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        for (seed, nonce) in [(1, 5), (2, 6)] {
            ledger.record_signed(signed(owner, nonce, 1_000, seed));
            ledger.mark_sent(txid_of(seed));
        }
        ledger.retire(txid_of(1), None, 0);
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger.settled.len(), 1);
        assert_eq!(ledger.next_nonce(owner, at(5)), 7, "another transaction took nonce five");
    }

    #[test]
    fn a_receipt_is_kept_until_its_record_and_its_spend_are_both_acknowledged() {
        let owner = address(1);
        let mut ledger = sent_ledger(8);
        let receipt = receipt_at(Landing { height: 20, block_hash: None });
        ledger.retire(txid_of(8), Some(receipt), 4);
        assert_eq!(ledger.settlements()[0].checkpoint, 5);
        assert!(!ledger.acknowledge(owner, 4, Some(6), |_| true));
        assert!(!ledger.acknowledge(address(2), 5, Some(6), |_| true));
        assert!(!ledger.acknowledge(owner, 5, None, |_| true));
        assert!(!ledger.acknowledge(owner, 5, Some(5), |_| true));
        assert!(!ledger.acknowledge(owner, 5, Some(6), |_| false), "the recipient's row is due");
        assert!(ledger.acknowledge(owner, 5, Some(6), |_| true));
        assert!(ledger.settlements().is_empty());

        ledger.record_signed(signed(owner, 6, 1_000, 9));
        ledger.mark_sent(txid_of(9));
        ledger.retire(txid_of(9), None, 5);
        assert!(ledger.acknowledge(owner, 6, None, |_| true), "a replaced send spent nothing");
    }

    #[test]
    fn senders_that_left_the_watch_set_are_forgotten() {
        let mut ledger = Ledger::new();
        ledger.hold(held(address(1), 1, 1_000));
        ledger.hold(held(address(2), 1, 1_000));
        ledger.retain_senders(&[address(1)]);
        assert_eq!(ledger.len(), 1);
        ledger.retain_senders(&[]);
        assert_eq!(ledger.len(), 0);
    }
}
