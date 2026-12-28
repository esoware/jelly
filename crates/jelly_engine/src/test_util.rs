use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    AdapterBuilder, AdapterSet, BuildRequest, ChainAdapter, ChainId, Clock, ClockError, CoreError,
    CursorScope, CursorStore, DerivationPath, EventSink, HeldReservation, KeySource,
    ReservationSlot, ScanAdvance, ScanStream, ScriptKind, duration_millis, test_util::FakeClock,
};
use jelly_store::NewAddress;
use jelly_vault::Argon2Params;

use crate::pending::{self, PreparedTx};
use crate::{EngineConfig, WalletEngine, wallet};

/// [`Argon2Params::MINIMUM`] is the lowest profile the vault accepts, so a fixture can't
/// write a file the shipped build would refuse, and a suite skips a 256 MiB derivation
/// per wallet.
pub fn config() -> EngineConfig {
    EngineConfig { vault_kdf: Argon2Params::MINIMUM, ..EngineConfig::default() }
}

pub fn vault_path(data_dir: &Path, wallet_id: i64) -> PathBuf {
    wallet::vault_path(data_dir, wallet_id)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NullAdapterBuilder;

#[async_trait]
impl AdapterBuilder for NullAdapterBuilder {
    async fn build(&self, _request: &BuildRequest) -> AdapterSet {
        AdapterSet::default()
    }
}

/// The wallet database reads the wall clock before every write, so a broken clock is the
/// cheapest way to make a write fail.
#[derive(Debug, Default)]
pub struct BreakableClock {
    clock: FakeClock,
    is_broken: AtomicBool,
}

impl BreakableClock {
    pub fn advance(&self, by: Duration) {
        self.clock.advance(by);
    }

    /// Only the wall clock sees a suspend on macOS and Linux.
    pub fn suspend(&self, by: Duration) {
        let now_millis = self.clock.now_millis().expect("the fake clock always answers");
        self.clock.set_unix_millis(now_millis + duration_millis(by));
    }

    pub fn set_broken(&self, is_broken: bool) {
        self.is_broken.store(is_broken, Ordering::SeqCst);
    }
}

impl Clock for BreakableClock {
    fn now_millis(&self) -> Result<u64, ClockError> {
        if self.is_broken.load(Ordering::SeqCst) {
            return Err(ClockError::OutOfRange);
        }
        self.clock.now_millis()
    }

    fn elapsed_millis(&self) -> u64 {
        self.clock.elapsed_millis()
    }
}

/// The database answers as it does on a full disk once its file would grow.
pub async fn set_disk_full(engine: &WalletEngine, is_full: bool) {
    engine.inner.store.set_disk_full(is_full).await;
}

/// Skips the routing that sends secret streams to the vault.
pub async fn stored_scans(
    engine: &WalletEngine,
    scopes: &[CursorScope],
    streams: &[ScanStream],
) -> Vec<ScanAdvance> {
    engine.inner.store.load_scans(scopes.to_vec(), streams.to_vec()).await.expect("the scans load")
}

/// Skips the routing that sends secret slots to the vault.
pub async fn stored_reservations(
    engine: &WalletEngine,
    scopes: &[CursorScope],
    slots: &[ReservationSlot],
) -> Vec<HeldReservation> {
    let store = &engine.inner.store;
    store.load_reservations(scopes.to_vec(), slots.to_vec()).await.expect("the reservations load")
}

/// Stores the row without deriving it, the way a tampered database would hold one.
pub async fn insert_underived_address(
    engine: &WalletEngine,
    wallet_id: i64,
    chain: ChainId,
    address: &str,
    path: DerivationPath,
    script_kind: ScriptKind,
) -> i64 {
    let new = NewAddress {
        wallet_id,
        chain,
        address: address.to_owned(),
        source: KeySource::Derived { path },
        script_kind: Some(script_kind),
        derivation_index: None,
        label: None,
    };
    engine.inner.store.insert_address(new).await.expect("the row is stored").id
}

pub fn event_sink(engine: &WalletEngine) -> Arc<dyn EventSink> {
    let session = engine.inner.session.current().expect("a wallet is open");
    Arc::new(engine.inner.events.sink(session.wallet_id()))
}

/// Returns once everything queued before the call is written or given up.
pub async fn settled(engine: &WalletEngine) {
    engine.inner.events.settled().await;
}

pub fn cursors(engine: &WalletEngine, wallet_id: i64) -> Arc<dyn CursorStore> {
    engine.cursors(wallet_id)
}

pub fn adapter(engine: &WalletEngine, chain: ChainId) -> Result<Arc<dyn ChainAdapter>, CoreError> {
    engine.adapter(chain)
}

pub async fn rebuild_adapters(engine: &WalletEngine) -> Result<(), CoreError> {
    engine.rebuild_adapters().await
}

pub async fn poll_auto_lock(engine: &WalletEngine) -> bool {
    engine.poll_auto_lock().await
}

pub fn sync_passes(engine: &WalletEngine, chain: ChainId) -> u64 {
    engine.inner.chains.slot(chain).passes.count()
}

pub async fn wait_for_pass(engine: &WalletEngine, chain: ChainId, after: u64) {
    let slot = engine.inner.chains.slot(chain);
    slot.passes.wait_past(after).await;
}

pub fn last_sync_failure(engine: &WalletEngine, chain: ChainId) -> Option<String> {
    engine.inner.chains.slot(chain).passes.last_failure()
}

pub fn synced_height(engine: &WalletEngine, chain: ChainId) -> Option<u64> {
    engine.inner.chains.status.heights(chain)?.synced_height
}

pub fn tip_height(engine: &WalletEngine, chain: ChainId) -> Option<u64> {
    engine.inner.chains.status.heights(chain)?.tip_height
}

pub const PENDING_TTL: Duration = pending::PENDING_TTL;

pub async fn list_pending_txs(engine: &WalletEngine) -> Result<Vec<PreparedTx>, CoreError> {
    engine.list_pending_txs().await
}
