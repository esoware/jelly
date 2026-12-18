#[cfg(any(test, feature = "test-util"))]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use jelly_core::{EventSink, ScanAdvance, TxRecord, WalletEvent};
use jelly_store::TxWrite;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Events and cursor advances share one FIFO queue, so progress can't overtake the rows
/// that justify it. A secret advance carries its wallet ID so a session switch refuses it.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every item is an event, so boxing one would allocate for each item"
)]
pub(crate) enum Inbound {
    Event(WalletEvent),
    Advance { losses_seen: u64, advance: ScanAdvance },
    SecretAdvance { wallet_id: i64, losses_seen: u64, advance: ScanAdvance },
    Settle(oneshot::Sender<()>),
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
    #[cfg(any(test, feature = "test-util"))]
    dropped: Arc<AtomicU64>,
}

impl Events {
    pub(crate) fn new(capacity: usize) -> (Self, mpsc::Receiver<Inbound>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let (outbound, _) = broadcast::channel(capacity);
        (
            Self {
                sender,
                outbound,
                losses: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-util"))]
                dropped: Arc::new(AtomicU64::new(0)),
            },
            receiver,
        )
    }

    /// Counts the times the pump dropped rows it couldn't persist. A scope read after a
    /// loss starts from the committed position and finds them again.
    pub(crate) fn losses(&self) -> u64 {
        self.losses.load(Ordering::SeqCst)
    }

    pub(crate) fn record_loss(&self) {
        self.losses.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn sink(&self) -> EngineSink {
        EngineSink {
            sender: self.sender.clone(),
            #[cfg(any(test, feature = "test-util"))]
            dropped: Arc::clone(&self.dropped),
        }
    }

    /// Waits for room instead of dropping, because losing the cursor would cost a rescan.
    pub(crate) async fn queue(&self, item: Inbound) {
        // An error means the pump has stopped for shutdown.
        let _ = self.sender.send(item).await;
    }

    /// Returns once everything queued before the call is written or given up.
    pub(crate) async fn settled(&self) {
        let (sender, receiver) = oneshot::channel();
        self.queue(Inbound::Settle(sender)).await;
        // An error means the pump has stopped for shutdown.
        let _ = receiver.await;
    }

    pub(crate) fn publish(&self, event: WalletEvent) {
        let _ = self.outbound.send(event);
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<WalletEvent> {
        self.outbound.subscribe()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
pub(crate) struct EngineSink {
    sender: mpsc::Sender<Inbound>,
    #[cfg(any(test, feature = "test-util"))]
    dropped: Arc<AtomicU64>,
}

#[async_trait]
impl EventSink for EngineSink {
    async fn emit(&self, event: WalletEvent) {
        // An error means the pump has stopped for shutdown.
        let _ = self.sender.send(Inbound::Event(event)).await;
    }

    fn try_emit(&self, event: WalletEvent) {
        let outcome = self.sender.try_send(Inbound::Event(event));
        #[cfg(any(test, feature = "test-util"))]
        if outcome.is_err() {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
        drop(outcome);
    }
}

pub(crate) const fn announcement(record: TxRecord, write: TxWrite) -> WalletEvent {
    match write {
        TxWrite::Inserted => WalletEvent::TxDetected(record),
        TxWrite::Updated => WalletEvent::TxUpdated(record),
    }
}
