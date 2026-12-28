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
use crate::fee::FeePair;
use crate::ledger::{Ledger, Restored, Settled, State, Tracked};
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
                .filter(|entry| entry.tracked.from == from)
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
                let txid = entry.tracked.txid;
                if entry.checkpoint == 0
                    || entry.receipt.as_ref().is_some_and(|receipt| {
                        receipt.transaction_hash != txid || receipt.landing().is_none()
                    })
                {
                    return Err(EvmError::UnreadableState);
                }
                Ok(Settled {
                    tracked: entry.tracked.try_into()?,
                    txid,
                    receipt: entry.receipt,
                    checkpoint: entry.checkpoint,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Restored { entries, settled, settled_to })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSend {
    from: Address,
    nonce: u64,
    txid: B256,
    asset: AssetId,
    amount: Amount,
    #[serde(default)]
    is_send_max: bool,
    to: Address,
    /// Decimal strings, so the numbers a replacement must beat survive a restart exactly.
    max_fee_per_gas: Amount,
    max_priority_fee_per_gas: Amount,
    #[serde(skip_serializing_if = "Option::is_none")]
    calldata: Option<Bytes>,
    signed_unix_secs: Option<i64>,
    unmined_height: Option<u64>,
    raw: Bytes,
    landing: Option<Landing>,
}

impl StoredSend {
    fn of(entry: &Tracked, envelope: &Envelope) -> Self {
        Self {
            from: entry.from,
            nonce: entry.nonce,
            txid: envelope.txid,
            asset: entry.asset,
            amount: entry.amount,
            is_send_max: entry.is_send_max,
            to: entry.to,
            max_fee_per_gas: Amount::from_base_units(entry.fee.max_fee_per_gas()),
            max_priority_fee_per_gas: Amount::from_base_units(entry.fee.max_priority_fee_per_gas()),
            calldata: entry.calldata.clone(),
            signed_unix_secs: entry.signed_unix_secs,
            unmined_height: entry.unmined_height,
            raw: envelope.raw.clone(),
            landing: entry.landing,
        }
    }
}

impl TryFrom<StoredSend> for Tracked {
    type Error = EvmError;

    fn try_from(stored: StoredSend) -> Result<Self, Self::Error> {
        if keccak256(&stored.raw) != stored.txid {
            return Err(EvmError::UnreadableState);
        }
        let fee = FeePair::new(
            stored.max_fee_per_gas.base_units(),
            stored.max_priority_fee_per_gas.base_units(),
        )?;
        Ok(Self {
            from: stored.from,
            nonce: stored.nonce,
            asset: stored.asset,
            amount: stored.amount,
            is_send_max: stored.is_send_max,
            to: stored.to,
            fee,
            calldata: stored.calldata,
            signed_unix_secs: stored.signed_unix_secs,
            unmined_height: stored.unmined_height,
            state: State::Signed {
                envelope: Envelope { txid: stored.txid, raw: stored.raw },
                attempts: 1,
            },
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
    let (address_id, set) = {
        let ledger = ledger.lock();
        let owner = ledger.entry(txid).ok_or_else(not_ours)?.from;
        let address_id = address_of(watched, owner).ok_or_else(not_ours)?;
        (address_id, SentSet::with(&ledger, owner, Some(txid)))
    };
    let written = write(cursors, &mut stored, address_id, set.encode()).await;
    let mut ledger = ledger.lock();
    if written.is_err() && !ledger.entry(txid).is_some_and(Tracked::is_sent) {
        ledger.release(txid);
    }
    written?;
    if ledger.mark_sent(txid) { Ok(()) } else { Err(not_ours()) }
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
                found
                    .entries
                    .iter()
                    .chain(found.settled.iter().map(|entry| &entry.tracked))
                    .all(|tracked| tracked.asset.chain() == chain && tracked.from == owner)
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
    use super::*;
    use crate::fixtures::{address, held, sent_ledger, signed, txid_of};
    use crate::ledger::Counts;

    #[test]
    fn only_sent_transactions_are_stored_and_a_restore_does_not_duplicate_them() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        let txid = txid_of(2);
        ledger.hold(held(owner, 5, 1_000));
        ledger.record_signed(signed(owner, 6, 1_000, 2));
        ledger.mark_sent(txid);
        ledger.land(txid, Some(Landing { height: 31, block_hash: None }));

        let stored = SentSet::of(&ledger, owner);
        assert_eq!(stored.entries.len(), 1, "a held slot is not persisted");
        let read = SentSet::decode(&stored.encode()).expect("it decodes");
        assert_eq!(read, stored);

        let mut fresh = Ledger::new();
        fresh.restore(read.clone().into_entries(owner, 0).unwrap());
        fresh.restore(read.into_entries(owner, 0).unwrap());
        assert_eq!(fresh.len(), 1, "restoring twice does not duplicate");
        let entry = fresh.entry(txid).expect("the entry");
        assert!(entry.is_sent());
        assert_eq!(entry.landing.map(|landing| landing.height), Some(31));
        assert_eq!(entry.fee.max_fee_per_gas(), 1_000);
        assert_eq!(entry.calldata, None);
        assert_eq!(fresh.next_nonce(owner, Counts { pending: 6, mined: 6 }), 7);
    }

    #[test]
    fn a_sent_call_keeps_its_calldata_through_signing_and_a_restore() {
        let mut ledger = Ledger::new();
        let owner = address(1);
        let txid = txid_of(5);
        let deposit = Bytes::from_static(&[0xd0, 0xe3, 0x0d, 0xb0]);
        ledger.hold(held(owner, 4, 1_000));
        let mut call = signed(owner, 4, 1_000, 5);
        call.calldata = Some(deposit.clone());
        ledger.record_signed(call);
        ledger.mark_sent(txid);
        assert_eq!(ledger.len(), 1, "the build's slot was filled in");

        let mut fresh = Ledger::new();
        fresh.restore(SentSet::of(&ledger, owner).into_entries(owner, 0).unwrap());
        let entry = fresh.entry(txid).expect("the entry");
        assert_eq!(entry.calldata, Some(deposit));
    }

    #[test]
    fn stored_bytes_that_do_not_hash_to_their_txid_are_refused() {
        let ledger = sent_ledger(6);
        let mut stored = serde_json::to_value(SentSet::of(&ledger, address(1))).unwrap();
        stored["entries"][0]["raw"] = serde_json::json!("0x0207");
        let set = SentSet::decode(&serde_json::to_vec(&stored).unwrap()).expect("it decodes");
        assert!(matches!(set.into_entries(address(1), 0), Err(EvmError::UnreadableState)));
    }

    #[test]
    fn a_settled_nonce_is_restored_only_as_far_as_the_chain_still_counts() {
        let owner = address(1);
        let mut ledger = sent_ledger(6);
        ledger.retire(txid_of(6), None, 0);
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
}
