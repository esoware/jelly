use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use jelly_core::{CoreError, EventSink, ScanAdvance, TxRecord, WalletEvent};
use jelly_store::TxWrite;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Events and cursor advances share one FIFO queue, so progress can't overtake the rows
/// that justify it. A secret advance carries its wallet ID so a session switch refuses it.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every item is an event, so boxing one would allocate for each item"
)]
pub(crate) enum Inbound {
    Event(Emitted),
    Advance { losses_seen: u64, advance: ScanAdvance },
    SecretAdvance { wallet_id: i64, losses_seen: u64, advance: ScanAdvance },
    Settle(oneshot::Sender<()>),
}

/// The wallet whose pass emitted `event`, which may no longer be the open one when it's written.
#[derive(Debug)]
pub(crate) struct Emitted {
    pub(crate) wallet_id: i64,
    pub(crate) event: WalletEvent,
}

impl Inbound {
    /// An advance from a scope read before the pump last dropped rows may be past rows
    /// that never landed, so it must not commit.
    pub(crate) const fn is_stale(&self, losses: u64) -> bool {
        match *self {
            Self::Event(_) | Self::Settle(_) => false,
            Self::Advance { losses_seen, .. } | Self::SecretAdvance { losses_seen, .. } => {
                losses_seen < losses
            }
        }
    }
}

/// A lagging subscriber loses old events. That's safe because every event is only a
/// refresh hint and the next pass reports state again.
#[derive(Debug)]
pub(crate) struct Events {
    sender: mpsc::Sender<Inbound>,
    outbound: broadcast::Sender<WalletEvent>,
    losses: AtomicU64,
    /// Addresses with a dropped row that no write of a reservation has failed for yet.
    lost_rows: Mutex<BTreeSet<i64>>,
}

impl Events {
    pub(crate) fn new(capacity: usize) -> (Self, mpsc::Receiver<Inbound>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let (outbound, _) = broadcast::channel(capacity);
        (
            Self { sender, outbound, losses: AtomicU64::new(0), lost_rows: Mutex::default() },
            receiver,
        )
    }

    /// Counts the times the pump dropped rows it couldn't persist. A scope read after a
    /// loss starts from the committed position and finds them again.
    pub(crate) fn losses(&self) -> u64 {
        self.losses.load(Ordering::SeqCst)
    }

    pub(crate) fn record_loss(&self, address_ids: impl IntoIterator<Item = i64>) {
        self.losses.fetch_add(1, Ordering::SeqCst);
        self.lost_rows.lock().extend(address_ids);
    }

    /// Whether a row of the address was dropped since the last call.
    pub(crate) fn take_lost_rows(&self, address_id: i64) -> bool {
        self.lost_rows.lock().remove(&address_id)
    }

    /// Whether nothing takes results to store anymore, after a shutdown or a failure.
    pub(crate) fn is_stopped(&self) -> bool {
        self.sender.is_closed()
    }

    pub(crate) fn sink(&self, wallet_id: i64) -> EngineSink {
        EngineSink { wallet_id, sender: self.sender.clone() }
    }

    /// Waits for room instead of dropping, because losing the cursor would cost a rescan.
    pub(crate) async fn queue(&self, item: Inbound) {
        // An error means the pump has stopped for shutdown.
        let _ = self.sender.send(item).await;
    }

    /// Returns once everything queued before the call is written or given up.
    pub(crate) async fn settled(&self) -> Result<(), CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.queue(Inbound::Settle(sender)).await;
        receiver.await.map_err(|_stopped| CoreError::Locked)
    }

    pub(crate) fn publish(&self, event: WalletEvent) {
        let _ = self.outbound.send(event);
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<WalletEvent> {
        self.outbound.subscribe()
    }
}

#[derive(Debug)]
pub(crate) struct EngineSink {
    wallet_id: i64,
    sender: mpsc::Sender<Inbound>,
}

#[async_trait]
impl EventSink for EngineSink {
    async fn emit(&self, event: WalletEvent) {
        let emitted = Emitted { wallet_id: self.wallet_id, event };
        // An error means the pump has stopped for shutdown.
        let _ = self.sender.send(Inbound::Event(emitted)).await;
    }

    fn try_emit(&self, event: WalletEvent) {
        let emitted = Emitted { wallet_id: self.wallet_id, event };
        let _ = self.sender.try_send(Inbound::Event(emitted));
    }
}

pub(crate) fn announcement(record: TxRecord, write: TxWrite) -> Option<WalletEvent> {
    match write {
        TxWrite::Inserted => Some(WalletEvent::TxDetected(record)),
        TxWrite::Updated => Some(WalletEvent::TxUpdated(record)),
        TxWrite::Unchanged => None,
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, ChainSyncProgress};

    use super::*;

    #[test]
    fn a_full_sink_drops_what_does_not_fit() {
        let (events, mut inbound) = Events::new(1);
        let sink = events.sink(1);
        let progress = ChainSyncProgress::at_tip(ChainId::Bitcoin, 1, false);
        sink.try_emit(WalletEvent::SyncProgress(progress));
        sink.try_emit(WalletEvent::SyncProgress(progress));
        inbound.try_recv().unwrap();
        inbound.try_recv().unwrap_err();
    }
}
