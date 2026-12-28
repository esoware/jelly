use std::collections::{BTreeMap, BTreeSet};
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    AssetId, Clock, CursorBytes, CursorScope, CursorStore, CustomToken, FirstAttempts,
    HeldReservation, HeldSend, RawTx, ReservationSlot, ScanStream, SendStage, SignedTx, Token,
    TxId,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tonlib_core::types::TonAddress;

use crate::config::CHAIN;
use crate::cursor::{Cursor, Known};
use crate::error::TonError;
use crate::jetton::LISTED;
use crate::payload::Payment;
use crate::sign;
use crate::watched::Watched;

const TARGET: &str = "jelly::ton::state";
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

    fn decode(bytes: &[u8]) -> Result<Option<HeldSend<Payment>>, TonError> {
        const UNREADABLE: TonError = TonError::Internal("a stored TON send is not readable");
        let wire: Self = serde_json::from_slice(bytes).map_err(|_| UNREADABLE)?;
        if wire.version != SENDS_VERSION {
            return Err(TonError::Internal("stored ton sends have an unsupported format"));
        }
        let Some(StoredSend { payment, hash, boc }) = wire.pending else {
            return Ok(None);
        };
        payment.validate_stored()?;
        let raw = RawTx::from_bytes(STANDARD.decode(boc).map_err(|_| UNREADABLE)?);
        let signed = SignedTx { raw, txid: TxId::new(CHAIN, hash) };
        sign::verify_stored(&payment, &signed)?;
        Ok(Some(HeldSend { payment, stage: SendStage::Sent(signed) }))
    }
}

#[derive(Debug)]
pub(crate) struct States {
    cursors: Arc<dyn CursorStore>,
    /// Held from a send's stored row through its mark in memory, since a pass settles beside it.
    write: AsyncMutex<()>,
    custom: Vec<CustomToken>,
    is_blocked: AtomicBool,
    pending: RwLock<BTreeMap<i64, HeldSend<Payment>>>,
    /// What the last pass stored of each address. The engine takes a read of the stored cursor as
    /// the start of a pass, so a payment reads this instead.
    known: Mutex<BTreeMap<i64, Known>>,
    /// Where the next pass begins.
    next_address_id: AtomicI64,
    turns: Mutex<BTreeMap<i64, usize>>,
    /// Whether the last pass to reach each address read all of it.
    read: Mutex<BTreeMap<i64, bool>>,
    asked: Mutex<BTreeSet<(i64, Token)>>,
    /// Jetton wallets this run found never deployed.
    idle: Mutex<BTreeSet<(i64, String)>>,
    landed: Mutex<BTreeSet<String>>,
    pub(crate) first_attempts: FirstAttempts,
}

impl States {
    pub(crate) fn new(cursors: Arc<dyn CursorStore>, custom: Vec<CustomToken>) -> Self {
        Self {
            cursors,
            write: AsyncMutex::new(()),
            custom,
            is_blocked: AtomicBool::new(false),
            pending: RwLock::new(BTreeMap::new()),
            known: Mutex::default(),
            next_address_id: AtomicI64::new(0),
            turns: Mutex::default(),
            read: Mutex::default(),
            asked: Mutex::default(),
            idle: Mutex::default(),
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

    pub(crate) fn next_turn(&self, address_id: i64) -> usize {
        let mut turns = self.turns.lock();
        let turn = turns.entry(address_id).or_default();
        *turn = turn.wrapping_add(1);
        turn.wrapping_sub(1)
    }

    pub(crate) fn mark_read(&self, address_id: i64, is_read: bool) {
        self.read.lock().insert(address_id, is_read);
    }

    pub(crate) fn is_read(&self, address_id: i64) -> bool {
        self.read.lock().get(&address_id).copied().unwrap_or(false)
    }

    pub(crate) fn ask_once(&self, address_id: i64, token: Token) -> bool {
        self.asked.lock().insert((address_id, token))
    }

    pub(crate) fn ask_again(&self, address_id: i64, token: Token) {
        self.asked.lock().remove(&(address_id, token));
    }

    pub(crate) fn mark_idle(&self, address_id: i64, wallet: &TonAddress) {
        self.idle.lock().insert((address_id, wallet.to_hex()));
    }

    pub(crate) fn is_idle(&self, address_id: i64, wallet: &str) -> bool {
        self.idle.lock().contains(&(address_id, wallet.to_owned()))
    }

    pub(crate) fn wake(&self, address_id: i64, wallet: &TonAddress) {
        self.idle.lock().remove(&(address_id, wallet.to_hex()));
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

    pub(crate) fn ensure_readable(&self) -> Result<(), TonError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(TonError::Internal("stored ton state is unreadable"));
        }
        Ok(())
    }

    pub(crate) async fn load(&self, address_ids: &[i64]) -> Result<(), TonError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let _writing = self.write.lock().await;
        let rows = self.cursors.load_reservations(&scopes, &[ReservationSlot::TonSends]).await?;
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
    ) -> Result<BTreeMap<i64, Cursor>, TonError> {
        let scopes: Vec<CursorScope> =
            watched.iter().map(|entry| CursorScope::Address(entry.address_id)).collect();
        let stored = self.cursors.load_scans(&scopes, &[ScanStream::TonTransactions]).await?;
        let mut stored: BTreeMap<CursorScope, CursorBytes> =
            stored.into_iter().map(|row| (row.scope, row.cursor)).collect();
        let mut cursors = BTreeMap::new();
        for Watched { address_id, .. } in watched {
            let bytes = stored.remove(&CursorScope::Address(*address_id));
            let mut cursor = match bytes.map(|bytes| bytes.with_bytes(Cursor::decode)) {
                Some(Ok(cursor)) => cursor,
                Some(Err(error)) => {
                    tracing::warn!(target: TARGET, address_id, %error, "this address is walked again");
                    Cursor::default()
                }
                None => Cursor::default(),
            };
            cursor.keep(&self.custom);
            self.known.lock().insert(*address_id, cursor.known());
            cursors.insert(*address_id, cursor);
        }
        Ok(cursors)
    }

    pub(crate) async fn known(&self, source: &Watched) -> Result<Known, TonError> {
        let known = self.known.lock().get(&source.address_id).cloned();
        if let Some(known) = known {
            return Ok(known);
        }
        let mut cursors = self.cursors(from_ref(source)).await?;
        Ok(cursors.remove(&source.address_id).unwrap_or_default().known())
    }

    pub(crate) async fn advance(&self, address_id: i64, cursor: &Cursor) -> Result<(), TonError> {
        self.known.lock().insert(address_id, cursor.known());
        let scope = CursorScope::Address(address_id);
        self.cursors.advance(scope, ScanStream::TonTransactions, cursor.encode()).await?;
        Ok(())
    }

    pub(crate) fn held(&self, address_id: i64) -> Option<HeldSend<Payment>> {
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
            .filter(|pending| {
                matches!(&pending.stage, SendStage::Sent(sent) if sent.txid.value() == txid)
            })
            .map(|pending| pending.payment.clone())
    }

    pub(crate) fn hold(&self, address_id: i64, payment: Payment) -> Result<(), TonError> {
        let mut pending = self.pending.write();
        if pending.get(&address_id).is_some_and(HeldSend::is_sent) {
            return Err(TonError::Busy);
        }
        pending.insert(address_id, HeldSend { payment, stage: SendStage::Built });
        Ok(())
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
            .ok_or(TonError::Expired)?;
        if entry.is_sent() {
            return Err(TonError::Busy);
        }
        entry.stage = SendStage::Signed(signed.clone());
        Ok(())
    }

    /// Persists before returning, so a failed write keeps the payment from leaving.
    pub(crate) async fn mark_sent(&self, tx: &SignedTx, clock: &dyn Clock) -> Result<(), TonError> {
        const INVALID: TonError = TonError::Invalid("The signed TON payment is not valid.");
        self.ensure_readable()?;
        if tx.chain() != CHAIN {
            return Err(INVALID);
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
            .ok_or(TonError::Expired)?;
        let reserved = async {
            if signed.raw != tx.raw {
                return Err(INVALID);
            }
            payment.ensure_unexpired(clock)?;
            payment.validate()?;
            sign::verify(&payment, &signed)?;
            self.persist_sent(address_id, &payment, &signed).await
        };
        if let Err(error) = reserved.await {
            // The failed write may have landed, and must not send the payment at the next start.
            if !self.has_left(tx) {
                let _ = self.persist(address_id, None).await;
                self.release_unsent(&payment);
            }
            return Err(error);
        }
        let sent = HeldSend { payment, stage: SendStage::Sent(signed) };
        self.pending.write().insert(address_id, sent);
        Ok(())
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
    pub(crate) async fn withdraw(&self, tx: &SignedTx) -> Result<(), TonError> {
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
    ) -> Result<(), TonError> {
        let sent = StoredSend {
            payment: payment.clone(),
            hash: signed.txid.value().to_owned(),
            boc: STANDARD.encode(signed.raw.as_bytes()),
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
        let _writing = self.write.lock().await;
        self.persist(address_id, None).await?;
        self.pending.write().remove(&address_id);
        Ok(())
    }
}

fn restore(rows: &[HeldReservation]) -> Result<BTreeMap<i64, HeldSend<Payment>>, TonError> {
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
