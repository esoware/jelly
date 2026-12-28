use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainEntry, ChainId, ChainTable, Clock, CoreError, KeyMaterial, SecretText, wire_enum,
};
use jelly_keypair::Seed;
use jelly_vault::{UnlockedVault, VaultError, VaultPassword};
use parking_lot::RwLock;
use serde::Serialize;
use tokio::sync::{Mutex, watch};
use tokio::time::sleep;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::WalletEngine;
use crate::derive::Claim;
use crate::error::{blocking, derivation_slot, task_error};
use crate::search::Searches;
use crate::seed::SeedKeys;

const TARGET: &str = "jelly::engine::session";

/// A sleep stands still while the machine is suspended, so the clocks are reread this often.
const IDLE_RECHECK: Duration = Duration::from_secs(30);

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum LockReason {
        /// Nothing is open, or the user locked it.
        Requested => "requested",
        Idle => "idle",
        /// Jelly can't store what it syncs until it restarts, so no wallet opens before.
        Failed => "failed",
    }
}

/// Advisory, so anything irreversible re-reads the real state instead of trusting a stale
/// event.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LockState {
    Locked {
        reason: LockReason,
    },
    #[serde(rename_all = "camelCase")]
    Unlocked {
        wallet_id: i64,
        wallet_name: String,
    },
}

impl LockState {
    pub const fn is_unlocked(&self) -> bool {
        matches!(*self, Self::Unlocked { .. })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Moment {
    elapsed_millis: u64,
    unix_millis: Option<u64>,
}

impl Moment {
    pub(crate) fn now(clock: &dyn Clock) -> Self {
        Self { elapsed_millis: clock.elapsed_millis(), unix_millis: clock.now_millis().ok() }
    }

    /// macOS and Linux stop the monotonic clock in a suspend, and the wall clock can be set back.
    pub(crate) fn since(self, earlier: Self) -> Duration {
        let elapsed = self.elapsed_millis.saturating_sub(earlier.elapsed_millis);
        let on_the_wall = self
            .unix_millis
            .zip(earlier.unix_millis)
            .map_or(0, |(now, then)| now.saturating_sub(then));
        Duration::from_millis(elapsed.max(on_the_wall))
    }
}

/// Nothing outside it holds the vault or keys, except adapters' account keys until lock,
/// so dropping it drops every secret.
pub(crate) struct Session {
    wallet_id: i64,
    table: &'static ChainTable,
    /// A reauthentication holds it shared for the whole Argon2 run, hundreds of milliseconds, so
    /// no write changes the password under the check. Reads go on meanwhile, until a write queues.
    /// From then on they block their runtime worker until the write is done.
    vault: Arc<RwLock<UnlockedVault>>,
    keys: SeedKeys,
    /// These never change within a session, so neither does what they prove.
    proven: RwLock<HashSet<Claim>>,
    last_activity: RwLock<Moment>,
    pub(crate) tasks: TaskTracker,
    pub(crate) cancel: CancellationToken,
    pub(crate) searches: Searches,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session").field("wallet_id", &self.wallet_id).finish_non_exhaustive()
    }
}

impl Session {
    pub(crate) fn new(
        wallet_id: i64,
        vault: UnlockedVault,
        keys: SeedKeys,
        clock: &dyn Clock,
        table: &'static ChainTable,
    ) -> Self {
        Self {
            wallet_id,
            table,
            vault: Arc::new(RwLock::new(vault)),
            keys,
            proven: RwLock::default(),
            last_activity: RwLock::new(Moment::now(clock)),
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new(),
            searches: Searches::default(),
        }
    }

    pub(crate) const fn wallet_id(&self) -> i64 {
        self.wallet_id
    }

    pub(crate) fn touch(&self, clock: &dyn Clock) {
        *self.last_activity.write() = Moment::now(clock);
    }

    pub(crate) fn idle(&self, clock: &dyn Clock) -> Duration {
        Moment::now(clock).since(*self.last_activity.read())
    }

    /// Not for a broadcast, which has to learn its outcome.
    pub(crate) async fn until_locked<T, E>(
        &self,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, CoreError>
    where
        CoreError: From<E>,
    {
        Ok(self.cancel.run_until_cancelled(work).await.ok_or(CoreError::Locked)??)
    }

    pub(crate) fn entry(&self, chain: ChainId) -> &'static dyn ChainEntry {
        self.table.entry(chain)
    }

    pub(crate) const fn seed(&self) -> &Seed {
        &self.keys.seed
    }

    pub(crate) fn account_key(&self, chain: ChainId) -> Result<&KeyMaterial, CoreError> {
        self.keys
            .account_keys
            .get(&chain)
            .map(Arc::as_ref)
            .ok_or(CoreError::Unsupported("this chain has no account key"))
    }

    pub(crate) fn has_proven(&self, claim: &Claim) -> bool {
        self.proven.read().contains(claim)
    }

    pub(crate) fn note_proven(&self, claim: Claim) {
        self.proven.write().insert(claim);
    }

    pub(crate) fn account_keys(&self) -> BTreeMap<ChainId, Arc<KeyMaterial>> {
        self.keys.account_keys.clone()
    }

    pub(crate) const fn imported_accounts(&self) -> &BTreeSet<ChainId> {
        &self.keys.imported_accounts
    }

    /// Runs `work` on the blocking pool, because key derivation takes too long for a runtime
    /// worker, milliseconds for a wallet's worth of addresses.
    pub(crate) async fn derive<T, E>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, E> + Send + 'static,
    ) -> Result<T, CoreError>
    where
        T: Send + 'static,
        E: Send + 'static,
        CoreError: From<E>,
    {
        let session = Arc::clone(self);
        blocking(move || work(&session)).await
    }

    /// No crypto or I/O, so it runs inline, but it blocks while a vault write holds the lock.
    pub(crate) fn vault_read<T>(
        &self,
        access: impl FnOnce(&UnlockedVault) -> Result<T, VaultError>,
    ) -> Result<T, CoreError> {
        Ok(access(&self.vault.read())?)
    }

    /// Every write rewrites the whole encrypted file, so it runs on the blocking pool.
    ///
    /// A write after retirement would be lost, since the next session rewrites its own copy.
    pub(crate) async fn vault_write<T, F>(&self, access: F) -> Result<T, CoreError>
    where
        F: FnOnce(&mut UnlockedVault) -> Result<T, VaultError> + Send + 'static,
        T: Send + 'static,
    {
        let vault = Arc::clone(&self.vault);
        let tasks = self.tasks.clone();
        self.tasks
            .spawn_blocking(move || {
                if tasks.is_closed() {
                    return Err(CoreError::Locked);
                }
                Ok(access(&mut vault.write())?)
            })
            .await
            .map_err(task_error)?
    }

    /// The access re-derives the key with Argon2id, so it runs on the blocking pool.
    pub(crate) async fn vault_reauth<T, F>(&self, access: F) -> Result<T, CoreError>
    where
        F: FnOnce(&UnlockedVault) -> Result<T, VaultError> + Send + 'static,
        T: Send + 'static,
    {
        let vault = Arc::clone(&self.vault);
        let slot = derivation_slot().await;
        blocking(move || {
            let _slot = slot;
            access(&vault.read())
        })
        .await
    }

    pub(crate) async fn verify_password(&self, password: SecretText) -> Result<(), CoreError> {
        let password = VaultPassword::new(password);
        self.vault_reauth(move |vault| vault.verify_password(&password)).await
    }
}

#[derive(Debug)]
pub(crate) struct SessionSlot {
    current: RwLock<Option<Arc<Session>>>,
    /// Held through retirement and through creating, unlocking, editing, or deleting a
    /// wallet. Adapter publication relies on the slot's read guard instead.
    pub(crate) transition: Mutex<()>,
    state: watch::Sender<LockState>,
    timeout: watch::Sender<Duration>,
}

impl SessionSlot {
    pub(crate) fn new(timeout: Duration) -> Self {
        let (state, _) = watch::channel(LockState::Locked { reason: LockReason::Requested });
        let (timeout, _) = watch::channel(timeout);
        Self { current: RwLock::new(None), transition: Mutex::new(()), state, timeout }
    }

    /// Skips the expiry check, which background work leaves to the idle watcher.
    pub(crate) fn current(&self) -> Option<Arc<Session>> {
        self.current.read().as_ref().map(Arc::clone)
    }

    /// Holds the slot's read guard while `work` runs, so a concurrent lock can't retire
    /// `session` between the check and the work.
    pub(crate) fn while_current<T>(
        &self,
        session: &Arc<Session>,
        work: impl FnOnce() -> T,
    ) -> Result<T, CoreError> {
        let current = self.current.read();
        if current.as_ref().is_some_and(|current| Arc::ptr_eq(current, session)) {
            Ok(work())
        } else {
            Err(CoreError::Locked)
        }
    }

    /// Holds the slot's read guard while `work` runs, so a lock clears whatever it changes.
    pub(crate) fn while_open(&self, work: impl FnOnce()) {
        let current = self.current.read();
        if current.is_some() {
            work();
        }
    }

    pub(crate) fn state(&self) -> LockState {
        self.state.borrow().clone()
    }

    /// Subscribers treat every notification as a lock or unlock, so an unchanged state
    /// sends nothing.
    pub(crate) fn publish(&self, state: LockState) {
        self.state.send_if_modified(|current| {
            if *current == state {
                return false;
            }
            *current = state;
            true
        });
    }

    pub(crate) fn set_timeout(&self, timeout: Duration) {
        self.timeout.send_replace(timeout);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Idle {
    NoSession,
    Disabled,
    Wait(Duration),
    Expired,
}

impl WalletEngine {
    pub fn lock_state(&self) -> watch::Receiver<LockState> {
        self.inner.session.state.subscribe()
    }

    pub fn lock_state_now(&self) -> LockState {
        self.inner.session.state()
    }

    /// The only thing that resets the auto-lock countdown. The interface re-reads after
    /// every background event, so other operations can't count as user activity.
    pub async fn touch_session(&self) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        session.touch(self.inner.clock.as_ref());
        Ok(())
    }

    pub async fn lock_wallet(&self) {
        let _transition = self.inner.session.transition.lock().await;
        self.lock_inner(LockReason::Requested).await;
    }

    /// Every chain would sync on with nothing stored.
    pub(crate) async fn lock_for_good(&self) {
        let _transition = self.inner.session.transition.lock().await;
        self.lock_inner(LockReason::Failed).await;
        self.inner.session.publish(LockState::Locked { reason: LockReason::Failed });
    }

    /// The idle watcher and every session-scoped operation go through this, so an expired
    /// session is never usable even if the watcher is late.
    pub(crate) async fn poll_auto_lock(&self) -> bool {
        if !matches!(self.idle_check(), Idle::Expired) {
            return false;
        }
        let _transition = self.inner.session.transition.lock().await;
        if !matches!(self.idle_check(), Idle::Expired) {
            return false;
        }
        self.lock_inner(LockReason::Idle).await;
        true
    }

    /// Doesn't count as activity.
    pub(crate) async fn require_session(&self) -> Result<Arc<Session>, CoreError> {
        if self.poll_auto_lock().await {
            return Err(CoreError::Locked);
        }
        self.inner
            .session
            .current()
            .filter(|session| !session.cancel.is_cancelled())
            .ok_or(CoreError::Locked)
    }

    pub(crate) fn install_session(&self, session: Arc<Session>, wallet_name: String) {
        let cancel = session.cancel.clone();
        let wallet_id = session.wallet_id();
        *self.inner.session.current.write() = Some(session);
        self.inner.session.publish(LockState::Unlocked { wallet_id, wallet_name });
        self.spawn_idle_watch(cancel);
        tracing::info!(target: TARGET, wallet_id, "wallet unlocked");
    }

    /// The caller holds the transition lock. The retiring task keeps the send guard even
    /// if this future is dropped, so no later session can install before the old tasks
    /// drain.
    ///
    /// Announced before the wait for a broadcast, which can take minutes.
    pub(crate) async fn lock_inner(&self, reason: LockReason) {
        if let Some(session) = self.inner.session.current() {
            session.cancel.cancel();
            self.inner.session.publish(LockState::Locked { reason });
        }
        let sending = Arc::clone(&self.inner.sends).lock_owned().await;
        let Some(session) = self.inner.session.current.write().take() else {
            return;
        };
        session.tasks.close();
        let inner = Arc::clone(&self.inner);
        let retiring = self.inner.tasks.spawn(async move {
            let _sending = sending;
            session.tasks.wait().await;
            inner.chains.retire();
            inner.pending.clear();
            let wallet_id = session.wallet_id();
            drop(session);
            tracing::info!(
                target: TARGET,
                wallet_id,
                reason = reason.as_str(),
                "wallet locked"
            );
        });
        if let Err(error) = retiring.await {
            tracing::error!(target: TARGET, %error, "session retirement failed");
        }
    }

    fn idle_check(&self) -> Idle {
        let timeout = *self.inner.session.timeout.borrow();
        let Some(session) = self.inner.session.current() else {
            return Idle::NoSession;
        };
        if timeout.is_zero() {
            return Idle::Disabled;
        }
        let left = timeout.saturating_sub(session.idle(self.inner.clock.as_ref()));
        if left.is_zero() { Idle::Expired } else { Idle::Wait(left) }
    }

    /// Runs on the engine's tracker, not the session's, because it may trigger
    /// `lock_inner`, which waits for the session's tracker to drain.
    fn spawn_idle_watch(&self, cancel: CancellationToken) {
        let weak = Arc::downgrade(&self.inner);
        let mut retuned = self.inner.session.timeout.subscribe();
        self.inner.tasks.spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let engine = Self { inner };
                let left = match engine.idle_check() {
                    Idle::NoSession => return,
                    Idle::Expired => {
                        if engine.poll_auto_lock().await {
                            return;
                        }
                        continue;
                    }
                    Idle::Disabled => None,
                    Idle::Wait(left) => Some(left),
                };
                drop(engine);
                let expiry = async {
                    match left {
                        Some(left) => sleep(left.min(IDLE_RECHECK)).await,
                        None => pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    changed = retuned.changed() => if changed.is_err() { return },
                    () = expiry => {}
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::fixtures::{harness, seed_wallet};

    #[tokio::test]
    async fn debug_of_a_session_names_only_its_wallet() {
        let harness = harness().await;
        let wallet = seed_wallet(&harness.engine, "printed").await;
        let session = harness.engine.inner.session.current().expect("the new wallet is open");

        let rendered = format!("{session:?}");
        assert_eq!(rendered, format!("Session {{ wallet_id: {}, .. }}", wallet.id));
    }
}
