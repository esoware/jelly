use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use jelly_core::{
    CoreError, CursorBytes, CursorScope, CursorStore, HeldReservation, ReservationSlot,
    ScanAdvance, ScanStream,
};
use parking_lot::Mutex;

use crate::engine::{Inner, WalletEngine};
use crate::events::Inbound;
use crate::secret_cursor::{is_secret_scan, is_secret_slot, read_secrets, write_secret};

/// `advance` queues progress behind the emitted rows, so `SQLite` progress commits with
/// them and vault progress right after. `reserve` must be durable before the broadcast,
/// so it's never buffered.
///
/// A write of a reservation waits for the rows emitted before it, since one of them can say how a
/// payment ended that the new payload leaves out.
///
/// A read waits for the advances queued before it, so a pass never starts from a cursor the
/// pass before it replaced.
///
/// An advance carries the pump's loss count from the last read of its scope, so the pump
/// can refuse one that may have moved past dropped rows.
#[derive(Debug)]
struct CursorRouter {
    wallet_id: i64,
    /// Weak, so the port doesn't keep a retired session alive.
    engine: Weak<Inner>,
    losses_at_creation: u64,
    losses_at_read: Mutex<BTreeMap<(CursorScope, ScanStream), u64>>,
}

impl CursorRouter {
    fn engine(&self) -> Result<Arc<Inner>, CoreError> {
        self.engine.upgrade().ok_or(CoreError::Locked)
    }
}

/// Fails once after a row of one of `scopes` was dropped, so the adapter keeps what it was about to
/// forget and reports it again.
async fn rows_written(inner: &Inner, scopes: &[CursorScope]) -> Result<(), CoreError> {
    inner.events.settled().await?;
    let mut has_lost = false;
    for address_id in scopes.iter().filter_map(|scope| scope.address_id()) {
        has_lost |= inner.events.take_lost_rows(address_id);
    }
    if has_lost {
        let dropped = io::Error::other("a transaction reported before it was dropped");
        return Err(CoreError::storage("a reservation could not be written", dropped));
    }
    Ok(())
}

#[async_trait]
impl CursorStore for CursorRouter {
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        if scopes.is_empty() || streams.is_empty() {
            return Ok(Vec::new());
        }
        let inner = self.engine()?;
        inner.events.settled().await?;
        let losses = inner.events.losses();
        let (secret, plain): (Vec<ScanStream>, Vec<ScanStream>) =
            streams.iter().copied().partition(|&stream| is_secret_scan(stream));

        let mut scans = Vec::new();
        if !secret.is_empty() {
            let found = read_secrets(&inner, self.wallet_id, scopes, &secret, ScanStream::as_str)?;
            scans.extend(found.into_iter().map(|(scope, stream, cursor)| ScanAdvance {
                scope,
                stream,
                cursor,
            }));
        }
        if !plain.is_empty() {
            scans.extend(inner.store.load_scans(scopes.to_vec(), plain).await?);
        }
        let mut losses_at_read = self.losses_at_read.lock();
        for &scope in scopes {
            for &stream in streams {
                losses_at_read.insert((scope, stream), losses);
            }
        }
        Ok(scans)
    }

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        if scopes.is_empty() || slots.is_empty() {
            return Ok(Vec::new());
        }
        let inner = self.engine()?;
        for address_id in scopes.iter().filter_map(|scope| scope.address_id()) {
            inner.events.take_lost_rows(address_id);
        }
        let (secret, plain): (Vec<ReservationSlot>, Vec<ReservationSlot>) =
            slots.iter().copied().partition(|&slot| is_secret_slot(slot));

        let mut reservations = Vec::new();
        if !secret.is_empty() {
            let found =
                read_secrets(&inner, self.wallet_id, scopes, &secret, ReservationSlot::as_str)?;
            reservations.extend(found.into_iter().map(|(scope, slot, payload)| HeldReservation {
                scope,
                slot,
                payload,
            }));
        }
        if !plain.is_empty() {
            reservations.extend(inner.store.load_reservations(scopes.to_vec(), plain).await?);
        }
        Ok(reservations)
    }

    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        let inner = self.engine()?;
        let losses_seen = self
            .losses_at_read
            .lock()
            .get(&(scope, stream))
            .copied()
            .unwrap_or(self.losses_at_creation);
        let advance = ScanAdvance { scope, stream, cursor };
        let queued = if is_secret_scan(stream) {
            Inbound::SecretAdvance { wallet_id: self.wallet_id, losses_seen, advance }
        } else {
            Inbound::Advance { losses_seen, advance }
        };
        inner.events.queue(queued).await;
        Ok(())
    }

    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError> {
        let inner = self.engine()?;
        rows_written(&inner, &[scope]).await?;
        if is_secret_slot(slot) {
            return write_secret(&inner, self.wallet_id, scope, slot.as_str(), &payload).await;
        }
        Ok(inner.store.reserve(scope, slot, payload).await?)
    }

    /// The vault persists each entry on its own, so a secret slot can't be part of an
    /// all-or-nothing write.
    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        let inner = self.engine()?;
        if reservations.iter().any(|row| is_secret_slot(row.slot)) {
            return Err(CoreError::internal_without_source(
                "secret reservations can't be written together",
            ));
        }
        let scopes: Vec<CursorScope> = reservations.iter().map(|row| row.scope).collect();
        rows_written(&inner, &scopes).await?;
        Ok(inner.store.reserve_all(reservations).await?)
    }
}

impl WalletEngine {
    /// Resolves the session on every call, so a stale port refuses a different open wallet
    /// instead of writing into its vault.
    pub(crate) fn cursors(&self, wallet_id: i64) -> Arc<dyn CursorStore> {
        Arc::new(CursorRouter {
            wallet_id,
            engine: Arc::downgrade(&self.inner),
            losses_at_creation: self.inner.events.losses(),
            losses_at_read: Mutex::new(BTreeMap::new()),
        })
    }
}
