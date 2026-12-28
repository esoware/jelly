use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::sync::Arc;
#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use futures_util::FutureExt as _;
use jelly_core::{
    AdapterSet, BuildRequest, ChainAdapter, ChainId, ChainOutcome, ChainSyncProgress, Clock,
    CoreError, CursorScope, CustomToken, Deadline, ScanAdvance, ScanStream, SkipReason,
};
use jelly_store::{ChainStateRow, SyncBatch};
use jelly_vault::UnlockedVault;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::WalletEngine;
use crate::session::Session;
use crate::status::{AddressControls, LoadingChains, StaleChain, StatusBoard};
use crate::sync::ChainLoop;

const TARGET: &str = "jelly::engine::chains";

const REBUILD_DEBOUNCE: Duration = Duration::from_millis(500);

/// Reads that adapters space out cost quota, and the user can ask again at once.
const HURRY_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct BuildPlan {
    request: BuildRequest,
    states: Vec<ChainStateRow>,
    /// Chains whose adapter and loop go on as they are.
    kept: BTreeSet<ChainId>,
}

#[derive(Debug, Default)]
pub(crate) struct ChainSlot {
    kick: Notify,
    next_hurry: Mutex<Option<Deadline>>,
    /// The sends that pause the chain's passes.
    pauses: watch::Sender<usize>,
    /// Held by the running pass until its last await is over.
    pub(crate) turn: AsyncMutex<()>,
    /// The tip the last confirmation refresh counted from. The board's tip can't stand in,
    /// because in-flight progress moves it before the pass that found the block returns.
    announced_tip: Mutex<Option<u64>>,
    /// Stops the chain's loop.
    running: Mutex<CancellationToken>,
    /// Filled before the chain's first loop starts.
    poll: watch::Sender<Option<Duration>>,
    /// Failed passes in a row, over every loop the chain has had.
    failures: AtomicU32,
    /// Whether the next loop waits before its first pass.
    should_rest_first: AtomicBool,
    /// Only the loop writes it, so what equals the last one changes nothing.
    stored_progress: Mutex<Option<ChainSyncProgress>>,
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) passes: PassLog,
}

impl ChainSlot {
    pub(crate) fn kick(&self) {
        self.kick.notify_one();
    }

    fn preload_announced_tip(&self, tip: u64) {
        self.announced_tip.lock().get_or_insert(tip);
    }

    pub(crate) fn announce_tip(&self, tip: u64) -> Option<u64> {
        self.announced_tip.lock().replace(tip)
    }

    pub(crate) async fn kicked(&self) {
        self.kick.notified().await;
    }

    /// The pass about to start answers every kick before it.
    pub(crate) fn drain_kick(&self) {
        let _ = self.kick.notified().now_or_never();
    }

    fn may_hurry(&self, clock: &dyn Clock) -> bool {
        let mut next = self.next_hurry.lock();
        let is_due = next.is_none_or(|due| due.is_expired(clock));
        if is_due {
            *next = Some(clock.deadline_in(HURRY_INTERVAL));
        }
        is_due
    }

    pub(crate) async fn passes_paused(&self) {
        let _ = self.pauses.subscribe().wait_for(|&pauses| pauses > 0).await;
    }

    pub(crate) async fn passes_resumed(&self) {
        let _ = self.pauses.subscribe().wait_for(|&pauses| pauses == 0).await;
    }

    pub(crate) fn count_failure(&self) {
        self.failures.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn reset_failures(&self) {
        self.failures.store(0, Ordering::SeqCst);
    }

    pub(crate) fn failures(&self) -> u32 {
        self.failures.load(Ordering::SeqCst)
    }

    pub(crate) fn rest_first(&self) {
        self.should_rest_first.store(true, Ordering::SeqCst);
    }

    pub(crate) fn takes_rest_first(&self) -> bool {
        self.should_rest_first.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn poll(&self) -> watch::Receiver<Option<Duration>> {
        self.poll.subscribe()
    }

    /// An interval saved while the adapters were built is newer than the one they were built with.
    fn preload_poll(&self, poll: Duration) {
        self.poll.send_if_modified(|current| {
            let is_empty = current.is_none();
            current.get_or_insert(poll);
            is_empty
        });
    }

    pub(crate) fn has_stored(&self, progress: ChainSyncProgress) -> bool {
        *self.stored_progress.lock() == Some(progress)
    }

    pub(crate) fn record_stored(&self, progress: ChainSyncProgress) {
        *self.stored_progress.lock() = Some(progress);
    }

    fn stop(&self) {
        self.running.lock().cancel();
    }

    fn start(&self, session: &Session) -> CancellationToken {
        let running = session.cancel.child_token();
        self.running.lock().clone_from(&running);
        running
    }
}

/// Ends the chain's running pass, and holds back the next one until it's dropped.
#[derive(Debug)]
pub(crate) struct PassPause(Arc<ChainSlot>);

impl PassPause {
    pub(crate) fn new(slot: Arc<ChainSlot>) -> Self {
        slot.pauses.send_modify(|pauses| *pauses += 1);
        Self(slot)
    }
}

impl Drop for PassPause {
    fn drop(&mut self) {
        self.0.pauses.send_modify(|pauses| *pauses -= 1);
    }
}

#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Default)]
pub(crate) struct PassLog {
    count: AtomicU64,
    done: Notify,
    last_failure: Mutex<Option<String>>,
}

#[cfg(any(test, feature = "test-util"))]
impl PassLog {
    /// Stores the failure before counting, so a waiter that sees the pass also sees its
    /// failure.
    pub(crate) fn finished(&self, failure: Option<String>) {
        *self.last_failure.lock() = failure;
        self.count.fetch_add(1, Ordering::SeqCst);
        self.done.notify_waiters();
    }

    pub(crate) fn last_failure(&self) -> Option<String> {
        self.last_failure.lock().clone()
    }

    pub(crate) fn count(&self) -> u64 {
        self.count.load(Ordering::SeqCst)
    }

    pub(crate) async fn wait_past(&self, after: u64) {
        loop {
            let waiter = self.done.notified();
            tokio::pin!(waiter);
            waiter.as_mut().enable();
            if self.count() > after {
                return;
            }
            waiter.await;
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Chains {
    adapters: ArcSwap<AdapterSet>,
    slots: Mutex<BTreeMap<ChainId, Arc<ChainSlot>>>,
    rebuild: AsyncMutex<()>,
    /// Chains waiting for a rebuild. The next one takes them all, so requests don't queue behind
    /// each other.
    outdated: Mutex<BTreeSet<ChainId>>,
    is_debounce_pending: AtomicBool,
    /// Those of the open wallet that aren't hidden, on the chains it uses.
    shown_tokens: watch::Sender<BTreeSet<CustomToken>>,
    /// Held from reading what's shown to publishing it, so the newest read is published last.
    pub(crate) showing: AsyncMutex<()>,
    /// Held over both writes of a poll interval, so the stored one is the one in use.
    pacing: AsyncMutex<()>,
    pub(crate) status: StatusBoard,
}

impl Chains {
    pub(crate) fn show_tokens(&self, tokens: BTreeSet<CustomToken>) {
        self.shown_tokens.send_if_modified(|shown| {
            let has_changed = *shown != tokens;
            *shown = tokens;
            has_changed
        });
    }

    pub(crate) fn shown_tokens(&self) -> watch::Receiver<BTreeSet<CustomToken>> {
        self.shown_tokens.subscribe()
    }

    pub(crate) fn adapters(&self) -> Arc<AdapterSet> {
        self.adapters.load_full()
    }

    pub(crate) fn slot(&self, chain: ChainId) -> Arc<ChainSlot> {
        let mut guard = self.slots.lock();
        Arc::clone(guard.entry(chain).or_insert_with(|| Arc::new(ChainSlot::default())))
    }

    pub(crate) fn retire(&self) {
        let slots = take(&mut *self.slots.lock());
        for slot in slots.into_values() {
            slot.stop();
        }
        self.adapters.store(Arc::default());
        self.outdated.lock().clear();
        self.show_tokens(BTreeSet::new());
        self.status.clear();
    }
}

pub(crate) fn enabled_chains(states: &[ChainStateRow]) -> Vec<ChainId> {
    ChainId::ALL
        .into_iter()
        .filter(|chain| !states.iter().any(|row| row.chain == *chain && !row.enabled))
        .collect()
}

pub(crate) fn restore_heights(states: &[ChainStateRow]) -> BTreeMap<ChainId, u64> {
    states.iter().filter_map(|row| row.restore_height.map(|height| (row.chain, height))).collect()
}

pub(crate) fn poll_overrides(states: &[ChainStateRow]) -> BTreeMap<ChainId, u32> {
    states.iter().filter_map(|row| row.poll_secs.map(|poll_secs| (row.chain, poll_secs))).collect()
}

impl WalletEngine {
    pub(crate) fn adapter(&self, chain: ChainId) -> Result<Arc<dyn ChainAdapter>, CoreError> {
        match self.inner.chains.adapters().outcome(chain) {
            Some(ChainOutcome::Built(adapter)) => Ok(Arc::clone(adapter)),
            Some(&ChainOutcome::Skipped(reason)) => {
                Err(CoreError::NoAdapter { chain, reason: Some(reason) })
            }
            None => Err(CoreError::NoAdapter { chain, reason: None }),
        }
    }

    pub async fn list_enabled_chains(&self) -> Result<Vec<ChainId>, CoreError> {
        let session = self.require_session().await?;
        let states = self.inner.store.list_chain_states(session.wallet_id()).await?;
        Ok(enabled_chains(&states))
    }

    /// Empty while locked.
    pub fn loading_chains(&self) -> watch::Receiver<LoadingChains> {
        self.inner.chains.status.loading()
    }

    /// The chains that keep failing to sync, or whose results the database refuses. Empty while
    /// locked.
    pub fn stale_chains(&self) -> watch::Receiver<Vec<StaleChain>> {
        self.inner.chains.status.stale()
    }

    /// Empty while locked.
    pub fn address_controls(&self) -> watch::Receiver<AddressControls> {
        self.inner.chains.status.controls()
    }

    pub async fn set_chain_enabled(
        &self,
        chain: ChainId,
        is_enabled: bool,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        self.inner.store.set_chain_enabled(session.wallet_id(), chain, is_enabled).await?;
        self.rebuild_chains(&[chain]).await
    }

    /// `None` restores the shipped interval for the chain.
    pub async fn set_poll_interval(
        &self,
        chain: ChainId,
        poll_secs: Option<u32>,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        if poll_secs == Some(0) {
            return Err(CoreError::invalid_input("Enter at least one second."));
        }
        let _pacing = self.inner.chains.pacing.lock().await;
        self.inner.store.set_poll_secs(session.wallet_id(), chain, poll_secs).await?;
        let poll = self.poll_interval(chain, poll_secs);
        self.inner.session.while_current(&session, || {
            self.inner.chains.slot(chain).poll.send_replace(Some(poll));
        })
    }

    fn poll_interval(&self, chain: ChainId, poll_secs: Option<u32>) -> Duration {
        let shipped_secs = self.inner.table.spec(chain).poll_secs;
        Duration::from_secs(u64::from(poll_secs.unwrap_or(shipped_secs)))
    }

    /// Also the way out of a damaged scan state, whose sends in flight are then no longer followed.
    pub async fn set_restore_height(
        &self,
        chain: ChainId,
        height: Option<u64>,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        if let Some(height) = height {
            self.require_reached(chain, height)?;
        }
        if self.inner.table.spec(chain).needs_account_key {
            session.vault_write(UnlockedVault::set_state_aside).await?;
        }
        self.inner.store.set_restore_height(session.wallet_id(), chain, height).await?;
        self.rebuild_chains(&[chain]).await
    }

    /// For a user who knows when they first used a wallet, and not at which block.
    pub async fn set_restore_date(
        &self,
        chain: ChainId,
        first_used_unix_secs: i64,
    ) -> Result<(), CoreError> {
        let entry = self.inner.table.entry(chain);
        let Some(range) = entry.height_range_at(first_used_unix_secs) else {
            return Err(CoreError::Unsupported("this chain is not scanned from a height"));
        };
        if self.inner.clock.now_secs().is_ok_and(|now_secs| first_used_unix_secs > now_secs) {
            return Err(CoreError::invalid_input("Enter a date that has passed."));
        }
        self.set_restore_height(chain, Some(*range.start())).await
    }

    /// A height past the tip skips the blocks in between, and the wallet would look empty.
    fn require_reached(&self, chain: ChainId, height: u64) -> Result<(), CoreError> {
        let now_secs = self.inner.clock.now_secs().ok();
        let range =
            now_secs.and_then(|now_secs| self.inner.table.entry(chain).height_range_at(now_secs));
        // A node that is still syncing reports a tip the chain passed long ago.
        let tip = self.inner.chains.status.tip(chain);
        let tip = tip.filter(|tip| range.as_ref().is_none_or(|range| tip >= range.start()));
        match (tip, range) {
            (Some(tip), _) if height > tip => Err(CoreError::invalid_input(format!(
                "This block does not exist yet. The latest block is {tip}."
            ))),
            (None, Some(range)) if height > *range.end() => {
                Err(CoreError::invalid_input("This block does not exist yet."))
            }
            _ => Ok(()),
        }
    }

    /// Adds what earlier reads missed and deletes nothing.
    pub async fn read_history_again(&self, chain: ChainId) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let entry = self.inner.table.entry(chain);
        if !entry.spec().can_reread_history {
            return Err(CoreError::Unsupported(
                "this chain checks its whole history on every pass",
            ));
        }
        self.adapter(chain)?;
        let slot = self.inner.chains.slot(chain);
        // Both are held until the new adapter is in place, because the old one can hold its scans
        // in memory and store them again.
        let _paused = PassPause::new(Arc::clone(&slot));
        let _turn = slot.turn.lock().await;
        self.inner.events.settled().await?;
        let store = &self.inner.store;
        let rows = store.list_addresses(session.wallet_id(), Some(chain)).await?;
        let address_ids: Vec<i64> = rows.into_iter().map(|row| row.id).collect();
        let scopes = address_ids.iter().copied().map(CursorScope::Address).collect();
        let scans = store.load_scans(scopes, ScanStream::ALL.to_vec()).await?;
        let rewound = scans.into_iter().filter_map(|scan| {
            entry.rewind_scan(&scan.cursor).map(|cursor| ScanAdvance { cursor, ..scan })
        });
        let batch = SyncBatch { scans: rewound.collect(), ..SyncBatch::default() };
        store.forget_reconstructible_scans(address_ids).await?;
        store.apply_sync_batch(batch).await?;
        self.rebuild_chains(&[chain]).await
    }

    /// Only wakes the loops and never spawns a pass, so passes can't stack.
    pub async fn sync_now(&self, chain: Option<ChainId>) -> Result<Vec<ChainId>, CoreError> {
        self.require_session().await?;
        let chains = match chain {
            Some(one) => {
                self.adapter(one)?;
                vec![one]
            }
            None => self.inner.chains.adapters().built(),
        };
        for &chain in &chains {
            let slot = self.inner.chains.slot(chain);
            if let Ok(adapter) = self.adapter(chain)
                && slot.may_hurry(self.inner.clock.as_ref())
            {
                adapter.hurry();
            }
            slot.kick();
        }
        Ok(chains)
    }

    /// Without it, a chain picks up what changed in the wallet at its next timer.
    pub(crate) fn wake_chain(&self, chain: ChainId) {
        if self.adapter(chain).is_ok() {
            self.inner.chains.slot(chain).kick();
        }
    }

    pub(crate) async fn rebuild_adapters(&self) -> Result<(), CoreError> {
        self.rebuild_chains(&ChainId::ALL).await
    }

    /// Other chains keep their adapter and their loop. One without an adapter is tried again.
    ///
    /// A set built for a session that has since closed is dropped unpublished, because its
    /// adapters hold that session's keys.
    pub(crate) async fn rebuild_chains(&self, chains: &[ChainId]) -> Result<(), CoreError> {
        self.inner.chains.outdated.lock().extend(chains);
        let _serialized = self.inner.chains.rebuild.lock().await;
        let outdated = take(&mut *self.inner.chains.outdated.lock());
        if outdated.is_empty() {
            return Ok(());
        }
        let session = self.inner.session.current().ok_or(CoreError::Locked)?;
        // Read only now, so it holds the change behind every request taken above. Those still
        // waiting get their own try if it fails.
        let retry_later = |_: &CoreError| self.inner.chains.outdated.lock().extend(&outdated);
        let plan = self.build_plan(&session, &outdated).await.inspect_err(retry_later)?;

        // The send guard is held through publication, so the build sees every reservation
        // a send on the old set made.
        let _sending = session
            .cancel
            .run_until_cancelled(self.inner.sends.lock())
            .await
            .ok_or(CoreError::Locked)?;
        let mut set = session
            .cancel
            .run_until_cancelled(self.inner.builder.build(&plan.request))
            .await
            .ok_or(CoreError::Locked)?;
        let damaged = self.with_damaged_state(&session, &set);
        let reason = ChainOutcome::Skipped(SkipReason::StateDamaged);
        let named = damaged.iter().map(|&chain| (chain, reason.clone())).collect();
        set.adopt(&named, &damaged);
        // Publish the set before its heights and loops, so anything reacting to them finds
        // the adapter.
        self.inner.session.while_current(&session, || {
            set.adopt(&self.inner.chains.adapters(), &plan.kept);
            let set = Arc::new(set);
            self.inner.chains.adapters.store(Arc::clone(&set));
            for chain in ChainId::ALL.into_iter().filter(|chain| set.adapter(*chain).is_none()) {
                self.inner.chains.status.forget_failures(chain);
            }
            self.inner.chains.status.set_damaged(&damaged);
            self.preload_progress(&plan.states);
            self.start_sync_tasks(&set, &plan, &session);
        })?;
        self.show_tokens(&session).await
    }

    /// The chains that could not be built because their state is damaged. A builder sees only that
    /// their cursors can't be read.
    fn with_damaged_state(&self, session: &Session, set: &AdapterSet) -> BTreeSet<ChainId> {
        if session.vault_read(UnlockedVault::check_state).is_ok() {
            return BTreeSet::new();
        }
        let has_failed = |chain: &ChainId| {
            self.inner.table.spec(*chain).needs_account_key
                && matches!(
                    set.outcome(*chain),
                    Some(ChainOutcome::Skipped(SkipReason::BuildFailed))
                )
        };
        ChainId::ALL.into_iter().filter(has_failed).collect()
    }

    /// A panic can leave an adapter's memory half changed, so nothing uses `broken` again. What
    /// it stored is whole, and the new adapter starts from there.
    pub(crate) fn replace_adapter(&self, chain: ChainId, broken: &Arc<dyn ChainAdapter>) {
        let others = ChainId::ALL.into_iter().filter(|other| *other != chain).collect();
        self.inner.chains.adapters.rcu(|published| {
            if !published.adapter(chain).is_some_and(|current| Arc::ptr_eq(current, broken)) {
                return Arc::clone(published);
            }
            let mut remaining = AdapterSet::default();
            remaining.adopt(published, &others);
            Arc::new(remaining)
        });
        let engine = self.clone();
        let cancel = self.inner.cancel.clone();
        self.inner.tasks.spawn(async move {
            loop {
                match engine.rebuild_chains(&[chain]).await {
                    Ok(()) | Err(CoreError::Locked) => return,
                    Err(error) => tracing::warn!(
                        target: TARGET,
                        chain = chain.as_str(),
                        %error,
                        "could not replace an adapter that panicked"
                    ),
                }
                let delay = sleep(engine.inner.config.retry_delay);
                if cancel.run_until_cancelled(delay).await.is_none() {
                    return;
                }
            }
        });
    }

    pub fn endpoints_changed(&self, chains: &[ChainId]) {
        self.inner.chains.outdated.lock().extend(chains);
        if self.inner.chains.is_debounce_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let cancel = self.inner.cancel.clone();
        self.inner.tasks.spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = sleep(REBUILD_DEBOUNCE) => {}
            }
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.chains.is_debounce_pending.store(false, Ordering::SeqCst);
            let engine = Self { inner };
            if engine.inner.session.current().is_none() {
                return;
            }
            if let Err(error) = engine.rebuild_chains(&[]).await {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    "could not rebuild the adapters"
                );
            }
        });
    }

    fn preload_progress(&self, states: &[ChainStateRow]) {
        for state in states {
            if let Some(height) = state.tip_height {
                self.inner.chains.status.preload_tip(state.chain, height);
                self.inner.chains.slot(state.chain).preload_announced_tip(height);
            }
            if state.is_history_complete {
                self.inner.chains.status.preload_complete_history(state.chain);
            }
        }
    }

    async fn build_plan(
        &self,
        session: &Session,
        outdated: &BTreeSet<ChainId>,
    ) -> Result<BuildPlan, CoreError> {
        let wallet_id = session.wallet_id();
        let states = self.inner.store.list_chain_states(wallet_id).await?;
        let rows = self.inner.store.list_tokens(wallet_id).await?;
        let tokens: Vec<CustomToken> = rows.into_iter().map(|row| row.token).collect();
        let (proxy, api_keys) =
            self.inner.settings.read(|stored| (stored.proxy.clone(), stored.api_keys())).await;
        let published = self.inner.chains.adapters();
        let (kept, chains): (Vec<ChainId>, Vec<ChainId>) = enabled_chains(&states)
            .into_iter()
            .partition(|chain| !outdated.contains(chain) && published.adapter(*chain).is_some());
        Ok(BuildPlan {
            request: BuildRequest {
                chains,
                cursors: self.cursors(wallet_id),
                api_keys,
                proxy,
                restore_heights: restore_heights(&states),
                account_keys: session.account_keys(),
                imported_accounts: session.imported_accounts().clone(),
                tokens,
            },
            states,
            kept: kept.into_iter().collect(),
        })
    }

    fn start_sync_tasks(&self, set: &AdapterSet, plan: &BuildPlan, session: &Session) {
        let is_replaced = |chain: &ChainId| !plan.kept.contains(chain);
        for (_, slot) in
            self.inner.chains.slots.lock().iter().filter(|(chain, _)| is_replaced(chain))
        {
            slot.stop();
        }
        let poll_secs = poll_overrides(&plan.states);
        for (chain, adapter) in set.adapters().filter(|(chain, _)| is_replaced(chain)) {
            let slot = self.inner.chains.slot(chain);
            slot.preload_poll(self.poll_interval(chain, poll_secs.get(&chain).copied()));
            let supervision = slot.start(session);
            let chain_loop = ChainLoop { chain, adapter: Arc::clone(adapter), slot, supervision };
            session.tasks.spawn(chain_loop.run(Arc::downgrade(&self.inner)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(chain: ChainId, is_enabled: bool) -> ChainStateRow {
        ChainStateRow {
            chain,
            enabled: is_enabled,
            poll_secs: None,
            restore_height: None,
            tip_height: None,
            is_history_complete: false,
        }
    }

    #[test]
    fn a_chain_with_no_row_is_enabled() {
        assert_eq!(enabled_chains(&[]), ChainId::ALL.to_vec());
    }

    #[test]
    fn only_a_row_that_says_no_disables_a_chain() {
        let states = [row(ChainId::Monero, false), row(ChainId::Bitcoin, true)];
        let enabled = enabled_chains(&states);
        assert!(enabled.contains(&ChainId::Bitcoin));
        assert!(!enabled.contains(&ChainId::Monero));
    }
}
