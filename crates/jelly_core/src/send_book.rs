use std::collections::BTreeSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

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
    /// Alive while the first attempt is out.
    first_attempt: Weak<()>,
}

impl<P> Entry<P> {
    const fn new(address_ids: Vec<i64>, payment: P, stage: SendStage) -> Self {
        Self { address_ids, held: HeldSend { payment, stage }, first_attempt: Weak::new() }
    }

    fn is(&self, txid: &TxId) -> bool {
        self.held.signed().is_some_and(|signed| signed.txid == *txid)
    }

    fn is_at(&self, address_id: i64) -> bool {
        self.address_ids.contains(&address_id)
    }

    /// If a pass sent it again during its first attempt, an endpoint could have it when the attempt
    /// itself reports that none does.
    fn is_followed(&self) -> bool {
        self.first_attempt.strong_count() == 0
    }
}

/// The payments an adapter has built, signed, or sent and not seen end yet. A send is stored before
/// it leaves, and the stored one goes out again after a restart.
#[derive(Debug)]
pub struct SendBook<P> {
    cursors: Arc<dyn CursorStore>,
    entries: Mutex<Vec<Entry<P>>>,
    /// What an endpoint may have, kept once the send has ended.
    offered: Mutex<BTreeSet<TxId>>,
    write: AsyncMutex<()>,
    is_unreadable: AtomicBool,
}

impl<P: BookedPayment> SendBook<P> {
    pub fn new(cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            cursors,
            entries: Mutex::default(),
            offered: Mutex::default(),
            write: AsyncMutex::default(),
            is_unreadable: AtomicBool::new(false),
        }
    }

    /// A stored send that can't be read may still go through, so it blocks every other.
    pub fn ensure_readable(&self) -> Result<(), CoreError> {
        if self.is_unreadable.load(Ordering::Relaxed) {
            return Err(CoreError::internal_without_source("a stored send is unreadable"));
        }
        Ok(())
    }

    /// What memory has of a send stays as it is.
    pub async fn load(&self, address_ids: &[i64]) -> Result<(), CoreError> {
        let scopes: Vec<CursorScope> =
            address_ids.iter().copied().map(CursorScope::Address).collect();
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let rows = self.cursors.load_reservations(&scopes, &[P::SLOT]).await?;
        let mut entries = self.entries.lock();
        for HeldReservation { scope, payload, .. } in rows {
            let Some(address_id) = scope.address_id() else { continue };
            let sent =
                payload.with_bytes(|bytes| P::decode(address_id, bytes)).map_err(|detail| {
                    self.is_unreadable.store(true, Ordering::Relaxed);
                    CoreError::Internal { context: "a stored send", source: Some(detail.into()) }
                })?;
            // From the newest, so what no other address sent goes before what this one sent later.
            let mut next = entries.len();
            for (payment, signed) in sent.into_iter().rev() {
                self.offered.lock().insert(signed.txid.clone());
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
        self.entries.lock().retain_mut(|entry| {
            entry.address_ids.retain(|address_id| address_ids.contains(address_id));
            !entry.address_ids.is_empty()
        });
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
    pub fn followed(&self) -> Vec<HeldSend<P>> {
        self.held(Entry::is_followed)
    }

    pub fn followed_at(&self, address_id: i64) -> Vec<HeldSend<P>> {
        self.held(|entry| entry.is_at(address_id) && entry.is_followed())
    }

    pub fn find(&self, txid: &TxId) -> Option<HeldSend<P>> {
        self.held(|entry| entry.is(txid)).pop()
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

    pub fn attach_signed(&self, payment: &P, signed: &SignedTx) -> Result<(), ChainError> {
        let mut entries = self.entries.lock();
        let mut unsent = entries.iter_mut().filter(|entry| !entry.held.is_sent());
        let entry =
            unsent.find(|entry| entry.held.payment == *payment).ok_or(ChainError::Expired)?;
        entry.held.stage = SendStage::Signed(signed.clone());
        Ok(())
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
    ) -> Result<(), CoreError> {
        let signed = self.track(address_ids, payment, signed);
        self.mark_sent(&signed, &Weak::new()).await.map(|_| ())
    }

    /// Never touches a send, whatever the caller thinks of it.
    pub fn release_unsent(&self, is_given_up: impl Fn(&HeldSend<P>) -> bool) {
        self.entries.lock().retain(|entry| entry.held.is_sent() || !is_given_up(&entry.held));
    }

    /// Stores `tx` as sent before `attempt` starts, and lets go of it only if this was the first
    /// attempt and no endpoint can have it.
    pub async fn submit<F>(
        &self,
        tx: &SignedTx,
        attempt: impl FnOnce(P) -> F + Send,
    ) -> Result<TxId, ChainError>
    where
        F: Future<Output = Result<(), Undelivered>> + Send,
    {
        let txid = &tx.txid;
        let is_first = !self.offered.lock().contains(txid);
        let running = Arc::new(());
        let first_attempt = if is_first { Arc::downgrade(&running) } else { Weak::new() };
        let payment = match self.mark_sent(tx, &first_attempt).await {
            Ok(payment) => payment,
            Err(error) if is_first => {
                self.release_unsent(|held| held.signed() == Some(tx));
                return Err(error.into());
            }
            Err(error) => return Err(ChainError::unresolved(error)),
        };
        let Err(Undelivered { error, is_absent }) = attempt(payment).await else {
            return Ok(txid.clone());
        };
        if !is_first || !is_absent {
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

    async fn mark_sent(&self, tx: &SignedTx, first_attempt: &Weak<()>) -> Result<P, CoreError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let held = self.entries.lock().iter().find(|e| e.held.signed() == Some(tx)).cloned();
        let Some(Entry { address_ids, held: HeldSend { payment, .. }, .. }) = held else {
            return Err(ChainError::Expired.into());
        };
        let mark = |entries: &mut Vec<Entry<P>>| {
            let place = entries.iter().position(|entry| entry.is(&tx.txid)).unwrap_or_else(|| {
                // It was given up meanwhile, but it is stored now.
                entries.push(Entry::new(address_ids.clone(), payment.clone(), SendStage::Built));
                entries.len() - 1
            });
            entries[place].held.stage = SendStage::Sent(tx.clone());
            entries[place].first_attempt = Weak::clone(first_attempt);
        };
        if let Err(error) = self.store(&address_ids, mark).await {
            // The failed write may have landed, and must not send the payment at the next start.
            if !self.offered.lock().contains(&tx.txid) {
                let _ = self.store(&address_ids, |_| {}).await;
            }
            return Err(error);
        }
        self.offered.lock().insert(tx.txid.clone());
        Ok(payment)
    }

    /// False if it isn't followed. A refused write can mean that the last row of the send was lost,
    /// and only a send still followed is reported again.
    pub async fn settle(&self, txid: &TxId) -> Result<bool, CoreError> {
        self.change(txid, |entries| entries.retain(|entry| !entry.is(txid))).await
    }

    pub async fn update(&self, txid: &TxId, payment: P) -> Result<bool, CoreError> {
        let update = |entry: &mut Entry<P>| entry.held.payment = payment.clone();
        self.change(txid, |entries| {
            entries.iter_mut().filter(|entry| entry.is(txid)).for_each(update);
        })
        .await
    }

    async fn change(
        &self,
        txid: &TxId,
        change: impl Fn(&mut Vec<Entry<P>>),
    ) -> Result<bool, CoreError> {
        let _writing = self.write.lock().await;
        self.ensure_readable()?;
        let sent = self.entries.lock().iter().find(|e| e.held.is_sent() && e.is(txid)).cloned();
        let Some(Entry { address_ids, .. }) = sent else { return Ok(false) };
        self.store(&address_ids, change).await?;
        Ok(true)
    }

    /// Makes `change` on disk first, so memory never forgets what a restart brings back.
    async fn store(
        &self,
        address_ids: &[i64],
        change: impl Fn(&mut Vec<Entry<P>>),
    ) -> Result<(), CoreError> {
        let mut changed = self.entries.lock().clone();
        change(&mut changed);
        let row = |&address_id: &i64| {
            let entries = changed.iter().filter(|entry| entry.is_at(address_id));
            let sent: Vec<(P, SignedTx)> = entries
                .filter(|entry| entry.held.is_sent())
                .filter_map(|entry| {
                    Some((entry.held.payment.clone(), entry.held.signed()?.clone()))
                })
                .collect();
            let scope = CursorScope::Address(address_id);
            HeldReservation { scope, slot: P::SLOT, payload: P::encode(&sent) }
        };
        self.cursors.reserve_all(address_ids.iter().map(row).collect()).await?;
        change(&mut self.entries.lock());
        Ok(())
    }
}
