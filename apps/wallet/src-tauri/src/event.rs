use std::collections::BTreeSet;
use std::sync::Arc;

use jelly_core::{AssetId, ChainId, TxId, WalletEvent};
use jelly_engine::LockState;
use jelly_prices::{PriceHistory, PriceSnapshot};
use serde::Serialize;
use specta::Type;
use tauri::AppHandle;
use tauri_specta::Event;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use crate::services::Services;
use crate::state::StartupStatus;
use crate::window::MAIN_WINDOW;

const TARGET: &str = "jelly::app::event";

// tauri-specta names each event after its type in kebab-case.

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct BalanceChanged(ChainId);

/// The history already holds every row of its sync batch.
#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct TxsDetected(Vec<DetectedTx>);

#[derive(Debug, Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct DetectedTx {
    txid: TxId,
    asset: AssetId,
    timestamp_unix_secs: Option<i64>,
    confirmations: u32,
}

/// `None` stands for every chain.
#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct TxUpdated(Option<ChainId>);

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct TxConfirmed;

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct LoadingChainsChanged;

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct StaleChainsChanged;

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct LockChanged(LockState);

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct StartupChanged(StartupStatus);

/// Sent again when the currency changes.
#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct PricesChanged(PriceSnapshot);

#[derive(Debug, Serialize, Type, Event)]
pub(crate) struct PriceHistoryChanged(PriceHistory);

/// The page lacks `core:event:allow-emit`, so it can't forge these.
fn emit<E>(handle: &AppHandle, event: &E)
where
    E: Event + Serialize,
{
    if let Err(error) = event.emit_to(handle, MAIN_WINDOW) {
        tracing::warn!(target: TARGET, name = E::NAME, %error, "an event didn't reach the window");
    }
}

pub(crate) fn emit_startup(handle: &AppHandle, status: StartupStatus) {
    emit(handle, &StartupChanged(status));
}

pub(crate) fn spawn_pumps(handle: &AppHandle, services: &Services) {
    let Ok(engine) = services.engine() else {
        return;
    };

    services.spawn(wallet_event_pump(handle.clone(), engine.subscribe()));
    services.spawn(watch_pump(handle.clone(), engine.loading_chains(), |_| LoadingChainsChanged));
    services.spawn(watch_pump(handle.clone(), engine.stale_chains(), |_| StaleChainsChanged));
    services
        .spawn(watch_pump(handle.clone(), engine.lock_state(), |state| LockChanged(state.clone())));
    services.spawn(watch_pump(handle.clone(), services.prices().subscribe(), |book| {
        PricesChanged(book.snapshot())
    }));
    services.spawn(watch_pump(handle.clone(), services.prices().subscribe_history(), |history| {
        PriceHistoryChanged(history.clone())
    }));
}

/// Sends empty values too, so the frontend clears stale state.
async fn watch_pump<T, E>(
    handle: AppHandle,
    mut values: watch::Receiver<T>,
    wrap: impl Fn(&T) -> E + Send,
) where
    T: Send + Sync + 'static,
    E: Event + Serialize,
{
    loop {
        {
            let event = wrap(&values.borrow_and_update());
            emit(&handle, &event);
        }
        if values.changed().await.is_err() {
            return;
        }
    }
}

async fn wallet_event_pump(handle: AppHandle, mut events: broadcast::Receiver<Arc<WalletEvent>>) {
    while let Some(batch) = EventBatch::next(&mut events).await {
        batch.emit(&handle);
    }
}

/// What waits in the channel goes out together, since the webview runs a script per event and a
/// restored wallet detects thousands of transactions at once.
#[derive(Debug, Default)]
struct EventBatch {
    detected: Vec<DetectedTx>,
    updated: BTreeSet<Option<ChainId>>,
    has_confirmed: bool,
    balances: BTreeSet<ChainId>,
}

impl EventBatch {
    /// `None` once the engine is gone. Falling behind loses refresh hints instead of blocking sync,
    /// and the store stays authoritative.
    async fn next(events: &mut broadcast::Receiver<Arc<WalletEvent>>) -> Option<Self> {
        let mut batch = Self::default();
        loop {
            match events.recv().await {
                Ok(event) => batch.absorb(&event),
                Err(RecvError::Lagged(dropped)) => {
                    tracing::warn!(target: TARGET, dropped, "the interface fell behind the events");
                    // It rereads balances for this one too.
                    batch.updated.insert(None);
                }
                Err(RecvError::Closed) => return None,
            }
            if events.is_empty() {
                return Some(batch);
            }
        }
    }

    fn absorb(&mut self, event: &WalletEvent) {
        match event {
            WalletEvent::BalanceChanged(update) => {
                self.balances.insert(update.asset.chain());
            }
            WalletEvent::TxDetected(record) => self.detected.push(DetectedTx {
                txid: record.txid.clone(),
                asset: record.asset,
                timestamp_unix_secs: record.timestamp,
                confirmations: record.confirmations,
            }),
            WalletEvent::TxUpdated(record) => {
                self.updated.insert(Some(record.txid.chain()));
            }
            WalletEvent::TxRetracted(retraction) => {
                self.updated.insert(Some(retraction.txid.chain()));
            }
            WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_) => self.has_confirmed = true,
            // `LoadingChainsChanged` carries the part the frontend shows.
            WalletEvent::SyncProgress(_) => {}
        }
    }

    fn emit(self, handle: &AppHandle) {
        if !self.detected.is_empty() {
            emit(handle, &TxsDetected(self.detected));
        }
        for chain in self.updated {
            emit(handle, &TxUpdated(chain));
        }
        if self.has_confirmed {
            emit(handle, &TxConfirmed);
        }
        for chain in self.balances {
            emit(handle, &BalanceChanged(chain));
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{Amount, BalanceUpdate, TxDirection, TxRecord};

    use super::*;

    const ETH: AssetId = AssetId::Native(ChainId::Ethereum);

    fn txid(value: &str) -> TxId {
        TxId::new(ChainId::Ethereum, value)
    }

    fn record(value: &str) -> TxRecord {
        TxRecord::builder(ETH, 1, txid(value), TxDirection::Incoming, Amount::ZERO).build()
    }

    fn balance(asset: AssetId) -> WalletEvent {
        WalletEvent::BalanceChanged(BalanceUpdate::new(1, asset, Amount::ZERO))
    }

    #[tokio::test]
    async fn a_burst_goes_out_together_with_every_detected_tx_in_order() {
        let (sender, mut events) = broadcast::channel(16);
        for event in [
            WalletEvent::TxDetected(record("first")),
            WalletEvent::TxUpdated(record("known")),
            WalletEvent::TxDetected(record("second")),
            WalletEvent::TxUpdated(record("known too")),
            WalletEvent::TxConfirmed(txid("known")),
            balance(ETH),
            balance(AssetId::Native(ChainId::Bitcoin)),
            balance(ETH),
        ] {
            sender.send(Arc::new(event)).unwrap();
        }
        let batch = EventBatch::next(&mut events).await.unwrap();
        assert!(events.is_empty());
        let detected: Vec<&TxId> = batch.detected.iter().map(|tx| &tx.txid).collect();
        assert_eq!(detected, [&txid("first"), &txid("second")]);
        assert_eq!(batch.updated, BTreeSet::from([Some(ChainId::Ethereum)]));
        assert!(batch.has_confirmed);
        assert_eq!(batch.balances, BTreeSet::from([ChainId::Bitcoin, ChainId::Ethereum]));

        drop(sender);
        assert!(EventBatch::next(&mut events).await.is_none());
    }

    #[tokio::test]
    async fn events_lost_to_a_full_channel_reread_every_chain() {
        let (sender, mut events) = broadcast::channel(2);
        for value in ["lost", "lost too", "third", "fourth"] {
            sender.send(Arc::new(WalletEvent::TxDetected(record(value)))).unwrap();
        }
        let batch = EventBatch::next(&mut events).await.unwrap();
        let detected: Vec<&TxId> = batch.detected.iter().map(|tx| &tx.txid).collect();
        assert_eq!(detected, [&txid("third"), &txid("fourth")]);
        assert_eq!(batch.updated, BTreeSet::from([None]));
    }
}
