use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jelly_core::{
    CursorBytes, CursorScope, CursorStore, HeldReservation, ReservationSlot, ScanAdvance,
    ScanStream, SignedTx,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::cursor::Cursor;
use crate::error::ZcashError;
use crate::payload::Payment;
use crate::pending::{Pending, SignedHex, Stage};
use crate::sign;

const MISMATCH: ZcashError =
    ZcashError::Internal("a stored Zcash send does not match its transaction");
const NOT_SIGNED: ZcashError = ZcashError::Internal("a Zcash send is not signed");
const SENDS_VERSION: u8 = 1;

/// Stored in the `zcash.sends` reservation, so field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSend {
    payment: Payment,
    txid: String,
    raw_hex: String,
}

impl StoredSend {
    fn of(send: &Pending) -> Option<Self> {
        let signed = send.signed()?;
        Some(Self {
            payment: send.payment.clone(),
            txid: signed.txid.clone(),
            raw_hex: signed.raw_hex.clone(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sends {
    version: u8,
    pending: Vec<StoredSend>,
}

impl Sends {
    fn encode(pending: Vec<StoredSend>) -> CursorBytes {
        let bytes = serde_json::to_vec(&Self { version: SENDS_VERSION, pending })
            .expect("stored sends serialize");
        CursorBytes::new(bytes)
    }

    fn decode(bytes: &[u8], address_id: i64) -> Result<Vec<Pending>, ZcashError> {
        let wire: Self = serde_json::from_slice(bytes)
            .map_err(|_| ZcashError::Internal("a stored Zcash send is not readable"))?;
        if wire.version != SENDS_VERSION {
            return Err(ZcashError::Internal("stored zcash sends have an unsupported format"));
        }
        let mut sends = Vec::with_capacity(wire.pending.len());
        for StoredSend { payment, txid, raw_hex } in wire.pending {
            if !payment.sources.iter().any(|source| source.address_id == address_id) {
                return Err(ZcashError::Internal("a stored Zcash send belongs to another address"));
            }
            payment.validate().map_err(|_| MISMATCH)?;
            let raw = hex::decode(&raw_hex).map_err(|_| MISMATCH)?;
            let tx = sign::decode(&raw).map_err(|_| MISMATCH)?;
            if !sign::matches_payment(&tx, &payment) || tx.txid().to_string() != txid {
                return Err(MISMATCH);
            }
            sends.push(Pending { payment, stage: Stage::Sent(SignedHex { txid, raw_hex }) });
        }
        Ok(sends)
    }
}

/// Once any stored state proves unreadable, every send is refused.
#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, Vec<Pending>>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self { cursors, is_blocked: AtomicBool::new(false), pending: RwLock::new(BTreeMap::new()) }
    }

    fn block_spending(&self) {
        self.is_blocked.store(true, Ordering::Release);
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), ZcashError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(ZcashError::Internal("stored zcash state is unreadable"));
        }
        Ok(())
    }

    /// `admitted` are the addresses new to the watch set. Their cursors are read only to
    /// check that they decode.
    pub(crate) async fn load(
        &self,
        address_ids: &[i64],
        admitted: &[i64],
    ) -> Result<(), ZcashError> {
        self.ensure_readable()?;
        let scans = if admitted.is_empty() {
            Vec::new()
        } else {
            self.cursors.load_scans(&scopes(admitted), &[ScanStream::ZcashTransactions]).await?
        };
        let rows = self
            .cursors
            .load_reservations(&scopes(address_ids), &[ReservationSlot::ZcashSends])
            .await?;
        let restored = restore(&scans, &rows).inspect_err(|_| self.block_spending())?;
        let mut pending = self.pending.write();
        pending.retain(|address_id, _| address_ids.contains(address_id));
        for (address_id, stored) in restored {
            if !admitted.contains(&address_id) {
                continue;
            }
            let held = pending.entry(address_id).or_default();
            for send in stored {
                if !held.iter().any(|other| other.payment == send.payment) {
                    held.push(send);
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn cursor(&self, address_id: i64) -> Result<Cursor, ZcashError> {
        let stored = self
            .cursors
            .load_scan(CursorScope::Address(address_id), ScanStream::ZcashTransactions)
            .await?;
        let cursor = stored
            .map(|stored| stored.with_bytes(Cursor::decode).inspect_err(|_| self.block_spending()))
            .transpose()?;
        Ok(cursor.unwrap_or_default())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), ZcashError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::ZcashTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn held(&self, address_id: i64) -> Vec<Pending> {
        self.pending.read().get(&address_id).cloned().unwrap_or_default()
    }

    pub(crate) fn is_reserved(&self, txid: &str, index: u32) -> bool {
        self.pending.read().values().flatten().any(|send| {
            send.payment.inputs.iter().any(|coin| coin.txid == txid && coin.index == index)
        })
    }

    pub(crate) fn is_own_send(&self, txid: &str) -> bool {
        self.pending
            .read()
            .values()
            .flatten()
            .any(|send| send.is_sent() && send.signed().is_some_and(|signed| signed.txid == txid))
    }

    pub(crate) fn hold(&self, payment: &Payment) {
        let mut pending = self.pending.write();
        for source in &payment.sources {
            pending
                .entry(source.address_id)
                .or_default()
                .push(Pending { payment: payment.clone(), stage: Stage::Built });
        }
    }

    pub(crate) fn attach_signed(
        &self,
        payment: &Payment,
        signed: &SignedTx,
    ) -> Result<(), ZcashError> {
        let signed = SignedHex::from(signed);
        self.update(payment, |send| {
            if send.is_sent() {
                return Err(ZcashError::Invalid("This Zcash payment has already been submitted."));
            }
            send.stage = Stage::Signed(signed.clone());
            Ok(())
        })
    }

    pub(crate) fn signed_payment(&self, signed: &SignedHex) -> Result<Payment, ZcashError> {
        self.pending
            .read()
            .values()
            .flatten()
            .find(|send| send.signed() == Some(signed))
            .map(|send| send.payment.clone())
            .ok_or(ZcashError::Invalid("Build the Zcash payment again before sending."))
    }

    /// Stores before marking, so a failed write keeps the payment from being broadcast.
    pub(crate) async fn mark_sent(&self, payment: &Payment) -> Result<(), ZcashError> {
        self.ensure_readable()?;
        let reservations =
            self.reservations(payment, |send| send.is_sent() || send.payment == *payment)?;
        self.cursors.reserve_all(reservations).await?;
        self.update(payment, |send| {
            let signed = send.signed().cloned().ok_or(NOT_SIGNED)?;
            send.stage = Stage::Sent(signed);
            Ok(())
        })
        .map_err(|_| ZcashError::Internal("a Zcash send is no longer pending"))
    }

    /// Call only when no endpoint can have read the payment, in any attempt. Stores before releasing, so a failed
    /// write leaves its coins held.
    pub(crate) async fn withdraw(&self, payment: &Payment) -> Result<(), ZcashError> {
        self.ensure_readable()?;
        let reservations =
            self.reservations(payment, |send| send.is_sent() && send.payment != *payment)?;
        self.cursors.reserve_all(reservations).await?;
        for sends in self.pending.write().values_mut() {
            sends.retain(|send| send.payment != *payment);
        }
        Ok(())
    }

    fn reservations(
        &self,
        payment: &Payment,
        is_stored: impl Fn(&Pending) -> bool,
    ) -> Result<Vec<HeldReservation>, ZcashError> {
        payment
            .sources
            .iter()
            .map(|source| {
                let sends = self
                    .held(source.address_id)
                    .iter()
                    .filter(|send| is_stored(send))
                    .map(|send| StoredSend::of(send).ok_or(NOT_SIGNED))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(HeldReservation {
                    scope: CursorScope::Address(source.address_id),
                    slot: ReservationSlot::ZcashSends,
                    payload: Sends::encode(sends),
                })
            })
            .collect()
    }

    pub(crate) fn release_unsent(&self, payment: &Payment) {
        let mut pending = self.pending.write();
        for source in &payment.sources {
            if let Some(sends) = pending.get_mut(&source.address_id) {
                sends.retain(|send| send.is_sent() || send.payment != *payment);
            }
        }
    }

    /// Releases `finished` under `address_id` only. Other sources keep their copies.
    pub(crate) async fn settle(
        &self,
        address_id: i64,
        finished: &[Payment],
    ) -> Result<(), ZcashError> {
        if let Some(sends) = self.pending.write().get_mut(&address_id) {
            sends.retain(|send| !finished.contains(&send.payment));
        }
        self.ensure_readable()?;
        let sent: Vec<StoredSend> = self
            .pending
            .read()
            .get(&address_id)
            .into_iter()
            .flatten()
            .filter(|send| send.is_sent())
            .filter_map(StoredSend::of)
            .collect();
        self.persist(address_id, sent).await
    }

    fn update(
        &self,
        payment: &Payment,
        mut change: impl FnMut(&mut Pending) -> Result<(), ZcashError>,
    ) -> Result<(), ZcashError> {
        let mut pending = self.pending.write();
        let mut is_held = false;
        for source in &payment.sources {
            for send in pending
                .get_mut(&source.address_id)
                .into_iter()
                .flatten()
                .filter(|send| send.payment == *payment)
            {
                change(send)?;
                is_held = true;
            }
        }
        if is_held {
            Ok(())
        } else {
            Err(ZcashError::Invalid("Build the Zcash payment again before signing."))
        }
    }

    async fn persist(&self, address_id: i64, pending: Vec<StoredSend>) -> Result<(), ZcashError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.reserve(scope, ReservationSlot::ZcashSends, Sends::encode(pending)).await?;
        Ok(())
    }
}

fn scopes(address_ids: &[i64]) -> Vec<CursorScope> {
    address_ids.iter().copied().map(CursorScope::Address).collect()
}

fn restore(
    scans: &[ScanAdvance],
    rows: &[HeldReservation],
) -> Result<BTreeMap<i64, Vec<Pending>>, ZcashError> {
    for row in scans {
        row.cursor.with_bytes(Cursor::decode)?;
    }
    let mut restored = BTreeMap::new();
    for row in rows {
        let address_id = row
            .scope
            .address_id()
            .ok_or(ZcashError::Internal("a stored Zcash send belongs to no address"))?;
        let sends = row.payload.with_bytes(|bytes| Sends::decode(bytes, address_id))?;
        restored.insert(address_id, sends);
    }
    Ok(restored)
}
