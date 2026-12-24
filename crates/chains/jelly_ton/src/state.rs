use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use jelly_core::{
    AssetId, Clock, CursorBytes, CursorScope, CursorStore, CustomToken, HeldReservation,
    ReservationSlot, ScanAdvance, ScanStream, SignedTx, Token,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::error::TonError;
use crate::jetton::LISTED;
use crate::payload::Payment;
use crate::pending::{Pending, SignedBoc, Stage};
use crate::sign;

const SENDS_VERSION: u8 = 1;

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

impl Sends {
    fn encode(pending: Option<StoredSend>) -> CursorBytes {
        let bytes = serde_json::to_vec(&Self { version: SENDS_VERSION, pending })
            .expect("a send serializes");
        CursorBytes::new(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Option<Pending>, TonError> {
        let wire: Self = serde_json::from_slice(bytes)
            .map_err(|_| TonError::Internal("a stored TON send is not readable"))?;
        if wire.version != SENDS_VERSION {
            return Err(TonError::Internal("stored ton sends have an unsupported format"));
        }
        let Some(StoredSend { payment, hash, boc }) = wire.pending else {
            return Ok(None);
        };
        payment.validate()?;
        let signed = SignedBoc { hash, boc };
        sign::verify(&payment, &signed)?;
        Ok(Some(Pending { payment, stage: Stage::Sent(signed) }))
    }
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    custom: Vec<CustomToken>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, Pending>>,
    passes: AtomicUsize,
    /// Whether the last pass to reach each address read all of it.
    read: Mutex<BTreeMap<i64, bool>>,
    asked: Mutex<BTreeSet<(i64, Token)>>,
    landed: Mutex<BTreeSet<String>>,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, custom: Vec<CustomToken>) -> Self {
        Self {
            cursors,
            custom,
            is_blocked: AtomicBool::new(false),
            pending: RwLock::new(BTreeMap::new()),
            passes: AtomicUsize::new(0),
            read: Mutex::default(),
            asked: Mutex::default(),
            landed: Mutex::default(),
        }
    }

    /// Each pass starts one further on, so one that runs out of time doesn't always leave out the
    /// same addresses and jettons.
    pub(crate) fn begin_pass(&self) -> usize {
        self.passes.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn mark_read(&self, address_id: i64, is_read: bool) {
        self.read.lock().insert(address_id, is_read);
    }

    pub(crate) fn is_read(&self, address_id: i64) -> bool {
        self.read.lock().get(&address_id).copied().unwrap_or(false)
    }

    /// Whether the jetton's wallet is still to be asked for since the start.
    pub(crate) fn ask_once(&self, address_id: i64, token: Token) -> bool {
        self.asked.lock().insert((address_id, token))
    }

    pub(crate) fn ask_again(&self, address_id: i64, token: Token) {
        self.asked.lock().remove(&(address_id, token));
    }

    pub(crate) fn tokens(&self) -> impl Iterator<Item = Token> {
        let listed = LISTED.into_iter().map(Token::Listed);
        listed.chain(self.custom.iter().copied().map(Token::Custom))
    }

    pub(crate) fn jetton_of(&self, asset: AssetId) -> Result<Option<Token>, TonError> {
        match asset {
            AssetId::Native(CHAIN) => Ok(None),
            AssetId::Token(token) if self.tokens().any(|carried| carried == token) => {
                Ok(Some(token))
            }
            AssetId::Native(_) | AssetId::Token(_) => {
                Err(TonError::Invalid("Choose an asset on TON."))
            }
        }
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
        let mut cursor = cursor.unwrap_or_default();
        cursor.keep(&self.custom);
        Ok(cursor)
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

    pub(crate) fn sent_as(&self, address_id: i64, txid: &str) -> Option<Payment> {
        self.pending
            .read()
            .get(&address_id)
            .filter(|pending| matches!(&pending.stage, Stage::Sent(sent) if sent.hash == txid))
            .map(|pending| pending.payment.clone())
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
        const INVALID: TonError = TonError::Invalid("The signed TON payment is not valid.");
        self.ensure_readable()?;
        if tx.chain() != CHAIN {
            return Err(INVALID);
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
        let reserved = async {
            if signed.boc != presented.boc {
                return Err(INVALID);
            }
            payment.ensure_unexpired(clock)?;
            payment.validate()?;
            sign::verify(&payment, &signed)?;
            self.persist_sent(address_id, &payment, &signed).await
        };
        if let Err(error) = reserved.await {
            // It never left, so it can't hold its address, and a write that landed after all
            // must not send it at the next start.
            if !self.has_left(tx) {
                let _ = self.persist(address_id, None).await;
                self.release_unsent(&payment);
            }
            return Err(error);
        }
        self.pending.write().insert(address_id, Pending { payment, stage: Stage::Sent(signed) });
        Ok(presented.boc)
    }

    /// Whether a node may have taken `tx` in an earlier attempt.
    pub(crate) fn has_left(&self, tx: &SignedTx) -> bool {
        let hash = tx.txid.value();
        self.landed.lock().contains(hash)
            || self
                .pending
                .read()
                .values()
                .any(|entry| matches!(&entry.stage, Stage::Sent(sent) if sent.hash == hash))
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
        let scope = CursorScope::Address(address_id);
        self.cursors.reserve(scope, ReservationSlot::TonSends, Sends::encode(pending)).await?;
        Ok(())
    }

    pub(crate) async fn settle_landed(&self, address_id: i64, txid: &str) -> Result<(), TonError> {
        self.landed.lock().insert(txid.to_owned());
        self.settle(address_id).await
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
        if let Some(pending) = row.payload.with_bytes(Sends::decode)? {
            restored.insert(address_id, pending);
        }
    }
    Ok(restored)
}
