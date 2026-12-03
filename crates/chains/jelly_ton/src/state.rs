use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    Clock, CursorBytes, CursorScope, CursorStore, HeldReservation, ReservationSlot, ScanAdvance,
    ScanStream, SignedTx,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::TonError;
use crate::payload::Payment;
use crate::sign;

const SENDS_VERSION: u8 = 1;

#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub(crate) payment: Payment,
    pub(crate) stage: Stage,
}

#[derive(Debug, Clone)]
pub(crate) enum Stage {
    Built,
    Signed(SignedBoc),
    Sent(SignedBoc),
}

#[derive(Debug, Clone)]
pub(crate) struct SignedBoc {
    pub(crate) hash: String,
    pub(crate) boc: String,
}

impl From<&SignedTx> for SignedBoc {
    fn from(tx: &SignedTx) -> Self {
        Self { hash: tx.txid.value().to_owned(), boc: STANDARD.encode(tx.raw.as_bytes()) }
    }
}

impl Pending {
    const fn signed(&self) -> Option<&SignedBoc> {
        match &self.stage {
            Stage::Built => None,
            Stage::Signed(signed) | Stage::Sent(signed) => Some(signed),
        }
    }

    const fn is_sent(&self) -> bool {
        matches!(self.stage, Stage::Sent(_))
    }
}

/// Stored in the `ton.sends` reservation, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSend {
    payment: Payment,
    hash: String,
    boc: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sends {
    version: u8,
    #[serde(deserialize_with = "Option::deserialize")]
    pending: Option<StoredSend>,
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, Pending>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self { cursors, is_blocked: AtomicBool::new(false), pending: RwLock::new(BTreeMap::new()) }
    }

    fn block_spending(&self) {
        self.is_blocked.store(true, Ordering::Release);
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), TonError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(TonError::Internal("stored ton state is unreadable"));
        }
        Ok(())
    }

    pub(crate) async fn load(&self, address_ids: &[i64], admitted: &[i64]) -> Result<(), TonError> {
        self.ensure_readable()?;
        let scans = if admitted.is_empty() {
            Vec::new()
        } else {
            self.cursors.load_scans(&scopes(admitted), &[ScanStream::TonTransactions]).await?
        };
        let rows = self
            .cursors
            .load_reservations(&scopes(address_ids), &[ReservationSlot::TonSends])
            .await?;
        let restored = restore(&scans, &rows).inspect_err(|_| self.block_spending())?;
        let mut pending = self.pending.write();
        for (address_id, stored) in restored {
            if admitted.contains(&address_id) {
                pending.entry(address_id).or_insert(stored);
            }
        }
        Ok(())
    }

    pub(crate) async fn cursor(&self, address_id: i64) -> Result<Cursor, TonError> {
        let stored = self
            .cursors
            .load_scan(CursorScope::Address(address_id), ScanStream::TonTransactions)
            .await?;
        let cursor = stored
            .map(|stored| stored.with_bytes(Cursor::decode).inspect_err(|_| self.block_spending()))
            .transpose()?;
        Ok(cursor.unwrap_or_default())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), TonError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::TonTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn held(&self, address_id: i64) -> Option<Pending> {
        self.pending.read().get(&address_id).cloned()
    }

    pub(crate) fn is_held(&self, address_id: i64) -> bool {
        self.pending.read().contains_key(&address_id)
    }

    /// The walk reaches back to this lt to see the sent payment settle.
    pub(crate) fn sent_floor(&self, address_id: i64) -> Option<u64> {
        self.pending
            .read()
            .get(&address_id)
            .filter(|pending| pending.is_sent())
            .map(|pending| pending.payment.before_lt)
    }

    pub(crate) fn is_settled_by(&self, address_id: i64, txid: &str) -> bool {
        self.pending
            .read()
            .get(&address_id)
            .is_some_and(|pending| matches!(&pending.stage, Stage::Sent(sent) if sent.hash == txid))
    }

    pub(crate) fn hold(&self, address_id: i64, payment: Payment) {
        self.pending.write().insert(address_id, Pending { payment, stage: Stage::Built });
    }

    pub(crate) fn attach_signed(
        &self,
        payment: &Payment,
        signed: &SignedTx,
    ) -> Result<(), TonError> {
        let mut pending = self.pending.write();
        let entry = pending
            .values_mut()
            .find(|entry| entry.payment == *payment)
            .ok_or(TonError::Invalid("Build the TON payment again before signing."))?;
        if entry.is_sent() {
            return Err(TonError::Busy);
        }
        entry.stage = Stage::Signed(SignedBoc::from(signed));
        Ok(())
    }

    /// Persists before returning the BOC, so a failed write keeps the payment from leaving.
    pub(crate) async fn mark_sent(
        &self,
        tx: &SignedTx,
        clock: &dyn Clock,
    ) -> Result<String, TonError> {
        self.ensure_readable()?;
        let invalid = TonError::Invalid("The signed TON payment is not valid.");
        if tx.chain() != CHAIN {
            return Err(invalid);
        }
        let presented = SignedBoc::from(tx);
        let (address_id, payment, signed) = self
            .pending
            .read()
            .iter()
            .find_map(|(address_id, entry)| {
                let signed = entry.signed().filter(|signed| signed.hash == presented.hash)?;
                Some((*address_id, entry.payment.clone(), signed.clone()))
            })
            .ok_or(TonError::Invalid("Build the TON payment again before sending."))?;
        if signed.boc != presented.boc {
            return Err(invalid);
        }
        payment.ensure_unexpired(clock)?;
        payment.validate()?;
        sign::verify(&payment, &signed)?;
        self.persist_sent(address_id, &payment, &signed).await?;
        self.pending.write().insert(address_id, Pending { payment, stage: Stage::Sent(signed) });
        Ok(presented.boc)
    }

    pub(crate) fn release_unsent(&self, payment: &Payment) {
        self.pending.write().retain(|_, entry| entry.is_sent() || entry.payment != *payment);
    }

    pub(crate) async fn persist_sent(
        &self,
        address_id: i64,
        payment: &Payment,
        signed: &SignedBoc,
    ) -> Result<(), TonError> {
        let sent = StoredSend {
            payment: payment.clone(),
            hash: signed.hash.clone(),
            boc: signed.boc.clone(),
        };
        self.persist(address_id, Some(sent)).await
    }

    async fn persist(&self, address_id: i64, pending: Option<StoredSend>) -> Result<(), TonError> {
        self.ensure_readable()?;
        let bytes = serde_json::to_vec(&Sends { version: SENDS_VERSION, pending })
            .expect("a send serializes");
        self.cursors
            .reserve(
                CursorScope::Address(address_id),
                ReservationSlot::TonSends,
                CursorBytes::new(bytes),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn settle(&self, address_id: i64) -> Result<(), TonError> {
        self.persist(address_id, None).await?;
        self.pending.write().remove(&address_id);
        Ok(())
    }
}

fn scopes(address_ids: &[i64]) -> Vec<CursorScope> {
    address_ids.iter().copied().map(CursorScope::Address).collect()
}

fn restore(
    scans: &[ScanAdvance],
    rows: &[HeldReservation],
) -> Result<BTreeMap<i64, Pending>, TonError> {
    for row in scans {
        row.cursor.with_bytes(Cursor::decode)?;
    }
    let mut restored = BTreeMap::new();
    for row in rows {
        let address_id = row
            .scope
            .address_id()
            .ok_or(TonError::Internal("a stored TON send belongs to no address"))?;
        let wire: Sends = row
            .payload
            .with_bytes(|bytes| serde_json::from_slice(bytes))
            .map_err(|_| TonError::Internal("a stored TON send is not readable"))?;
        if wire.version != SENDS_VERSION {
            return Err(TonError::Internal("stored ton sends have an unsupported format"));
        }
        if let Some(StoredSend { payment, hash, boc }) = wire.pending {
            payment.validate()?;
            let signed = SignedBoc { hash, boc };
            sign::verify(&payment, &signed)?;
            restored.insert(address_id, Pending { payment, stage: Stage::Sent(signed) });
        }
    }
    Ok(restored)
}
