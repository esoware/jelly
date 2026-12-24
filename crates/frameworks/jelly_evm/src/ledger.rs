use std::collections::{BTreeMap, BTreeSet};
use std::mem;

use alloy::primitives::{Address, B256, Bytes};
use jelly_core::{Amount, AssetId, RetryPolicy};

use crate::error::EvmError;
use crate::fee::FeePair;
use crate::payload::Intent;
use crate::rpc::{Landing, Receipt};
use crate::sign::Envelope;

const TARGET: &str = "jelly::evm::ledger";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Never stored, because a held slot means nothing after a restart.
    Held { since_millis: u64 },
    Signed {
        envelope: Envelope,
        /// Times the bytes went out, or may have.
        attempts: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tracked {
    pub(crate) from: Address,
    pub(crate) nonce: u64,
    pub(crate) asset: AssetId,
    pub(crate) amount: Amount,
    pub(crate) is_send_max: bool,
    /// The recipient the user named, not the token contract.
    pub(crate) to: Address,
    pub(crate) fee: FeePair,
    /// Filled in at signing.
    pub(crate) calldata: Option<Bytes>,
    /// Filled in at signing. It can't have been mined before this.
    pub(crate) signed_unix_secs: Option<i64>,
    /// A height at which its nonce was still free.
    pub(crate) unmined_height: Option<u64>,
    pub(crate) state: State,
    /// Set once a record is emitted for the inclusion, and cleared when a reorg removes
    /// it, so the next inclusion is reported again.
    pub(crate) landing: Option<Landing>,
}

impl Tracked {
    pub(crate) const fn held(intent: Intent, nonce: u64, fee: FeePair, now_millis: u64) -> Self {
        let Intent { from, asset, to, amount, is_send_max } = intent;
        Self {
            from,
            nonce,
            asset,
            amount,
            is_send_max,
            to,
            fee,
            calldata: None,
            signed_unix_secs: None,
            unmined_height: None,
            state: State::Held { since_millis: now_millis },
            landing: None,
        }
    }

    pub(crate) const fn signed(
        intent: Intent,
        nonce: u64,
        fee: FeePair,
        calldata: Option<Bytes>,
        envelope: Envelope,
    ) -> Self {
        let Intent { from, asset, to, amount, is_send_max } = intent;
        Self {
            from,
            nonce,
            asset,
            amount,
            is_send_max,
            to,
            fee,
            calldata,
            signed_unix_secs: None,
            unmined_height: None,
            state: State::Signed { envelope, attempts: 0 },
            landing: None,
        }
    }

    pub(crate) const fn txid(&self) -> Option<B256> {
        match self.state {
            State::Held { .. } => None,
            State::Signed { ref envelope, .. } => Some(envelope.txid),
        }
    }

    pub(crate) const fn sent(&self) -> Option<&Envelope> {
        match self.state {
            State::Held { .. } | State::Signed { attempts: 0, .. } => None,
            State::Signed { ref envelope, .. } => Some(envelope),
        }
    }

    pub(crate) fn sent_bytes(&self) -> Option<&Bytes> {
        self.sent().map(|envelope| &envelope.raw)
    }

    pub(crate) const fn is_sent(&self) -> bool {
        self.sent().is_some()
    }

    fn holds(&self, from: Address, nonce: u64) -> bool {
        self.from == from && self.nonce == nonce
    }

    fn is_same_build(&self, other: &Self) -> bool {
        self.from == other.from && self.nonce == other.nonce && self.fee == other.fee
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

/// What a sender's own sends will still take from a balance read before they are mined.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Outgoing {
    pub(crate) native_wei: u128,
    pub(crate) token_units: u128,
    pub(crate) sends: u128,
}

/// What a store keeps of a ledger.
#[derive(Debug, Default)]
pub(crate) struct Restored {
    pub(crate) entries: Vec<Tracked>,
    pub(crate) settled: Vec<Settled>,
    pub(crate) gaps: Vec<(Address, u64)>,
}

/// A sent slot stays held until a receipt or a definite refusal settles it, because a
/// transport failure proves nothing and a retry at a new nonce could pay twice.
#[derive(Debug)]
pub(crate) struct Ledger {
    entries: Vec<Tracked>,
    settled: Vec<Settled>,
    /// Released slots below one the same sender still holds. A send above a missing
    /// nonce never gets mined, so the next build fills these first.
    given_back: Vec<(Address, u64)>,
    /// Slots below a stored send that nothing sent held. Another wallet may have filled one
    /// since, so only a node that counts up to it makes it a gap.
    restored_gaps: Vec<(Address, u64)>,
    /// The nonce after each sender's highest settled one, which a node that trails the chain
    /// still counts as free. Never stored, so a restart clears one a deep reorg made wrong.
    settled_to: BTreeMap<Address, u64>,
}

impl Ledger {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
            settled: Vec::new(),
            given_back: Vec::new(),
            restored_gaps: Vec::new(),
            settled_to: BTreeMap::new(),
        }
    }

    pub(crate) const fn len(&self) -> usize {
        self.entries.len()
    }

    /// The node's pending count misses slots held here but unsent. Only a slot this
    /// ledger released or stored as open counts as a gap, because a node that trails the
    /// chain reports a count below nonces already mined.
    pub(crate) fn next_nonce(&self, from: Address, node_pending: u64) -> u64 {
        let holds = |nonce: u64| self.entries.iter().any(|entry| entry.holds(from, nonce));
        let unused = self.settled_to.get(&from).copied().unwrap_or(0).max(node_pending);
        let past_held = self
            .entries
            .iter()
            .filter(|entry| entry.from == from)
            .map(|entry| entry.nonce.saturating_add(1))
            .max()
            .unwrap_or(0);
        let first_free = (unused..=past_held).find(|&nonce| !holds(nonce));
        let restored = self.restored_gaps.iter().filter(|&&(_, gap)| first_free == Some(gap));
        self.given_back
            .iter()
            .chain(restored)
            .filter(|&&(sender, gap)| sender == from && gap >= unused && !holds(gap))
            .map(|&(_, gap)| gap)
            .fold(unused.max(past_held), u64::min)
    }

    pub(crate) fn has_sends_besides(&self, from: Address, nonce: Option<u64>) -> bool {
        self.outbound(from, None).any(|(entry, _)| Some(entry.nonce) != nonce)
    }

    /// Leaves out the sends below `mined_nonce`, whose spends the balance already reflects,
    /// and those at `replaced_nonce`. Only one transaction can take a nonce, so each counts
    /// for the dearest of its sends.
    pub(crate) fn outgoing(
        &self,
        from: Address,
        asset: AssetId,
        mined_nonce: u64,
        replaced_nonce: u64,
    ) -> Result<Outgoing, EvmError> {
        let mut by_nonce: BTreeMap<u64, (u128, u128)> = BTreeMap::new();
        for (entry, envelope) in self.outbound(from, None) {
            if entry.nonce < mined_nonce || entry.nonce == replaced_nonce {
                continue;
            }
            let is_payment = entry.calldata.is_none() && entry.to != from;
            let token_units = match asset {
                AssetId::Token(_) if is_payment && entry.asset == asset => {
                    entry.amount.base_units()
                }
                AssetId::Native(_) | AssetId::Token(_) => 0,
            };
            let (dearest_wei, most_units) = by_nonce.entry(entry.nonce).or_default();
            *dearest_wei = envelope.max_cost_wei()?.max(*dearest_wei);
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

    pub(crate) fn replacement_floor(
        &self,
        from: Address,
        nonce: u64,
    ) -> Result<Option<FeePair>, EvmError> {
        let mut floor: Option<FeePair> = None;
        for entry in self.entries.iter().filter(|pending| pending.holds(from, nonce)) {
            let candidate = entry.fee.replacement_floor()?;
            floor = Some(match floor {
                None => candidate,
                Some(current) => current.raised_to(candidate),
            });
        }
        Ok(floor)
    }

    pub(crate) fn hold(&mut self, entry: Tracked) {
        self.given_back.retain(|&slot| slot != (entry.from, entry.nonce));
        self.restored_gaps.retain(|&slot| slot != (entry.from, entry.nonce));
        self.entries.push(entry);
    }

    /// Takes a fresh slot when the reservation expired, because a signed transaction is
    /// about to be sent and must be watched.
    pub(crate) fn record_signed(&mut self, signed: Tracked) {
        if let Some(existing) =
            self.entries.iter_mut().find(|entry| !entry.is_sent() && entry.is_same_build(&signed))
        {
            existing.state = signed.state;
            existing.calldata = signed.calldata;
            existing.signed_unix_secs = signed.signed_unix_secs;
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

    /// The bytes of a send for a node that doesn't know it, marked as sent once more.
    ///
    /// `None` when a later send took the same nonce, because the user took this one back.
    pub(crate) fn resend(&mut self, txid: B256) -> Option<Bytes> {
        let index = self.entries.iter().position(|entry| entry.txid() == Some(txid))?;
        let (entry, later) = self.entries[index..].split_first()?;
        let raw = entry.sent_bytes()?.clone();
        if later.iter().any(|other| other.is_sent() && other.holds(entry.from, entry.nonce)) {
            return None;
        }
        self.mark_sent(txid).then_some(raw)
    }

    pub(crate) fn release_held(&mut self, from: Address, nonce: u64) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.is_sent() || !entry.holds(from, nonce));
        if self.entries.len() < before {
            self.give_back(from, nonce);
        }
    }

    /// A refusal speaks for one attempt. Geth refuses a transaction already mined as "nonce
    /// too low", so it proves nothing about the others.
    pub(crate) fn release_refused(&mut self, txid: B256, retry: RetryPolicy) -> bool {
        let is_only_attempt = self
            .entry(txid)
            .is_some_and(|entry| matches!(entry.state, State::Signed { attempts: 1, .. }));
        is_only_attempt && retry.proves_absent() && self.release(txid)
    }

    pub(crate) fn release(&mut self, txid: B256) -> bool {
        let Some(index) = self.entries.iter().position(|entry| entry.txid() == Some(txid)) else {
            return false;
        };
        let released = self.entries.remove(index);
        self.give_back(released.from, released.nonce);
        true
    }

    /// The nonce is spent with or without `receipt`, so the slot isn't given back.
    pub(crate) fn retire(
        &mut self,
        txid: B256,
        receipt: Option<Receipt>,
        committed: u64,
    ) -> Result<(), EvmError> {
        let Some((index, tracked)) =
            self.entries.iter().enumerate().find(|(_, entry)| entry.txid() == Some(txid))
        else {
            return Ok(());
        };
        let from = tracked.from;
        let checkpoint = self
            .settled
            .iter()
            .filter(|entry| entry.tracked.from == from)
            .map(|entry| entry.checkpoint)
            .fold(committed, u64::max)
            .checked_add(1)
            .ok_or(EvmError::UnreadableState)?;
        let tracked = self.entries.remove(index);
        self.settle(Settled { tracked, txid, receipt, checkpoint });
        Ok(())
    }

    fn settle(&mut self, entry: Settled) {
        let settled_to = self.settled_to.entry(entry.tracked.from).or_default();
        *settled_to = entry.tracked.nonce.saturating_add(1).max(*settled_to);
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
    ) -> bool {
        let before = self.settled.len();
        self.settled.retain(|entry| {
            entry.tracked.from != from
                || entry.checkpoint > committed
                || (entry.receipt.is_some()
                    && native_nonce.is_none_or(|nonce| nonce <= entry.tracked.nonce))
        });
        self.settled.len() < before
    }

    fn give_back(&mut self, from: Address, nonce: u64) {
        let slot = (from, nonce);
        let is_still_held = self.entries.iter().any(|entry| (entry.from, entry.nonce) == slot);
        if !is_still_held && !self.given_back.contains(&slot) {
            self.given_back.push(slot);
        }
        let entries = &self.entries;
        self.given_back.retain(|&(sender, gap)| {
            entries.iter().any(|entry| entry.from == sender && entry.nonce > gap)
        });
    }

    pub(crate) fn expire_held(&mut self, now_millis: u64, ttl_millis: u64) {
        let (kept, expired): (Vec<Tracked>, Vec<Tracked>) =
            mem::take(&mut self.entries).into_iter().partition(|entry| match entry.state {
                State::Held { since_millis } => {
                    now_millis.saturating_sub(since_millis) < ttl_millis
                }
                State::Signed { .. } => true,
            });
        self.entries = kept;
        for entry in &expired {
            self.give_back(entry.from, entry.nonce);
        }
        if !expired.is_empty() {
            tracing::debug!(
                target: TARGET,
                dropped = expired.len(),
                "released nonce slots no send claimed"
            );
        }
    }

    pub(crate) fn retain_senders(&mut self, senders: &[Address]) {
        self.entries.retain(|entry| senders.contains(&entry.from));
        self.settled.retain(|entry| senders.contains(&entry.tracked.from));
        self.given_back.retain(|(sender, _)| senders.contains(sender));
        self.restored_gaps.retain(|(sender, _)| senders.contains(sender));
        self.settled_to.retain(|sender, _| senders.contains(sender));
    }

    pub(crate) fn watching(&self) -> Vec<InFlight> {
        self.entries
            .iter()
            .filter_map(|entry| {
                entry.sent().map(|envelope| InFlight { txid: envelope.txid, from: entry.from })
            })
            .collect()
    }

    /// Whether its bytes may have reached a node, even if it has settled since.
    pub(crate) fn was_sent(&self, txid: B256) -> bool {
        self.entry(txid).is_some_and(Tracked::is_sent)
            || self.settled.iter().any(|entry| entry.txid == txid)
    }

    pub(crate) fn entry(&self, txid: B256) -> Option<&Tracked> {
        self.entries.iter().find(|entry| entry.txid() == Some(txid))
    }

    pub(crate) fn land(&mut self, txid: B256, landing: Option<Landing>) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.txid() == Some(txid)) {
            entry.landing = landing;
        }
    }

    /// Keeps `height` when it says much more than the one already kept, and returns the sender
    /// whose stored sends now trail it.
    pub(crate) fn mark_unmined(
        &mut self,
        txid: B256,
        height: u64,
        step_blocks: u64,
    ) -> Option<Address> {
        let entry = self.entries.iter_mut().find(|entry| entry.txid() == Some(txid))?;
        if entry.unmined_height.is_some_and(|known| known.abs_diff(height) < step_blocks) {
            return None;
        }
        entry.unmined_height = Some(height);
        Some(entry.from)
    }

    /// What has been sent from an address, and `reserving`, which is about to be.
    pub(crate) fn outbound(
        &self,
        from: Address,
        reserving: Option<B256>,
    ) -> impl Iterator<Item = (&Tracked, &Envelope)> {
        self.entries.iter().filter(move |entry| entry.from == from).filter_map(move |entry| {
            match entry.state {
                State::Signed { ref envelope, .. }
                    if entry.is_sent() || reserving == Some(envelope.txid) =>
                {
                    Some((entry, envelope))
                }
                State::Held { .. } | State::Signed { .. } => None,
            }
        })
    }

    /// The nonces those sends wait for. A build that holds one is gone after a restart, so
    /// its nonce counts.
    pub(crate) fn gaps_below_outbound(
        &self,
        from: Address,
        reserving: Option<B256>,
    ) -> Vec<(Address, u64)> {
        let filled: BTreeSet<u64> =
            self.outbound(from, reserving).map(|(entry, _)| entry.nonce).collect();
        let Some(&highest) = filled.last() else { return Vec::new() };
        let held = self.entries.iter().map(|entry| (entry.from, entry.nonce));
        let gaps: BTreeSet<(Address, u64)> = held
            .chain(self.given_back.iter().chain(&self.restored_gaps).copied())
            .filter(|&(sender, nonce)| {
                sender == from && nonce < highest && !filled.contains(&nonce)
            })
            .collect();
        gaps.into_iter().collect()
    }

    pub(crate) fn restore(&mut self, Restored { entries, settled, gaps }: Restored) {
        for entry in settled {
            if !self.settled.iter().any(|known| known.txid == entry.txid) {
                self.settle(entry);
            }
        }
        self.restored_gaps.extend(gaps);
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
    use crate::fixtures::{address, held, payment, sent_ledger, signed, txid_of};

    fn receipt_at(landing: Landing) -> Receipt {
        Receipt {
            transaction_hash: B256::ZERO,
            status: Some(1),
            gas_used: None,
            effective_gas_price: None,
            l1_fee: None,
            block_number: Some(landing.height),
            block_hash: landing.block_hash,
            logs: None,
        }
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

    #[test]
    fn the_next_nonce_is_the_first_slot_neither_the_node_nor_this_ledger_claims() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        assert_eq!(ledger.next_nonce(owner, 5), 5, "with nothing held the node decides");

        ledger.hold(held(owner, 5, 1_000));
        assert_eq!(ledger.next_nonce(owner, 5), 6, "a held slot the node cannot know about");
        ledger.hold(held(owner, 6, 1_000));
        assert_eq!(ledger.next_nonce(owner, 5), 7);

        assert_eq!(ledger.next_nonce(address(2), 5), 5, "another sender has its own slots");
        assert_eq!(ledger.next_nonce(owner, 20), 20, "a node that moved on wins");
    }

    #[test]
    fn a_slot_given_back_below_a_held_one_is_filled_first() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        for nonce in [5, 6, 7] {
            ledger.hold(held(owner, nonce, 1_000));
        }
        assert_eq!(ledger.next_nonce(owner, 2), 8, "a node that trails the chain leaves no gap");

        ledger.release_held(owner, 6);
        assert_eq!(ledger.len(), 2);
        assert_eq!(ledger.next_nonce(owner, 5), 6, "the node's count stops below the gap");
        assert_eq!(ledger.next_nonce(owner, 7), 8, "a count past the gap says it was filled");
        ledger.hold(held(owner, 6, 1_000));
        assert_eq!(ledger.next_nonce(owner, 5), 8, "a filled gap is no gap");

        ledger.release_held(owner, 7);
        assert_eq!(ledger.len(), 2);
        assert_eq!(ledger.next_nonce(owner, 5), 7, "a slot with nothing above it was never a gap");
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
            ledger.hold(Tracked::held(payment(owner, owner), 5, fee, 0));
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
    fn signing_a_build_whose_reservation_expired_still_watches_the_send() {
        let mut ledger = Ledger::new();
        let txid = txid_of(3);
        ledger.record_signed(signed(address(1), 5, 1_000, 3));
        assert_eq!(ledger.len(), 1);
        ledger.mark_sent(txid);
        assert_eq!(ledger.watching().len(), 1);
    }

    #[test]
    fn only_a_refusal_proving_the_send_is_in_no_mempool_releases_a_sent_slot() {
        let txid = txid_of(4);
        let mut ledger = sent_ledger(4);
        assert_eq!(ledger.watching().len(), 1);
        for retry in [RetryPolicy::AlreadyLanded, RetryPolicy::TryAnotherEndpoint] {
            assert!(!ledger.release_refused(txid, retry), "{retry:?}");
            assert_eq!(ledger.len(), 1);
        }
        for retry in [RetryPolicy::DidNotLand, RetryPolicy::FinalEverywhere] {
            let mut ledger = sent_ledger(4);
            assert!(ledger.release_refused(txid, retry), "{retry:?}");
            assert_eq!(ledger.len(), 0, "{retry:?}");
        }
    }

    #[test]
    fn a_signed_unsent_slot_does_not_expire_or_become_available_to_another_build() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        let txid = txid_of(3);
        ledger.record_signed(signed(owner, 5, 1_000, 3));

        ledger.expire_held(2_000, 1_000);
        assert_eq!(ledger.len(), 1, "a signed slot outlives the timeout");
        assert_eq!(ledger.next_nonce(owner, 5), 6);
        ledger.mark_sent(txid);
        assert_eq!(ledger.watching(), vec![InFlight { txid, from: owner }]);
    }

    #[test]
    fn a_held_slot_expires_and_a_sent_one_does_not() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        ledger.hold(held(owner, 5, 1_000));
        let txid = txid_of(1);
        ledger.record_signed(signed(owner, 6, 1_000, 1));
        ledger.mark_sent(txid);

        ledger.expire_held(500, 1_000);
        assert_eq!(ledger.len(), 2, "inside the window nothing goes");
        ledger.expire_held(2_000, 1_000);
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger.next_nonce(owner, 0), 5, "the expired slot is a gap below the sent one");
        ledger.hold(held(owner, 5, 1_000));
        assert_eq!(ledger.next_nonce(owner, 0), 7, "the sent slot still holds its nonce");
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
    fn an_inclusion_nobody_recorded_is_still_to_be_reported() {
        let txid = txid_of(8);
        let ledger = sent_ledger(8);

        let landing = Landing { height: 20, block_hash: Some(B256::repeat_byte(1)) };
        let receipt = receipt_at(landing);
        let reported = Observation::Landed { receipt: &receipt, landing, should_report: true };
        let entry = ledger.entry(txid).expect("a tracked send");
        assert_eq!(entry.observe(Some(&receipt)), reported);
        assert_eq!(
            entry.observe(Some(&receipt)),
            reported,
            "an observation whose record was never delivered changes nothing"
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
        ledger.retire(txid_of(1), None, 0).unwrap();
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger.settled.len(), 1);
        assert_eq!(ledger.next_nonce(owner, 5), 7, "another transaction took nonce five");
    }

    #[test]
    fn a_receipt_is_kept_until_its_record_and_its_spend_are_both_acknowledged() {
        let owner = address(1);
        let mut ledger = sent_ledger(8);
        let receipt = receipt_at(Landing { height: 20, block_hash: None });
        ledger.retire(txid_of(8), Some(receipt), 4).unwrap();
        assert_eq!(ledger.settlements()[0].checkpoint, 5);
        assert!(!ledger.acknowledge(owner, 4, Some(6)));
        assert!(!ledger.acknowledge(address(2), 5, Some(6)));
        assert!(!ledger.acknowledge(owner, 5, None));
        assert!(!ledger.acknowledge(owner, 5, Some(5)));
        assert!(ledger.acknowledge(owner, 5, Some(6)));
        assert!(ledger.settlements().is_empty());

        ledger.record_signed(signed(owner, 6, 1_000, 9));
        ledger.mark_sent(txid_of(9));
        ledger.retire(txid_of(9), None, 5).unwrap();
        assert!(ledger.acknowledge(owner, 6, None), "a replaced send spent nothing");
    }

    #[test]
    fn a_checkpoint_that_cannot_advance_leaves_the_send_watched() {
        let mut ledger = sent_ledger(8);
        ledger.retire(txid_of(8), None, u64::MAX - 1).unwrap();
        ledger.record_signed(signed(address(1), 6, 1_000, 9));
        ledger.mark_sent(txid_of(9));
        assert!(matches!(ledger.retire(txid_of(9), None, 0), Err(EvmError::UnreadableState)));
        assert_eq!(ledger.watching(), vec![InFlight { txid: txid_of(9), from: address(1) }]);
        assert_eq!(ledger.settlements()[0].checkpoint, u64::MAX);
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
