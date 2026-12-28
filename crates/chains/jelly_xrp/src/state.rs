use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use jelly_core::{
    CursorBytes, CursorScope, CursorStore, FirstAttempts, HeldReservation, HeldSend, RawTx,
    ReservationSlot, ScanAdvance, ScanStream, SendStage, SignedTx, TxId,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::client::Ledger;
use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::XrpError;
use crate::node::NewestLedger;
use crate::payload::{Payment, SendKind};
use crate::sign;
use crate::watched::Watched;

const TARGET: &str = "jelly::xrp::state";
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

    fn decode(bytes: &[u8]) -> Result<Option<HeldSend<Payment>>, XrpError> {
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
        let signed = SignedTx { raw: RawTx::from_bytes(raw), txid: TxId::new(CHAIN, hash) };
        Ok(Some(HeldSend { payment, stage: SendStage::Sent(signed) }))
    }
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    /// Held from a send's stored row through its mark in memory, since a pass settles beside it.
    write: AsyncMutex<()>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, HeldSend<Payment>>>,
    /// Where the next pass begins.
    next_address_id: AtomicI64,
    balance_ledgers: Mutex<BTreeMap<i64, NewestLedger>>,
    /// How far this run read histories whose start no server keeps.
    recent: Mutex<BTreeMap<i64, Cursor>>,
    landed: Mutex<BTreeSet<String>>,
    pub(crate) first_attempts: FirstAttempts,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            cursors,
            write: AsyncMutex::new(()),
            is_blocked: AtomicBool::new(false),
            pending: RwLock::new(BTreeMap::new()),
            next_address_id: AtomicI64::new(0),
            balance_ledgers: Mutex::default(),
            recent: Mutex::default(),
            landed: Mutex::default(),
            first_attempts: FirstAttempts::default(),
        }
    }

    pub(crate) fn begin_next_at(&self, address_id: i64) {
        self.next_address_id.store(address_id, Ordering::Relaxed);
    }

    pub(crate) fn is_next(&self, address_id: i64) -> bool {
        self.next_address_id.load(Ordering::Relaxed) == address_id
    }

    pub(crate) fn ensure_readable(&self) -> Result<(), XrpError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(XrpError::Internal("stored xrp state is unreadable"));
        }
        Ok(())
    }

    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), XrpError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let _writing = self.write.lock().await;
        let rows = self.cursors.load_reservations(&scopes, &[ReservationSlot::XrpSends]).await?;
        let restored =
            restore(&rows).inspect_err(|_| self.is_blocked.store(true, Ordering::Release))?;
        let mut pending = self.pending.write();
        for (address_id, stored) in restored {
            pending.entry(address_id).or_insert(stored);
        }
        Ok(())
    }

    pub(crate) fn retain(&self, address_ids: &[i64]) {
        self.pending.write().retain(|address_id, _| address_ids.contains(address_id));
    }

    pub(crate) async fn cursors(
        &self,
        watched: &[Watched],
    ) -> Result<BTreeMap<i64, Cursor>, XrpError> {
        let scopes: Vec<CursorScope> =
            watched.iter().map(|entry| CursorScope::Address(entry.address_id)).collect();
        let stored = self.cursors.load_scans(&scopes, &[ScanStream::XrpTransactions]).await?;
        let read = |row: ScanAdvance| {
            let address_id = row.scope.address_id()?;
            let cursor = row.cursor.with_bytes(Cursor::decode).unwrap_or_else(|error| {
                tracing::warn!(target: TARGET, address_id, %error, "this address is walked again");
                Cursor::default()
            });
            Some((address_id, cursor))
        };
        Ok(stored.into_iter().filter_map(read).collect())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), XrpError> {
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::XrpTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn take_recent(&self, address_id: i64) -> Option<Cursor> {
        self.recent.lock().remove(&address_id)
    }

    pub(crate) fn keep_recent(&self, address_id: i64, cursor: Cursor) {
        self.recent.lock().insert(address_id, cursor);
    }

    pub(crate) fn held(&self, address_id: i64) -> Option<HeldSend<Payment>> {
        self.pending.read().get(&address_id).cloned()
    }

    pub(crate) fn is_held(&self, address_id: i64) -> bool {
        self.pending.read().contains_key(&address_id)
    }

    pub(crate) fn awaited(&self, address_id: i64, hash: &str) -> Option<Payment> {
        self.held(address_id)
            .filter(|entry| {
                matches!(&entry.stage, SendStage::Sent(signed) if signed.txid.value() == hash)
            })
            .map(|entry| entry.payment)
    }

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

    pub(crate) fn hold(&self, address_id: i64, payment: Payment) -> Result<(), XrpError> {
        let mut pending = self.pending.write();
        if pending.get(&address_id).is_some_and(HeldSend::is_sent) {
            return Err(XrpError::Busy);
        }
        pending.insert(address_id, HeldSend { payment, stage: SendStage::Built });
        Ok(())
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
            .ok_or(XrpError::Expired)?;
        if entry.is_sent() {
            return Err(XrpError::Busy);
        }
        entry.stage = SendStage::Signed(signed.clone());
        Ok(())
    }

    /// Persists before returning, so a failed write keeps the payment from leaving.
    pub(crate) async fn mark_sent(&self, tx: &SignedTx) -> Result<SendKind, XrpError> {
        self.ensure_readable()?;
        if tx.chain() != CHAIN || sign::txid(tx.raw.as_bytes()) != tx.txid.value() {
            return Err(XrpError::Invalid("The signed XRP payment is not valid."));
        }
        let _writing = self.write.lock().await;
        let (address_id, payment, signed) = self
            .pending
            .read()
            .iter()
            .find_map(|(address_id, entry)| {
                let signed = entry.signed().filter(|signed| signed.txid == tx.txid)?;
                Some((*address_id, entry.payment.clone(), signed.clone()))
            })
            .ok_or(XrpError::Expired)?;
        if let Err(error) = self.persist_sent(address_id, &payment, &signed).await {
            self.release_unsent(&payment);
            return Err(error);
        }
        let kind = payment.kind;
        self.pending
            .write()
            .insert(address_id, HeldSend { payment, stage: SendStage::Sent(signed) });
        Ok(kind)
    }

    pub(crate) fn unsent(&self, tx: &SignedTx) -> Option<Payment> {
        let pending = self.pending.read();
        let mut unsent = pending.values().filter(|entry| !entry.is_sent());
        let is_same = |entry: &&HeldSend<Payment>| {
            entry.signed().is_some_and(|signed| signed.txid == tx.txid)
        };
        unsent.find(is_same).map(|entry| entry.payment.clone())
    }

    pub(crate) fn has_left(&self, tx: &SignedTx) -> bool {
        let hash = tx.txid.value();
        self.landed.lock().contains(hash)
            || self.pending.read().values().any(
                |entry| matches!(&entry.stage, SendStage::Sent(sent) if sent.txid.value() == hash),
            )
    }

    /// Call only for a first attempt no endpoint was offered. If the write fails the payment stays
    /// followed, since the stored one would go out after a restart.
    pub(crate) async fn withdraw(&self, tx: &SignedTx) -> Result<(), XrpError> {
        let held = self.pending.read().iter().find_map(|(address_id, entry)| {
            entry.signed().is_some_and(|signed| signed.txid == tx.txid).then_some(*address_id)
        });
        match held {
            Some(address_id) => self.settle(address_id).await,
            None => Ok(()),
        }
    }

    pub(crate) fn release_unsent(&self, payment: &Payment) {
        self.pending.write().retain(|_, entry| entry.is_sent() || entry.payment != *payment);
    }

    async fn persist_sent(
        &self,
        address_id: i64,
        payment: &Payment,
        signed: &SignedTx,
    ) -> Result<(), XrpError> {
        let sent = StoredSend {
            payment: payment.clone(),
            hash: signed.txid.value().to_owned(),
            blob: hex::encode_upper(signed.raw.as_bytes()),
        };
        self.persist(address_id, Some(sent)).await
    }

    async fn persist(&self, address_id: i64, pending: Option<StoredSend>) -> Result<(), XrpError> {
        self.ensure_readable()?;
        let scope = CursorScope::Address(address_id);
        self.cursors.reserve(scope, ReservationSlot::XrpSends, Sends::encode(pending)).await?;
        Ok(())
    }

    pub(crate) async fn settle_landed(&self, address_id: i64, hash: &str) -> Result<(), XrpError> {
        self.landed.lock().insert(hash.to_owned());
        self.settle(address_id).await
    }

    pub(crate) async fn settle(&self, address_id: i64) -> Result<(), XrpError> {
        let _writing = self.write.lock().await;
        self.persist(address_id, None).await?;
        self.pending.write().remove(&address_id);
        Ok(())
    }
}

fn restore(rows: &[HeldReservation]) -> Result<BTreeMap<i64, HeldSend<Payment>>, XrpError> {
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
