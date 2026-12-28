use std::collections::{BTreeMap, HashMap};

use alloy::primitives::{Address, B256, Bytes, keccak256};
use jelly_core::{
    Amount, AssetId, ChainId, CursorBytes, CursorScope, CursorStore, ReservationSlot,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::cursor::ScanCursor;
use crate::error::EvmError;
use crate::ledger::{Ledger, Restored, Settled, State, Tracked};
use crate::payload::{EvmPayload, Intent};
use crate::rpc::{Landing, Receipt};
use crate::sign::Envelope;
use crate::watched::{Watched, address_of};

const VERSION: u8 = 1;

/// A reservation, not scan progress, because another send mustn't reuse its nonces.
const SENDS_SLOT: ReservationSlot = ReservationSlot::EvmNonces;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SentSet {
    version: u8,
    settled: Vec<StoredSettlement>,
    entries: Vec<StoredSend>,
    #[serde(default)]
    settled_to: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredSettlement {
    tracked: StoredSend,
    receipt: Option<Receipt>,
    checkpoint: u64,
}

impl SentSet {
    fn of(ledger: &Ledger, from: Address) -> Self {
        Self::with(ledger, from, None)
    }

    fn with(ledger: &Ledger, from: Address, reserving: Option<B256>) -> Self {
        Self {
            version: VERSION,
            settled: ledger
                .settlements()
                .iter()
                .filter(|entry| entry.tracked.intent().from == from)
                .filter_map(|entry| {
                    Some(StoredSettlement {
                        tracked: StoredSend::of(&entry.tracked, entry.tracked.sent()?),
                        receipt: entry.receipt.clone(),
                        checkpoint: entry.checkpoint,
                    })
                })
                .collect(),
            entries: ledger
                .outbound(from, reserving)
                .map(|(entry, envelope)| StoredSend::of(entry, envelope))
                .collect(),
            settled_to: ledger.settled_to(from),
        }
    }

    fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a sent set is json")
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let set: Self = serde_json::from_slice(bytes).ok()?;
        (set.version == VERSION).then_some(set)
    }

    fn into_entries(self, owner: Address, judged_nonce: u64) -> Result<Restored, EvmError> {
        let settled_to = vec![(owner, self.settled_to.min(judged_nonce))];
        let entries = self.entries.into_iter().map(Tracked::try_from).collect::<Result<_, _>>()?;
        let settled = self
            .settled
            .into_iter()
            .map(|entry| {
                let tracked = Tracked::try_from(entry.tracked)?;
                let txid = tracked.txid().ok_or(EvmError::UnreadableState)?;
                if entry.checkpoint == 0
                    || entry.receipt.as_ref().is_some_and(|receipt| {
                        receipt.transaction_hash != txid || receipt.landing().is_none()
                    })
                {
                    return Err(EvmError::UnreadableState);
                }
                Ok(Settled { tracked, txid, receipt: entry.receipt, checkpoint: entry.checkpoint })
            })
            .collect::<Result<_, _>>()?;
        Ok(Restored { entries, settled, settled_to })
    }
}

/// The first sight of a send's nonce as taken by a transaction no answer shows to be the send
/// itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TakenNonce {
    pub(crate) at_block: u64,
    /// Every node would still have found the send then.
    pub(crate) can_be_found: bool,
}

/// `raw` says what was signed, and only the intent needs a copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSend {
    #[serde(flatten)]
    intent: Intent,
    raw: Bytes,
    signed_unix_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taken_nonce: Option<TakenNonce>,
    unmined_height: Option<u64>,
    landing: Option<Landing>,
    #[serde(default)]
    txid: Option<B256>,
    /// Version 0.5.0 can't open the wallet's sends without this and the two fees.
    #[serde(skip_deserializing)]
    nonce: u64,
    #[serde(skip_deserializing)]
    max_fee_per_gas: Amount,
    #[serde(skip_deserializing)]
    max_priority_fee_per_gas: Amount,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    calldata: Option<Bytes>,
}

impl StoredSend {
    fn of(entry: &Tracked, envelope: &Envelope) -> Self {
        let tx = entry.payload.tx();
        Self {
            intent: entry.intent(),
            raw: envelope.raw.clone(),
            signed_unix_secs: entry.signed_unix_secs,
            taken_nonce: entry.taken_nonce,
            unmined_height: entry.unmined_height,
            landing: entry.landing,
            txid: Some(envelope.txid),
            nonce: tx.nonce,
            max_fee_per_gas: Amount::from_base_units(tx.max_fee_per_gas),
            max_priority_fee_per_gas: Amount::from_base_units(tx.max_priority_fee_per_gas),
            calldata: entry.payload.calldata(),
        }
    }
}

impl TryFrom<StoredSend> for Tracked {
    type Error = EvmError;

    fn try_from(stored: StoredSend) -> Result<Self, Self::Error> {
        let envelope = Envelope { txid: keccak256(&stored.raw), raw: stored.raw };
        if stored.txid.is_some_and(|txid| txid != envelope.txid) {
            return Err(EvmError::UnreadableState);
        }
        let tx = envelope.tx().ok_or(EvmError::UnreadableState)?;
        let asset = match stored.intent.asset {
            AssetId::Token(token) => AssetId::Token(token.or_listed()),
            native @ AssetId::Native(_) => native,
        };
        let payload = EvmPayload::new(tx, Intent { asset, ..stored.intent });
        payload.fee()?;
        Ok(Self {
            payload,
            signed_unix_secs: stored.signed_unix_secs,
            taken_nonce: stored.taken_nonce,
            unmined_height: stored.unmined_height,
            state: State::Signed { envelope, attempts: 1 },
            landing: stored.landing,
        })
    }
}

/// The set each address has in the store, as far as this adapter wrote it.
pub(crate) type Stored = HashMap<i64, Vec<u8>>;

/// Takes only the ports it uses, because a broadcast writes it outside any pass.
pub(crate) async fn store(
    cursors: &dyn CursorStore,
    ledger: &Mutex<Ledger>,
    writing: &AsyncMutex<Stored>,
    watched: &[Watched],
    owner: Address,
) -> Result<(), EvmError> {
    let mut stored = writing.lock().await;
    let Some(address_id) = address_of(watched, owner) else {
        return Ok(());
    };
    let set = SentSet::of(&ledger.lock(), owner).encode();
    if stored.get(&address_id) == Some(&set) {
        return Ok(());
    }
    write(cursors, &mut stored, address_id, set).await
}

/// Saves a send before marking it as sent, so nothing sends it while a failed write or a crash
/// would still forget it. One lock covers both, because a write between them would leave the
/// send out.
pub(crate) async fn reserve(
    cursors: &dyn CursorStore,
    ledger: &Mutex<Ledger>,
    writing: &AsyncMutex<Stored>,
    watched: &[Watched],
    txid: B256,
) -> Result<(), EvmError> {
    let mut stored = writing.lock().await;
    let not_ours = || EvmError::NotOurs { txid: txid.to_string() };
    let (owner, address_id, set) = {
        let ledger = ledger.lock();
        let owner = ledger.entry(txid).ok_or_else(not_ours)?.intent().from;
        let address_id = address_of(watched, owner).ok_or_else(not_ours)?;
        (owner, address_id, SentSet::with(&ledger, owner, Some(txid)))
    };
    if let Err(error) = write(cursors, &mut stored, address_id, set.encode()).await {
        let set = {
            let mut ledger = ledger.lock();
            if !ledger.entry(txid).is_some_and(Tracked::is_sent) {
                ledger.release(txid);
            }
            SentSet::of(&ledger, owner)
        };
        // The failed write may have landed, and must not send the payment at the next start.
        let _ = write(cursors, &mut stored, address_id, set.encode()).await;
        return Err(error);
    }
    if ledger.lock().mark_sent(txid) { Ok(()) } else { Err(not_ours()) }
}

/// A failed write leaves the store in doubt, so the next one goes out whatever it holds.
async fn write(
    cursors: &dyn CursorStore,
    stored: &mut Stored,
    address_id: i64,
    set: Vec<u8>,
) -> Result<(), EvmError> {
    stored.remove(&address_id);
    let scope = CursorScope::Address(address_id);
    let bytes = CursorBytes::new(set.clone());
    cursors.reserve(scope, SENDS_SLOT, bytes).await.map_err(EvmError::Cursor)?;
    stored.insert(address_id, set);
    Ok(())
}

/// `watched` is the watch set the ledger will have, and `scans` holds the cursors of `address_ids`.
pub(crate) async fn load(
    cursors: &dyn CursorStore,
    chain: ChainId,
    watched: &[Watched],
    address_ids: &[i64],
    scans: &BTreeMap<i64, ScanCursor>,
) -> Result<Restored, EvmError> {
    let scopes: Vec<CursorScope> = address_ids.iter().copied().map(CursorScope::Address).collect();
    let rows = cursors.load_reservations(&scopes, &[SENDS_SLOT]).await.map_err(EvmError::Cursor)?;
    let mut restored = Restored::default();
    for row in rows {
        let address_id = row.scope.address_id().ok_or(EvmError::UnreadableState)?;
        let owner = watched
            .iter()
            .find(|entry| entry.address_id == address_id)
            .map(|entry| entry.owner)
            .ok_or(EvmError::UnreadableState)?;
        let judged = scans.get(&address_id).and_then(|cursor| cursor.native_nonce).unwrap_or(0);
        let found = row
            .payload
            .with_bytes(SentSet::decode)
            .and_then(|set| set.into_entries(owner, judged).ok())
            .filter(|found| {
                found.entries.iter().chain(found.settled.iter().map(|entry| &entry.tracked)).all(
                    |tracked| {
                        let intent = tracked.intent();
                        intent.asset.chain() == chain && intent.from == owner
                    },
                )
            })
            .ok_or(EvmError::UnreadableState)?;
        restored.entries.extend(found.entries);
        restored.settled.extend(found.settled);
        restored.settled_to.extend(found.settled_to);
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use alloy::consensus::SignableTransaction as _;
    use alloy::eips::eip2718::Encodable2718 as _;
    use alloy::primitives::Signature;
    use proptest::prelude::*;
    use proptest::sample::Index;
    use proptest::test_runner::RngSeed;
    use serde_json::Value;

    use super::*;
    use crate::fixtures::{ETHEREUM, address, held, pair, payload, payment};
    use crate::ledger::Counts;
    use crate::payload::{self, Shape};

    const PROPERTY_SEED: u64 = 20_261_021;

    fn envelope_of(payload: &EvmPayload) -> Envelope {
        let signed = payload.tx().clone().into_signed(Signature::test_signature());
        Envelope { txid: *signed.hash(), raw: signed.encoded_2718().into() }
    }

    /// Signed for real, because a restored send is read from its bytes.
    fn sent(ledger: &mut Ledger, payload: EvmPayload) -> B256 {
        let envelope = envelope_of(&payload);
        let txid = envelope.txid;
        ledger.record_signed(Tracked::signed(payload, Some(1_700_000_000), envelope));
        assert!(ledger.mark_sent(txid));
        txid
    }

    fn payment_at(nonce: u64) -> EvmPayload {
        payload(payment(address(1), address(9)), nonce, pair(1_000))
    }

    #[test]
    fn only_sent_transactions_are_stored_and_a_restore_does_not_duplicate_them() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        ledger.hold(held(owner, 5, 1_000));
        let txid = sent(&mut ledger, payment_at(6));
        ledger.land(txid, Some(Landing { height: 31, block_hash: None }));

        let stored = SentSet::of(&ledger, owner);
        assert_eq!(stored.entries.len(), 1, "a held slot is not persisted");
        let read = SentSet::decode(&stored.encode()).expect("it decodes");
        let mut fresh = Ledger::new();
        fresh.restore(read.clone().into_entries(owner, 0).unwrap());
        fresh.restore(read.into_entries(owner, 0).unwrap());
        assert_eq!(fresh.len(), 1, "restoring twice does not duplicate");
        assert_eq!(fresh.entry(txid), ledger.entry(txid));
        assert_eq!(fresh.next_nonce(owner, Counts { pending: 6, mined: 6 }), 7);
    }

    #[test]
    fn a_sent_call_keeps_its_calldata_through_signing_and_a_restore() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        let deposit = Bytes::from_static(&[0xd0, 0xe3, 0x0d, 0xb0]);
        let shape = Shape::of(None, address(9), 1, Some(&deposit));
        let tx = payload::transaction(&ETHEREUM, 4, 60_000, pair(1_000), &shape);
        let call = EvmPayload::new(tx, payment(owner, address(9)));
        ledger.hold(Tracked::held(call.clone()));
        let txid = sent(&mut ledger, call);
        assert_eq!(ledger.len(), 1, "the build's slot was filled in");

        let mut fresh = Ledger::new();
        fresh.restore(SentSet::of(&ledger, owner).into_entries(owner, 0).unwrap());
        let entry = fresh.entry(txid).expect("the entry");
        assert_eq!(entry.payload.calldata(), Some(deposit));
    }

    fn restored(stored: &Value) -> Result<Restored, EvmError> {
        let bytes = serde_json::to_vec(stored).expect("it encodes");
        SentSet::decode(&bytes).expect("it decodes").into_entries(address(1), 0)
    }

    #[test]
    fn stored_bytes_that_do_not_hash_to_their_txid_are_refused() {
        let mut ledger = Ledger::new();
        sent(&mut ledger, payment_at(6));
        let mut stored = serde_json::to_value(SentSet::of(&ledger, address(1))).unwrap();
        let mut other = Ledger::new();
        sent(&mut other, payment_at(7));
        let other = serde_json::to_value(SentSet::of(&other, address(1))).unwrap();
        restored(&stored).unwrap();
        stored["entries"][0]["raw"] = other["entries"][0]["raw"].clone();
        assert!(matches!(restored(&stored), Err(EvmError::UnreadableState)));
        stored["entries"][0]["txid"] = Value::Null;
        restored(&stored).unwrap();
        stored["entries"][0]["raw"] = serde_json::json!("0x0207");
        assert!(matches!(restored(&stored), Err(EvmError::UnreadableState)), "no transaction");
    }

    #[test]
    fn a_stored_send_is_what_its_bytes_say() {
        let owner = address(1);
        let mut ledger = Ledger::new();
        let txid = sent(&mut ledger, payment_at(6));
        let stored = serde_json::to_value(SentSet::of(&ledger, owner)).unwrap();
        assert_eq!(stored["entries"][0]["maxFeePerGas"], "1000", "version 0.5.0 reads it");
        assert_eq!(stored["entries"][0]["nonce"], 6);

        let mut wrong = stored.clone();
        wrong["entries"][0]["maxFeePerGas"] = serde_json::json!("100");
        wrong["entries"][0]["nonce"] = serde_json::json!(9);
        let mut bare = stored;
        let row = bare["entries"][0].as_object_mut().expect("a row");
        for copy in ["txid", "nonce", "maxFeePerGas", "maxPriorityFeePerGas"] {
            row.remove(copy).expect(copy);
        }
        for stored in [wrong, bare] {
            let mut fresh = Ledger::new();
            fresh.restore(restored(&stored).unwrap());
            assert_eq!(fresh.entry(txid), ledger.entry(txid));
            let floor = fresh.replacement_floor(owner, 6).unwrap().expect("a send to replace");
            assert_eq!(floor.max_fee_per_gas(), 1_100, "a tenth above what was signed");
        }
    }

    #[test]
    fn a_settled_nonce_is_restored_only_as_far_as_the_chain_still_counts() {
        let owner = address(1);
        let mut ledger = Ledger::new();
        let txid = sent(&mut ledger, payment_at(5));
        ledger.retire(txid, None, 0);
        ledger.acknowledge(owner, 1, Some(6), |_| true);
        let stored = SentSet::of(&ledger, owner).encode();
        for (judged, next) in [(6, 6), (9, 6), (5, 5), (0, 5)] {
            let set = SentSet::decode(&stored).expect("it decodes");
            let mut fresh = Ledger::new();
            fresh.restore(set.into_entries(owner, judged).expect("it loads"));
            let trailing = Counts { pending: 5, mined: 5 };
            assert_eq!(fresh.next_nonce(owner, trailing), next, "judged at {judged}");
        }
    }

    /// Version 0.5.0 stored the holes below its sends.
    #[test]
    fn a_stored_set_with_gaps_still_loads() {
        let stored = br#"{"version":1,"entries":[],"settled":[],"gaps":[["0x0101010101010101010101010101010101010101",5]]}"#;
        assert!(SentSet::decode(stored).is_some());
    }

    #[test]
    fn a_stored_set_from_another_version_or_shape_is_refused() {
        assert!(SentSet::decode(b"not json").is_none());
        assert!(SentSet::decode(br#"{"version":9,"entries":[],"settled":[]}"#).is_none());
        let empty =
            SentSet::decode(br#"{"version":1,"entries":[],"settled":[]}"#).expect("it decodes");
        assert!(empty.entries.is_empty());
    }

    #[derive(Debug, Clone, Copy)]
    enum Step {
        /// The node that counts the sender's transactions can be this many behind.
        Build {
            lag: u64,
        },
        Replace(Index),
        Sign(Index),
        Discard(Index),
        Send(Index),
        /// Sent, and refused in a way that proves this attempt reached no mempool.
        Refuse(Index),
        Resend(Index),
        /// One of the sends at the next nonce, or a transaction of another wallet with this key.
        Mine {
            is_foreign: bool,
            winner: Index,
        },
        Acknowledge,
        Restart,
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let step = prop_oneof![
            3 => (0..3u64).prop_map(|lag| Step::Build { lag }),
            2 => any::<Index>().prop_map(Step::Replace),
            4 => any::<Index>().prop_map(Step::Sign),
            1 => any::<Index>().prop_map(Step::Discard),
            4 => any::<Index>().prop_map(Step::Send),
            1 => any::<Index>().prop_map(Step::Refuse),
            1 => any::<Index>().prop_map(Step::Resend),
            2 => (prop::bool::weighted(0.2), any::<Index>())
                .prop_map(|(is_foreign, winner)| Step::Mine { is_foreign, winner }),
            1 => Just(Step::Acknowledge),
            1 => Just(Step::Restart),
        ];
        prop::collection::vec(step, 1..40)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Slot {
        payload: EvmPayload,
        txid: Option<B256>,
        attempts: u32,
    }

    /// What the ledger has to agree with, oldest build first.
    #[derive(Debug, Default)]
    struct Model {
        slots: Vec<Slot>,
        mined: u64,
        /// The nonce after the last one a send of this wallet was mined or replaced at.
        settled_to: u64,
        builds: u128,
    }

    impl Model {
        fn pick(&self, index: Index, is_wanted: impl Fn(&Slot) -> bool) -> Option<usize> {
            let wanted: Vec<usize> =
                (0..self.slots.len()).filter(|&at| is_wanted(&self.slots[at])).collect();
            (!wanted.is_empty()).then(|| *index.get(&wanted))
        }

        /// Every build has a fee of its own, so no two are the same transaction.
        fn hold(&mut self, ledger: &mut Ledger, nonce: u64) {
            self.builds += 1;
            let fee = pair(1_000 * self.builds);
            let payload = payload(payment(address(1), address(9)), nonce, fee);
            ledger.hold(Tracked::held(payload.clone()));
            self.slots.push(Slot { payload, txid: None, attempts: 0 });
        }
    }

    fn at_nonce(slot: &Slot) -> u64 {
        slot.payload.tx().nonce
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            rng_seed: RngSeed::Fixed(PROPERTY_SEED),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_nonce_is_given_out_once_whatever_happens_to_the_sends(steps in steps()) {
            let owner = address(1);
            let mut ledger = Ledger::new();
            let mut model = Model::default();
            for step in steps {
                match step {
                    Step::Build { lag } => {
                        let counted = model.mined.saturating_sub(lag);
                        let counts = Counts { pending: counted, mined: counted };
                        let nonce = ledger.next_nonce(owner, counts);
                        prop_assert!(nonce >= model.settled_to, "nonce {} is spent", nonce);
                        prop_assert!(
                            model.slots.iter().all(|slot| at_nonce(slot) != nonce),
                            "nonce {} is taken",
                            nonce
                        );
                        prop_assert!(
                            (model.mined..nonce)
                                .all(|below| model.slots.iter().any(|slot| at_nonce(slot) == below)),
                            "nonce {} leaves a hole",
                            nonce
                        );
                        model.hold(&mut ledger, nonce);
                    }
                    Step::Replace(index) => {
                        let Some(at) = model.pick(index, |slot| slot.attempts > 0) else { continue };
                        let nonce = at_nonce(&model.slots[at]);
                        model.hold(&mut ledger, nonce);
                    }
                    Step::Sign(index) => {
                        let Some(at) = model.pick(index, |slot| slot.txid.is_none()) else { continue };
                        let slot = &mut model.slots[at];
                        let envelope = envelope_of(&slot.payload);
                        slot.txid = Some(envelope.txid);
                        ledger.record_signed(Tracked::signed(slot.payload.clone(), None, envelope));
                    }
                    Step::Discard(index) => {
                        let Some(at) = model.pick(index, |slot| slot.attempts == 0) else { continue };
                        let nonce = at_nonce(&model.slots[at]);
                        model.slots.retain(|slot| slot.attempts > 0 || at_nonce(slot) != nonce);
                        ledger.release_held(owner, nonce);
                    }
                    Step::Send(index) => {
                        let Some(at) = model.pick(index, |slot| slot.txid.is_some()) else { continue };
                        let slot = &mut model.slots[at];
                        slot.attempts += 1;
                        prop_assert!(ledger.mark_sent(slot.txid.expect("a signed send")));
                    }
                    Step::Refuse(index) => {
                        let Some(at) = model.pick(index, |slot| slot.txid.is_some()) else { continue };
                        let slot = &mut model.slots[at];
                        slot.attempts += 1;
                        let is_only_attempt = slot.attempts == 1;
                        let txid = slot.txid.expect("a signed send");
                        prop_assert!(ledger.mark_sent(txid));
                        let has_released = ledger.release_only_attempt(txid);
                        prop_assert_eq!(has_released, is_only_attempt);
                        if is_only_attempt {
                            model.slots.remove(at);
                        }
                    }
                    Step::Resend(index) => {
                        let Some(at) = model.pick(index, |slot| slot.attempts > 0) else { continue };
                        let (nonce, txid) = (at_nonce(&model.slots[at]), model.slots[at].txid);
                        let is_taken_back = model.slots[at + 1..]
                            .iter()
                            .any(|later| later.attempts > 0 && at_nonce(later) == nonce);
                        let resent = ledger.resend(txid.expect("a sent one is signed"));
                        prop_assert_eq!(resent.is_none(), is_taken_back);
                        model.slots[at].attempts += u32::from(!is_taken_back);
                    }
                    Step::Mine { is_foreign, winner } => {
                        let next = model.mined;
                        let is_next = |slot: &Slot| slot.attempts > 0 && at_nonce(slot) == next;
                        let winner = model.pick(winner, is_next).filter(|_| !is_foreign);
                        if winner.is_none() && !is_foreign {
                            continue;
                        }
                        let winner = winner.and_then(|at| model.slots[at].txid);
                        for slot in model.slots.iter().filter(|slot| is_next(slot)) {
                            model.settled_to = next + 1;
                            let txid = slot.txid.expect("a sent one is signed");
                            let landing = Landing { height: 100 + next, block_hash: None };
                            let receipt = Receipt { status: Some(1), ..Receipt::unstated(txid, landing) };
                            let receipt = (winner == Some(txid)).then_some(receipt);
                            ledger.retire(txid, receipt, next);
                        }
                        model.slots.retain(|slot| !is_next(slot));
                        model.mined += 1;
                    }
                    Step::Acknowledge => {
                        ledger.acknowledge(owner, u64::MAX, Some(model.mined), |_| true);
                    }
                    Step::Restart => {
                        let stored = SentSet::of(&ledger, owner).encode();
                        ledger = Ledger::new();
                        let set = SentSet::decode(&stored).expect("it decodes");
                        ledger.restore(set.into_entries(owner, model.mined).expect("it loads"));
                        model.slots.retain(|slot| slot.attempts > 0);
                        for slot in &mut model.slots {
                            slot.attempts = 1;
                        }
                    }
                }

                prop_assert_eq!(ledger.len(), model.slots.len());
                for slot in model.slots.iter().filter(|slot| slot.attempts > 0) {
                    let entry = ledger.entry(slot.txid.expect("a sent one is signed"));
                    prop_assert!(entry.is_some_and(Tracked::is_sent), "{:?} is forgotten", slot);
                }
                let counts = Counts { pending: model.mined, mined: model.mined };
                let free = (model.mined..=u64::MAX)
                    .find(|&nonce| model.slots.iter().all(|slot| at_nonce(slot) != nonce));
                prop_assert_eq!(Some(ledger.next_nonce(owner, counts)), free);
            }
        }
    }
}
