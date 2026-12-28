use jelly_core::{AssetId, TxId, WalletEvent};
use jelly_engine::LockState;
use jelly_prices::{PriceHistory, PriceSnapshot};
use serde::Serialize;
use specta::Type;
use tauri::AppHandle;
use tauri_specta::Event;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use crate::services::Services;
use crate::state::{Phase, StartupStatus};
use crate::window::MAIN_WINDOW;

const TARGET: &str = "jelly::app::event";

// tauri-specta names each event after its type in kebab-case.

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct BalanceChanged;

/// The history already holds every row of its sync batch.
#[derive(Debug, Clone, Serialize, Type, Event)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TxDetected {
    txid: TxId,
    asset: AssetId,
    timestamp_unix_secs: Option<i64>,
    confirmations: u32,
}

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct TxUpdated;

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct TxConfirmed;

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct LoadingChainsChanged;

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct StaleChainsChanged;

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct AddressControlsChanged;

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct LockChanged(LockState);

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct StartupChanged(StartupStatus);

/// Sent again when the currency changes.
#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct PricesChanged(PriceSnapshot);

#[derive(Debug, Clone, Serialize, Type, Event)]
pub(crate) struct PriceHistoryChanged(PriceHistory);

/// The page lacks `core:event:allow-emit`, so it can't forge these.
fn emit<E>(handle: &AppHandle, event: &E)
where
    E: Event + Serialize + Clone,
{
    if let Err(error) = event.emit_to(handle, MAIN_WINDOW) {
        tracing::warn!(target: TARGET, name = E::NAME, %error, "an event didn't reach the window");
    }
}

/// Outlasts a failed phase, which a proxy repair can still change.
pub(crate) async fn startup_pump(handle: AppHandle, mut phases: watch::Receiver<Phase>) {
    loop {
        let (status, is_ready) = {
            let phase = phases.borrow_and_update();
            (phase.status(), matches!(*phase, Phase::Ready(_)))
        };
        emit(&handle, &StartupChanged(status));
        if is_ready || phases.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) fn spawn_pumps(handle: &AppHandle, services: &Services) {
    let Ok(engine) = services.engine() else {
        return;
    };

    services.spawn(wallet_event_pump(handle.clone(), engine.subscribe()));
    services.spawn(watch_pump(handle.clone(), engine.loading_chains(), |_| LoadingChainsChanged));
    services.spawn(watch_pump(handle.clone(), engine.stale_chains(), |_| StaleChainsChanged));
    services
        .spawn(watch_pump(handle.clone(), engine.address_controls(), |_| AddressControlsChanged));
    services.spawn(watch_pump(handle.clone(), engine.lock_state(), LockChanged));
    services.spawn(watch_pump(handle.clone(), services.prices().subscribe(), |book| {
        PricesChanged(book.snapshot())
    }));
    services.spawn(watch_pump(
        handle.clone(),
        services.prices().subscribe_history(),
        PriceHistoryChanged,
    ));
}

/// Sends empty values too, so the frontend clears stale state.
async fn watch_pump<T, E>(
    handle: AppHandle,
    mut values: watch::Receiver<T>,
    wrap: impl Fn(T) -> E + Send,
) where
    T: Clone + Send + Sync + 'static,
    E: Event + Serialize + Clone,
{
    loop {
        let current = values.borrow_and_update().clone();
        emit(&handle, &wrap(current));
        if values.changed().await.is_err() {
            return;
        }
    }
}

/// Falling behind loses refresh hints instead of blocking sync, and the store stays
/// authoritative.
async fn wallet_event_pump(handle: AppHandle, mut events: broadcast::Receiver<WalletEvent>) {
    loop {
        match events.recv().await {
            Ok(WalletEvent::BalanceChanged(_)) => emit(&handle, &BalanceChanged),
            Ok(WalletEvent::TxDetected(record)) => {
                let detected = TxDetected {
                    txid: record.txid,
                    asset: record.asset,
                    timestamp_unix_secs: record.timestamp,
                    confirmations: record.confirmations,
                };
                emit(&handle, &detected);
            }
            Ok(WalletEvent::TxUpdated(_) | WalletEvent::TxRetracted(_)) => {
                emit(&handle, &TxUpdated);
            }
            Ok(WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_)) => {
                emit(&handle, &TxConfirmed);
            }
            // `LoadingChainsChanged` carries the part the frontend shows, and
            // `AddressControlsChanged` follows the engine's own list.
            Ok(WalletEvent::SyncProgress(_) | WalletEvent::ControlChanged(_)) => {}
            Err(RecvError::Lagged(dropped)) => {
                tracing::warn!(target: TARGET, dropped, "the interface fell behind the events");
                // It rereads balances for this one too.
                emit(&handle, &TxUpdated);
            }
            Err(RecvError::Closed) => return,
        }
    }
}
