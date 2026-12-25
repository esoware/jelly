use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jelly_core::{
    CursorBytes, CursorScope, CursorStore, HeldReservation, ReservationSlot, ScanAdvance,
    ScanStream, SignedTx,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::client::Ledger;
use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::XrpError;
use crate::node::NewestLedger;
use crate::payload::Payment;
use crate::pending::{Pending, SignedBlob, Stage};
use crate::sign;

const MISMATCH: XrpError = XrpError::Internal("a stored XRP send does not match its hash");
const SENDS_VERSION: u8 = 1;

/// Stored in the `xrp.sends` reservation, so the field names are a disk format.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSend {
    payment: Payment,
    hash: String,
    blob: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sends {
    version: u8,
    #[serde(deserialize_with = "Option::deserialize")]
    pending: Option<StoredSend>,
}

impl Sends {
    fn encode(pending: Option<StoredSend>) -> CursorBytes {
        let bytes = serde_json::to_vec(&Self { version: SENDS_VERSION, pending })
            .expect("a send serializes");
        CursorBytes::new(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Option<Pending>, XrpError> {
        let wire: Self = serde_json::from_slice(bytes)
            .map_err(|_| XrpError::Internal("a stored XRP send is not readable"))?;
        if wire.version != SENDS_VERSION {
            return Err(XrpError::Internal("stored xrp sends have an unsupported format"));
        }
        let Some(StoredSend { payment, hash, blob }) = wire.pending else {
            return Ok(None);
        };
        payment.validate()?;
        let raw = hex::decode(&blob).map_err(|_| MISMATCH)?;
        if sign::txid(&raw) != hash {
            return Err(MISMATCH);
        }
        Ok(Some(Pending { payment, stage: Stage::Sent(SignedBlob { hash, blob }) }))
    }
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, Pending>>,
    /// The ledger each address's balance was last read at.
    balance_ledgers: Mutex<BTreeMap<i64, NewestLedger>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            cursors,
            is_blocked: AtomicBool::new(false),
            pending: RwLock::new(BTreeMap::new()),
            balance_ledgers: Mutex::default(),
        }
    }

    fn block_spending(&self) {
        self.is_blocked.store(true, Ordering::Release);
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), XrpError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(XrpError::Internal("stored xrp state is unreadable"));
        }
        Ok(())
    }

    pub(crate) async fn load(&self, address_ids: &[i64], admitted: &[i64]) -> Result<(), XrpError> {
        self.ensure_readable()?;
        let scans = if admitted.is_empty() {
            Vec::new()
        } else {
            self.cursors.load_scans(&scopes(admitted), &[ScanStream::XrpTransactions]).await?
        };
        let rows = self
            .cursors
            .load_reservations(&scopes(address_ids), &[ReservationSlot::XrpSends])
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

    pub(crate) async fn cursor(&self, address_id: i64) -> Result<Cursor, XrpError> {
        let stored = self
            .cursors
            .load_scan(CursorScope::Address(address_id), ScanStream::XrpTransactions)
            .await?;
        let cursor = stored
            .map(|stored| stored.with_bytes(Cursor::decode).inspect_err(|_| self.block_spending()))
            .transpose()?;
        Ok(cursor.unwrap_or_default())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), XrpError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::XrpTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn held(&self, address_id: i64) -> Option<Pending> {
        self.pending.read().get(&address_id).cloned()
    }

    pub(crate) fn is_held(&self, address_id: i64) -> bool {
        self.pending.read().contains_key(&address_id)
    }

    pub(crate) fn awaited(&self, address_id: i64, hash: &str) -> Option<Payment> {
        self.held(address_id)
            .filter(|entry| matches!(&entry.stage, Stage::Sent(signed) if signed.hash == hash))
            .map(|entry| entry.payment)
    }

    /// False if the address's balance was already read at a newer ledger.
    pub(crate) fn admit_balance(
        &self,
        address_id: i64,
        ledger: &Ledger,
        now_unix_secs: i64,
    ) -> bool {
        self.balance_ledgers.lock().entry(address_id).or_default().admit(
            ledger.seq.into(),
            ledger.close_time,
            now_unix_secs,
        )
    }

    pub(crate) fn hold(&self, address_id: i64, payment: Payment) {
        self.pending.write().insert(address_id, Pending { payment, stage: Stage::Built });
    }

    pub(crate) fn attach_signed(
        &self,
        payment: &Payment,
        signed: &SignedTx,
    ) -> Result<(), XrpError> {
        let mut pending = self.pending.write();
        let entry = pending
            .values_mut()
            .find(|entry| entry.payment == *payment)
            .ok_or(XrpError::Invalid("Build the XRP payment again before signing."))?;
        if entry.is_sent() {
            return Err(XrpError::Busy);
        }
        entry.stage = Stage::Signed(SignedBlob::from(signed));
        Ok(())
    }

    /// Persists before returning the blob, so a failed write keeps the payment from leaving and
    /// releases it.
    pub(crate) async fn mark_sent(&self, tx: &SignedTx) -> Result<String, XrpError> {
        self.ensure_readable()?;
        let invalid = XrpError::Invalid("The signed XRP payment is not valid.");
        if tx.chain() != CHAIN || sign::txid(tx.raw.as_bytes()) != tx.txid.value() {
            return Err(invalid);
        }
        let presented = SignedBlob::from(tx);
        let (address_id, payment, signed) = self
            .pending
            .read()
            .iter()
            .find_map(|(address_id, entry)| {
                let signed = entry.signed().filter(|signed| signed.hash == presented.hash)?;
                Some((*address_id, entry.payment.clone(), signed.clone()))
            })
            .ok_or(XrpError::Invalid("Build the XRP payment again before sending."))?;
        if signed.blob != presented.blob {
            return Err(invalid);
        }
        if let Err(error) = self.persist_sent(address_id, &payment, &signed).await {
            self.release_unsent(&payment);
            return Err(error);
        }
        self.pending.write().insert(address_id, Pending { payment, stage: Stage::Sent(signed) });
        Ok(presented.blob)
    }

    pub(crate) fn release(&self, address_id: i64) {
        self.pending.write().remove(&address_id);
    }

    pub(crate) fn release_unsent(&self, payment: &Payment) {
        self.pending.write().retain(|_, entry| entry.is_sent() || entry.payment != *payment);
    }

    pub(crate) async fn persist_sent(
        &self,
        address_id: i64,
        payment: &Payment,
        signed: &SignedBlob,
    ) -> Result<(), XrpError> {
        let sent = StoredSend {
            payment: payment.clone(),
            hash: signed.hash.clone(),
            blob: signed.blob.clone(),
        };
        self.persist(address_id, Some(sent)).await
    }

    async fn persist(&self, address_id: i64, pending: Option<StoredSend>) -> Result<(), XrpError> {
        self.ensure_readable()?;
        let scope = CursorScope::Address(address_id);
        self.cursors.reserve(scope, ReservationSlot::XrpSends, Sends::encode(pending)).await?;
        Ok(())
    }

    pub(crate) async fn settle(&self, address_id: i64) -> Result<(), XrpError> {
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
) -> Result<BTreeMap<i64, Pending>, XrpError> {
    for row in scans {
        row.cursor.with_bytes(Cursor::decode)?;
    }
    let mut restored = BTreeMap::new();
    for row in rows {
        let address_id = row
            .scope
            .address_id()
            .ok_or(XrpError::Internal("a stored XRP send belongs to no address"))?;
        if let Some(pending) = row.payload.with_bytes(Sends::decode)? {
            restored.insert(address_id, pending);
        }
    }
    Ok(restored)
}
