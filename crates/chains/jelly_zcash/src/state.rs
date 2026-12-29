use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jelly_core::{
    CursorBytes, CursorScope, CursorStore, HeldReservation, HeldSend, RawTx, ReservationSlot,
    ScanStream, SendStage, SignedTx, TxId,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::ZcashError;
use crate::payload::Payment;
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
    fn of(send: &HeldSend<Payment>) -> Option<Self> {
        let signed = send.signed()?;
        Some(Self {
            payment: send.payment.clone(),
            txid: signed.txid.value().to_owned(),
            raw_hex: hex::encode(signed.raw.as_bytes()),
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

    fn decode(bytes: &[u8], address_id: i64) -> Result<Vec<HeldSend<Payment>>, ZcashError> {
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
            let raw = hex::decode(raw_hex).map_err(|_| MISMATCH)?;
            let tx = sign::decode(&raw).map_err(|_| MISMATCH)?;
            if !sign::matches_payment(&tx, &payment) || tx.txid().to_string() != txid {
                return Err(MISMATCH);
            }
            let signed = SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, txid) };
            sends.push(HeldSend { payment, stage: SendStage::Sent(signed) });
        }
        Ok(sends)
    }
}

/// Once a stored send proves unreadable, every send is refused.
#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, Vec<HeldSend<Payment>>>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self { cursors, is_blocked: AtomicBool::new(false), pending: RwLock::new(BTreeMap::new()) }
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), ZcashError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(ZcashError::Internal("stored zcash state is unreadable"));
        }
        Ok(())
    }

    /// `admitted` are the addresses new to the watch set.
    pub(crate) async fn load(
        &self,
        address_ids: &[i64],
        admitted: &[i64],
    ) -> Result<(), ZcashError> {
        self.ensure_readable()?;
        let rows = if admitted.is_empty() {
            Vec::new()
        } else {
            let scopes: Vec<_> = admitted.iter().copied().map(CursorScope::Address).collect();
            self.cursors.load_reservations(&scopes, &[ReservationSlot::ZcashSends]).await?
        };
        let restored =
            restore(&rows).inspect_err(|_| self.is_blocked.store(true, Ordering::Release))?;
        let mut pending = self.pending.write();
        pending.retain(|address_id, _| address_ids.contains(address_id));
        for (address_id, stored) in restored {
            pending.entry(address_id).or_default().extend(stored);
        }
        Ok(())
    }

    /// An unreadable history is read again from its start.
    pub(crate) async fn cursor(&self, address_id: i64) -> Result<Cursor, ZcashError> {
        let stored = self
            .cursors
            .load_scan(CursorScope::Address(address_id), ScanStream::ZcashTransactions)
            .await?;
        let cursor = stored.and_then(|stored| stored.with_bytes(Cursor::decode).ok());
        Ok(cursor.unwrap_or_default())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), ZcashError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::ZcashTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn held(&self, address_id: i64) -> Vec<HeldSend<Payment>> {
        self.pending.read().get(&address_id).cloned().unwrap_or_default()
    }

    pub(crate) fn is_reserved(&self, txid: &str, index: u32) -> bool {
        self.pending.read().values().flatten().any(|send| {
            send.payment.inputs.iter().any(|coin| coin.txid == txid && coin.index == index)
        })
    }

    pub(crate) fn sent_to(&self, address_id: i64, txid: &str) -> Option<String> {
        self.held(address_id)
            .into_iter()
            .find(|send| send.signed().is_some_and(|signed| signed.txid.value() == txid))
            .map(|send| send.payment.to)
    }

    pub(crate) fn is_own_send(&self, txid: &str) -> bool {
        self.pending.read().values().flatten().any(|send| {
            send.is_sent() && send.signed().is_some_and(|signed| signed.txid.value() == txid)
        })
    }

    /// A multi-source payment is held under each source, so every source's coins stay
    /// reserved whichever state is read first.
    pub(crate) fn hold(&self, payment: &Payment) {
        let mut pending = self.pending.write();
        for source in &payment.sources {
            pending
                .entry(source.address_id)
                .or_default()
                .push(HeldSend { payment: payment.clone(), stage: SendStage::Built });
        }
    }

    pub(crate) fn attach_signed(
        &self,
        payment: &Payment,
        signed: &SignedTx,
    ) -> Result<(), ZcashError> {
        self.update(payment, |send| {
            if send.is_sent() {
                return Err(ZcashError::Invalid("This Zcash payment has already been submitted."));
            }
            send.stage = SendStage::Signed(signed.clone());
            Ok(())
        })
    }

    pub(crate) fn signed_payment(&self, signed: &SignedTx) -> Result<Payment, ZcashError> {
        self.pending
            .read()
            .values()
            .flatten()
            .find(|send| send.signed() == Some(signed))
            .map(|send| send.payment.clone())
            .ok_or(ZcashError::Expired)
    }

    /// Stores before marking, so a failed write keeps the payment from being broadcast.
    pub(crate) async fn mark_sent(&self, payment: &Payment) -> Result<(), ZcashError> {
        self.ensure_readable()?;
        let reservations =
            self.reservations(payment, |send| send.is_sent() || send.payment == *payment)?;
        if let Err(error) = self.cursors.reserve_all(reservations).await {
            // The failed write may have landed, and must not send the payment at the next start.
            let _ = self.cursors.reserve_all(self.reservations(payment, HeldSend::is_sent)?).await;
            return Err(error.into());
        }
        self.update(payment, |send| {
            let signed = send.signed().cloned().ok_or(NOT_SIGNED)?;
            send.stage = SendStage::Sent(signed);
            Ok(())
        })
        .map_err(|_| ZcashError::Internal("a Zcash send is no longer pending"))
    }

    /// Call only when no endpoint can have read the payment, in any attempt. Stores before
    /// releasing, so a failed write leaves its coins held.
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
        is_stored: impl Fn(&HeldSend<Payment>) -> bool,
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

    /// Releases `finished` under `address_id` only. Other sources keep their copies. Stores before
    /// releasing, because a refused write can mean that the last row of a payment was lost, and
    /// only a payment still held is reported again.
    pub(crate) async fn settle(
        &self,
        address_id: i64,
        finished: &[Payment],
    ) -> Result<(), ZcashError> {
        self.ensure_readable()?;
        let sent: Vec<StoredSend> = self
            .pending
            .read()
            .get(&address_id)
            .into_iter()
            .flatten()
            .filter(|send| send.is_sent() && !finished.contains(&send.payment))
            .filter_map(StoredSend::of)
            .collect();
        let scope = CursorScope::Address(address_id);
        self.cursors.reserve(scope, ReservationSlot::ZcashSends, Sends::encode(sent)).await?;
        if let Some(sends) = self.pending.write().get_mut(&address_id) {
            sends.retain(|send| !finished.contains(&send.payment));
        }
        Ok(())
    }

    fn update(
        &self,
        payment: &Payment,
        mut change: impl FnMut(&mut HeldSend<Payment>) -> Result<(), ZcashError>,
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
        if is_held { Ok(()) } else { Err(ZcashError::Expired) }
    }
}

fn restore(rows: &[HeldReservation]) -> Result<BTreeMap<i64, Vec<HeldSend<Payment>>>, ZcashError> {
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
