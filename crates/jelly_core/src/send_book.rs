use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;

use crate::cursor::{CursorBytes, CursorScope, CursorStore, HeldReservation, ReservationSlot};
use crate::error::{ChainError, CoreError};
use crate::send::{HeldSend, SendStage, SignedTx};
use crate::txid::TxId;

/// What a chain keeps of a payment until it ends, and how it is stored.
pub trait BookedPayment: Clone + PartialEq + fmt::Debug + Send + Sync + 'static {
    const SLOT: ReservationSlot;

    /// All that is sent from one address, oldest first.
    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes;

    /// An error says what is wrong with the payload.
    fn decode(address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String>;
}

#[derive(Debug, thiserror::Error)]
pub enum SendBookError {
    /// Blocks every send, since one that can't be read may still go through.
    #[error("a stored send is unreadable: {0}")]
    Unreadable(String),
    /// It was given up before it was sent.
    #[error("no such payment is held")]
    NotHeld,
    #[error(transparent)]
    Storage(#[from] CoreError),
}

impl From<SendBookError> for ChainError {
    fn from(error: SendBookError) -> Self {
        match error {
            error @ SendBookError::Unreadable(_) => Self::internal("stored sends", error),
            SendBookError::NotHeld => Self::Expired,
            SendBookError::Storage(source) => source.into(),
        }
    }
}

/// A failed attempt to hand a transaction to an endpoint.
#[derive(Debug)]
pub struct Undelivered {
    pub error: ChainError,
    /// The attempt proves that it gave no endpoint a transaction it keeps.
    pub is_absent: bool,
}

#[derive(Debug, Clone)]
struct Entry<P> {
    /// It is stored under each.
    address_ids: Vec<i64>,
    held: HeldSend<P>,
    /// Changed since it was stored.
    is_unsaved: bool,
}

impl<P> Entry<P> {
    const fn new(address_ids: Vec<i64>, payment: P, stage: SendStage) -> Self {
        Self { address_ids, held: HeldSend { payment, stage }, is_unsaved: false }
    }

    fn is(&self, txid: &TxId) -> bool {
        self.held.signed().is_some_and(|signed| signed.txid == *txid)
    }

    fn is_at(&self, address_id: i64) -> bool {
        self.address_ids.contains(&address_id)
    }
}

/// The payments an adapter has built, signed, or sent and not seen end yet.
///
/// A send is stored before it leaves, and forgotten only once the store has let go of it. The stored
/// one goes out again after a restart.
#[derive(Debug)]
pub struct SendBook<P> {
    cursors: Arc<dyn CursorStore>,
    entries: Mutex<Vec<Entry<P>>>,
    /// What an endpoint may have, kept once the send has ended.
    offered: Mutex<BTreeSet<TxId>>,
    first_attempts: Mutex<BTreeSet<TxId>>,
    /// Held from composing a payload until memory has the change too, so writes land in order.
    write: AsyncMutex<()>,
    unreadable: OnceLock<String>,
}

impl<P: BookedPayment> SendBook<P> {
    pub fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            cursors,
            entries: Mutex::default(),
            offered: Mutex::default(),
            first_attempts: Mutex::default(),
            write: AsyncMutex::default(),
            unreadable: OnceLock::new(),
        }
    }

    pub fn ensure_readable(&self) -> Result<(), SendBookError> {
        match self.unreadable.get() {
            Some(detail) => Err(SendBookError::Unreadable(detail.clone())),
            None => Ok(()),
        }
    }

    fn block(&self, detail: String) -> String {
        self.unreadable.get_or_init(|| detail).clone()
    }

    /// What memory has of a send stays as it is.
    pub async fn load(&self, address_ids: &[i64]) -> Result<(), SendBookError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let rows = self.cursors.load_reservations(&scopes, &[P::SLOT]).await?;
        let mut loaded = Vec::new();
        for HeldReservation { scope, payload, .. } in rows {
            let Some(address_id) = scope.address_id() else { continue };
            let sent = payload
                .with_bytes(|bytes| P::decode(address_id, bytes))
                .map_err(|detail| SendBookError::Unreadable(self.block(detail)))?;
            self.offered.lock().extend(sent.iter().map(|(_, signed)| signed.txid.clone()));
            loaded.push((address_id, sent));
        }
        let mut entries = self.entries.lock();
        for (address_id, sent) in loaded {
            // From the newest, so what no other address sent goes before what this one sent later.
            let mut next = entries.len();
            for (payment, signed) in sent.into_iter().rev() {
                if let Some(place) = entries.iter().position(|entry| entry.is(&signed.txid)) {
                    next = place;
                    if !entries[place].is_at(address_id) {
                        entries[place].address_ids.push(address_id);
                    }
                } else {
                    let stage = SendStage::Sent(signed);
                    entries.insert(next, Entry::new(vec![address_id], payment, stage));
                }
            }
        }
        Ok(())
    }

    /// Drops what no address of `address_ids` sent.
    pub fn retain(&self, address_ids: &[i64]) {
        let mut entries = self.entries.lock();
        for entry in entries.iter_mut() {
            entry.address_ids.retain(|address_id| address_ids.contains(address_id));
        }
        entries.retain(|entry| !entry.address_ids.is_empty());
    }

    fn held(&self, is_wanted: impl Fn(&Entry<P>) -> bool) -> Vec<HeldSend<P>> {
        let entries = self.entries.lock();
        entries.iter().filter(|entry| is_wanted(entry)).map(|entry| entry.held.clone()).collect()
    }

    /// Oldest first, as far as two of them were sent from one address.
    pub fn all(&self) -> Vec<HeldSend<P>> {
        self.held(|_| true)
    }

    pub fn at(&self, address_id: i64) -> Vec<HeldSend<P>> {
        self.held(|entry| entry.is_at(address_id))
    }

    /// What a pass may look into and send again.
    ///
    /// Leaves out a send whose first attempt is still out. If the pass sent it again meanwhile, an
    /// endpoint could have it when the attempt itself reports that none was offered it.
    pub fn followed(&self) -> Vec<HeldSend<P>> {
        self.held(|entry| !self.is_in_first_attempt(entry))
    }

    /// [`Self::followed`] for one address.
    pub fn followed_at(&self, address_id: i64) -> Vec<HeldSend<P>> {
        self.held(|entry| entry.is_at(address_id) && !self.is_in_first_attempt(entry))
    }

    /// Call with the entries locked. A refused send leaves those before its attempt ends.
    fn is_in_first_attempt(&self, entry: &Entry<P>) -> bool {
        let signed = entry.held.signed();
        signed.is_some_and(|signed| self.first_attempts.lock().contains(&signed.txid))
    }

    pub fn is_held(&self, address_id: i64) -> bool {
        self.entries.lock().iter().any(|entry| entry.is_at(address_id))
    }

    pub fn find(&self, txid: &TxId) -> Option<HeldSend<P>> {
        self.entries.lock().iter().find(|entry| entry.is(txid)).map(|entry| entry.held.clone())
    }

    pub fn is_sent(&self, txid: &TxId) -> bool {
        self.find(txid).is_some_and(|held| held.is_sent())
    }

    /// For a chain that takes one payment of an address at a time. False if one is sent. An unsent
    /// one gives way.
    pub fn hold_alone(&self, address_id: i64, payment: P) -> bool {
        let mut entries = self.entries.lock();
        if entries.iter().any(|entry| entry.is_at(address_id) && entry.held.is_sent()) {
            return false;
        }
        entries.retain(|entry| !entry.is_at(address_id));
        entries.push(Entry::new(vec![address_id], payment, SendStage::Built));
        true
    }

    /// For a chain that knows a payment only once it is signed. Returns what to send, since a payment
    /// signed again can differ from the one that is sent and still have its txid.
    pub fn track(&self, address_ids: Vec<i64>, payment: P, signed: SignedTx) -> SignedTx {
        let mut entries = self.entries.lock();
        let sent = entries.iter().find(|entry| entry.held.is_sent() && entry.is(&signed.txid));
        if let Some(kept) = sent.and_then(|entry| entry.held.signed()) {
            return kept.clone();
        }
        entries.retain(|entry| !entry.is(&signed.txid));
        entries.push(Entry::new(address_ids, payment, SendStage::Signed(signed.clone())));
        signed
    }

    /// Follows a payment that an endpoint had, though this book never sent it.
    pub async fn adopt(
        &self,
        address_ids: Vec<i64>,
        payment: P,
        signed: SignedTx,
    ) -> Result<(), SendBookError> {
        let signed = self.track(address_ids, payment, signed);
        self.mark_sent(&signed).await.map(|_| ())
    }

    /// False if `payment` is sent already.
    pub fn attach_signed(&self, payment: &P, signed: &SignedTx) -> Result<bool, SendBookError> {
        let mut entries = self.entries.lock();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.held.payment == *payment)
            .ok_or(SendBookError::NotHeld)?;
        if entry.held.is_sent() {
            return Ok(false);
        }
        entry.held.stage = SendStage::Signed(signed.clone());
        Ok(true)
    }

    /// Never touches a send, whatever the caller thinks of it.
    pub fn release_unsent(&self, is_given_up: impl Fn(&HeldSend<P>) -> bool) {
        self.entries.lock().retain(|entry| entry.held.is_sent() || !is_given_up(&entry.held));
    }

    /// Whether an endpoint may have it, or have had it.
    pub fn has_left(&self, txid: &TxId) -> bool {
        let is_known = || self.entries.lock().iter().any(|entry| entry.is(txid));
        self.offered.lock().contains(txid) || (self.unreadable.get().is_some() && !is_known())
    }

    /// Changes what memory has of the payments. `change` says whether the store needs it too, and
    /// [`Self::save`] writes that.
    pub fn edit(&self, change: impl Fn(&mut P) -> bool) {
        for entry in self.entries.lock().iter_mut() {
            entry.is_unsaved |= change(&mut entry.held.payment) && entry.held.is_sent();
        }
    }

    /// A change whose write fails is written the next time.
    pub async fn save(&self) -> Result<(), SendBookError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let unsaved: Vec<Entry<P>> = {
            let entries = self.entries.lock();
            entries.iter().filter(|entry| entry.is_unsaved).cloned().collect()
        };
        let address_ids: BTreeSet<i64> =
            unsaved.iter().flat_map(|entry| &entry.address_ids).copied().collect();
        self.store(&Vec::from_iter(address_ids), |entry| entry.held.is_sent()).await?;
        for entry in self.entries.lock().iter_mut() {
            entry.is_unsaved &= unsaved.iter().all(|saved| saved.held != entry.held);
        }
        Ok(())
    }

    /// What a broadcast reports that ended before its attempt. A payment that never left is given up
    /// with it.
    pub fn give_up(&self, txid: &TxId, error: impl Into<ChainError>) -> ChainError {
        if self.has_left(txid) {
            return ChainError::unresolved(error.into());
        }
        self.release_unsent(|held| held.signed().is_some_and(|signed| signed.txid == *txid));
        error.into()
    }

    /// Stores `tx` as sent before `attempt` starts, and lets go of it only if this was the first
    /// attempt and no endpoint can have it.
    pub async fn submit<F>(
        &self,
        tx: &SignedTx,
        attempt: impl FnOnce(P) -> F + Send,
    ) -> Result<(), ChainError>
    where
        F: Future<Output = Result<(), Undelivered>> + Send,
    {
        let txid = &tx.txid;
        let first_attempt =
            (!self.has_left(txid)).then(|| FirstAttempt::begin(&self.first_attempts, txid));
        let payment = match self.mark_sent(tx).await {
            Ok(payment) => payment,
            Err(error) => return Err(self.give_up(txid, error)),
        };
        let Err(Undelivered { error, is_absent }) = attempt(payment).await else { return Ok(()) };
        if first_attempt.is_none() || !is_absent {
            return Err(ChainError::unresolved(error));
        }
        match self.settle(txid).await {
            Ok(true) => {
                self.offered.lock().remove(txid);
                Err(error)
            }
            Ok(false) => Err(ChainError::unresolved(error)),
            Err(unwritten) => Err(ChainError::unresolved(unwritten)),
        }
    }

    async fn mark_sent(&self, tx: &SignedTx) -> Result<P, SendBookError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let mut marked = {
            let entries = self.entries.lock();
            let held = entries.iter().find(|entry| entry.held.signed() == Some(tx));
            held.cloned().ok_or(SendBookError::NotHeld)?
        };
        let is_stored = |entry: &Entry<P>| entry.held.is_sent() || entry.is(&tx.txid);
        if let Err(error) = self.store(&marked.address_ids, is_stored).await {
            // The failed write may have landed, and must not send the payment at the next start.
            if !self.has_left(&tx.txid) {
                let _ = self.store(&marked.address_ids, |entry| entry.held.is_sent()).await;
            }
            return Err(error.into());
        }
        self.offered.lock().insert(tx.txid.clone());
        marked.held.stage = SendStage::Sent(tx.clone());
        let payment = marked.held.payment.clone();
        let mut entries = self.entries.lock();
        match entries.iter_mut().find(|entry| entry.is(&tx.txid)) {
            Some(entry) => {
                entry.is_unsaved |= entry.held.payment != payment;
                entry.held.stage = marked.held.stage;
            }
            // It was given up meanwhile, but it is stored now.
            None => entries.push(marked),
        }
        Ok(payment)
    }

    /// Stores before forgetting, because a refused write can mean that the last row of the send was
    /// lost, and only a send still followed is reported again. False if it isn't followed.
    pub async fn settle(&self, txid: &TxId) -> Result<bool, SendBookError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let address_ids = {
            let entries = self.entries.lock();
            let sent = entries.iter().find(|entry| entry.held.is_sent() && entry.is(txid));
            sent.map(|entry| entry.address_ids.clone())
        };
        let Some(address_ids) = address_ids else { return Ok(false) };
        self.store(&address_ids, |entry| entry.held.is_sent() && !entry.is(txid)).await?;
        self.entries.lock().retain(|entry| !entry.is(txid));
        Ok(true)
    }

    async fn store(
        &self,
        address_ids: &[i64],
        is_stored: impl Fn(&Entry<P>) -> bool,
    ) -> Result<(), CoreError> {
        let mut rows: Vec<HeldReservation> = {
            let entries = self.entries.lock();
            let row = |&address_id: &i64| {
                let sent: Vec<(P, SignedTx)> = entries
                    .iter()
                    .filter(|entry| entry.is_at(address_id) && is_stored(entry))
                    .filter_map(|entry| {
                        Some((entry.held.payment.clone(), entry.held.signed()?.clone()))
                    })
                    .collect();
                let scope = CursorScope::Address(address_id);
                HeldReservation { scope, slot: P::SLOT, payload: P::encode(&sent) }
            };
            address_ids.iter().map(row).collect()
        };
        match rows.pop() {
            Some(HeldReservation { scope, slot, payload }) if rows.is_empty() => {
                self.cursors.reserve(scope, slot, payload).await
            }
            Some(last) => {
                rows.push(last);
                self.cursors.reserve_all(rows).await
            }
            None => Ok(()),
        }
    }
}

struct FirstAttempt<'a> {
    waiting: &'a Mutex<BTreeSet<TxId>>,
    txid: &'a TxId,
}

impl<'a> FirstAttempt<'a> {
    fn begin(waiting: &'a Mutex<BTreeSet<TxId>>, txid: &'a TxId) -> Self {
        waiting.lock().insert(txid.clone());
        Self { waiting, txid }
    }
}

impl Drop for FirstAttempt<'_> {
    fn drop(&mut self) {
        self.waiting.lock().remove(self.txid);
    }
}
