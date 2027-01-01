use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem::{replace, take};
use std::sync::Arc;
#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jelly_core::{
    AdapterSet, BuildRequest, ChainAdapter, ChainId, ChainOutcome, CoreError, CursorScope,
    CustomToken, ScanAdvance, ScanStream,
};
use jelly_store::{ChainStatePatch, ChainStateRow, Patch};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::WalletEngine;
use crate::session::Session;
use crate::status::{LoadingChains, StaleChain, StatusBoard};
use crate::sync::ChainLoop;

const TARGET: &str = "jelly::engine::chains";

const REBUILD_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug)]
struct BuildPlan {
    request: BuildRequest,
    /// Chains whose adapter and loop go on as they are.
    kept: BTreeSet<ChainId>,
}

#[derive(Debug, Default)]
pub(crate) struct ChainSlot {
    kick: Notify,
    /// Held by a running pass, and by whatever paused it.
    pub(crate) turn: Arc<AsyncMutex<()>>,
    pub(crate) interrupt: Notify,
    /// The tip the last confirmation refresh counted from. The board's tip can't stand in,
    /// because in-flight progress moves it before the pass that found the block returns.
    announced_tip: Mutex<Option<u64>>,
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) passes: PassLog,
}

impl ChainSlot {
    pub(crate) fn kick(&self) {
        self.kick.notify_one();
    }

    /// Ends the running pass and holds back the next one, since some adapters make a send wait for
    /// the pass, which can take minutes.
    pub(crate) async fn pause(&self) -> OwnedMutexGuard<()> {
        self.interrupt.notify_waiters();
        Arc::clone(&self.turn).lock_owned().await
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
    adapters: RwLock<Arc<AdapterSet>>,
    slots: Mutex<HashMap<ChainId, Arc<ChainSlot>>>,
    supervision: Mutex<BTreeMap<ChainId, CancellationToken>>,
    rebuild: AsyncMutex<()>,
    /// Chains waiting for a rebuild. The next one takes them all, so requests don't queue behind
    /// each other.
    outdated: Mutex<BTreeSet<ChainId>>,
    /// Waiting out a debounce, which is pending while any is here. From `outdated`, another
    /// rebuild would take them early.
    edited: Mutex<BTreeSet<ChainId>>,
    /// Those of the open wallet that aren't hidden, on the chains it uses.
    shown_tokens: watch::Sender<BTreeSet<CustomToken>>,
    /// Held from reading what's shown to publishing it, so the newest read is published last.
    pub(crate) showing: AsyncMutex<()>,
    /// Held from reading the poll intervals until their loops start, so the newest read wins.
    pacing: AsyncMutex<()>,
    network_returned: watch::Sender<()>,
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
        Arc::clone(&self.adapters.read())
    }

    pub(crate) fn slot(&self, chain: ChainId) -> Arc<ChainSlot> {
        let mut guard = self.slots.lock();
        Arc::clone(guard.entry(chain).or_insert_with(|| Arc::new(ChainSlot::default())))
    }

    /// `None` once a rebuild has replaced `adapter`.
    pub(crate) fn supervision_of(
        &self,
        chain: ChainId,
        adapter: &Arc<dyn ChainAdapter>,
    ) -> Option<CancellationToken> {
        // Taken before the comparison, since a rebuild publishes its adapter and then cancels this.
        let running = self.supervision.lock().get(&chain).cloned()?;
        let is_published = matches!(
            self.adapters().outcome(chain),
            Some(ChainOutcome::Built(published)) if Arc::ptr_eq(published, adapter)
        );
        is_published.then_some(running)
    }

    pub(crate) fn retire(&self) {
        let previous = take(&mut *self.supervision.lock());
        for running in previous.into_values() {
            running.cancel();
        }
        let _retired = take(&mut *self.adapters.write());
        self.slots.lock().clear();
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

    /// Empty while locked.
    pub fn stale_chains(&self) -> watch::Receiver<Vec<StaleChain>> {
        self.inner.chains.status.stale()
    }

    pub async fn set_chain_enabled(
        &self,
        chain: ChainId,
        is_enabled: bool,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let patch = ChainStatePatch { enabled: Some(is_enabled), ..ChainStatePatch::default() };
        self.inner.store.set_chain_state(session.wallet_id(), chain, patch).await?;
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
        let patch = ChainStatePatch {
            poll_secs: Patch::set_or_clear(poll_secs),
            ..ChainStatePatch::default()
        };
        self.inner.store.set_chain_state(session.wallet_id(), chain, patch).await?;
        let _latest = self.inner.chains.pacing.lock().await;
        let states = self.inner.store.list_chain_states(session.wallet_id()).await?;
        self.inner.session.while_current(&session, || {
            let set = self.inner.chains.adapters();
            let kept = set.built().into_iter().filter(|built| *built != chain).collect();
            self.start_sync_tasks(&set, &kept, &poll_overrides(&states), &session);
        })
    }

    pub async fn set_restore_height(
        &self,
        chain: ChainId,
        height: Option<u64>,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let now_unix_secs = self.inner.clock.now_secs().ok();
        let reached =
            now_unix_secs.and_then(|now| self.inner.table.entry(chain).height_range_at(now));
        if let Some((height, reached)) = height.zip(reached) {
            // A node that is still syncing reports an old tip.
            let tip = self.inner.chains.status.tip(chain).filter(|tip| tip >= reached.start());
            if height > tip.unwrap_or_else(|| *reached.end()) {
                return Err(CoreError::invalid_input(tip.map_or_else(
                    || String::from("This block does not exist yet."),
                    |tip| format!("The newest block Jelly has seen is {tip}."),
                )));
            }
        }
        let patch = ChainStatePatch {
            restore_height: Patch::set_or_clear(height),
            ..ChainStatePatch::default()
        };
        self.inner.store.set_chain_state(session.wallet_id(), chain, patch).await?;
        self.rebuild_chains(&[chain]).await
    }

    pub async fn set_restore_date(
        &self,
        chain: ChainId,
        first_used_unix_secs: i64,
    ) -> Result<(), CoreError> {
        let range = self.inner.table.entry(chain).height_range_at(first_used_unix_secs);
        let range =
            range.ok_or(CoreError::Unsupported("this chain is not scanned from a height"))?;
        if self.inner.clock.now_secs().is_ok_and(|now| first_used_unix_secs > now) {
            return Err(CoreError::invalid_input("Enter a date that has passed."));
        }
        self.set_restore_height(chain, Some(*range.start())).await
    }

    pub async fn read_history_again(&self, chain: ChainId) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        // The old adapter would store its scans again, so its loop ends first.
        let running = self.inner.chains.supervision.lock().remove(&chain);
        if let Some(running) = running {
            running.cancel();
        }
        drop(self.inner.chains.slot(chain).pause().await);
        let forgetting = async {
            self.inner.events.settled().await?;
            let store = &self.inner.store;
            let rows = store.list_addresses(session.wallet_id(), Some(chain)).await?;
            let address_ids: Vec<i64> = rows.into_iter().map(|row| row.id).collect();
            let scopes = address_ids.iter().copied().map(CursorScope::Address).collect();
            let entry = self.inner.table.entry(chain);
            let scans = store.load_scans(scopes, ScanStream::ALL.to_vec()).await?;
            let rewound: Vec<ScanAdvance> = scans
                .into_iter()
                .filter_map(|scan| {
                    entry.rewind_scan(&scan.cursor).map(|cursor| ScanAdvance { cursor, ..scan })
                })
                .collect();
            store
                .transact(move |writer| {
                    writer.forget_reconstructible_scans(&address_ids)?;
                    rewound.iter().try_for_each(|advance| writer.put_scan(advance))
                })
                .await?;
            Ok::<_, CoreError>(())
        };
        let forgotten = forgetting.await;
        self.rebuild_chains(&[chain]).await.and(forgotten)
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
            if let Ok(adapter) = self.adapter(chain) {
                adapter.hurry();
            }
            self.inner.chains.slot(chain).kick();
        }
        Ok(chains)
    }

    /// For a return to the window. The loops ran on meanwhile, so quiet histories keep their own
    /// timers.
    pub async fn wake_chains(&self) -> Result<(), CoreError> {
        self.require_session().await?;
        for chain in self.inner.chains.adapters().built() {
            self.inner.chains.slot(chain).kick();
        }
        Ok(())
    }

    /// Wakes only the loops that wait out a failure.
    pub fn network_returned(&self) {
        self.inner.chains.network_returned.send_replace(());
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
        // Read after the build, which an interval saved meanwhile doesn't wait for.
        let _latest = self.inner.chains.pacing.lock().await;
        let states = self
            .inner
            .store
            .list_chain_states(session.wallet_id())
            .await
            .map_err(CoreError::from)
            .inspect_err(retry_later)?;
        // Publish the set before its heights and loops, so anything reacting to them finds
        // the adapter.
        self.inner.session.while_current(&session, || {
            set.adopt(&self.inner.chains.adapters(), &plan.kept);
            let set = Arc::new(set);
            let _replaced = replace(&mut *self.inner.chains.adapters.write(), Arc::clone(&set));
            for chain in ChainId::ALL.into_iter().filter(|chain| set.adapter(*chain).is_none()) {
                self.inner.chains.status.set_stale(chain, None);
            }
            self.preload_progress(&states);
            self.start_sync_tasks(&set, &plan.kept, &poll_overrides(&states), &session);
        })?;
        self.show_tokens(&session).await
    }

    pub fn endpoints_changed(&self, chains: &[ChainId]) {
        {
            let mut edited = self.inner.chains.edited.lock();
            let is_debounce_pending = !edited.is_empty();
            edited.extend(chains);
            if is_debounce_pending {
                return;
            }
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
            let edited: Vec<ChainId> = take(&mut *inner.chains.edited.lock()).into_iter().collect();
            let engine = Self { inner };
            if engine.inner.session.current().is_none() {
                return;
            }
            if let Err(error) = engine.rebuild_chains(&edited).await {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    "could not rebuild the adapter set"
                );
            }
        });
    }

    fn preload_progress(&self, states: &[ChainStateRow]) {
        for state in states {
            if let Some(height) = state.synced_height {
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
        let wallet = self.inner.store.get_wallet(wallet_id).await?;
        let states = self.inner.store.list_chain_states(wallet_id).await?;
        let tokens = self.inner.store.list_bare_tokens(wallet_id).await?;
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
                wallet_created_at_unix_secs: wallet.created_at_unix_secs,
                account_keys: session.account_keys(),
                tokens,
            },
            kept: kept.into_iter().collect(),
        })
    }

    fn start_sync_tasks(
        &self,
        set: &AdapterSet,
        kept: &BTreeSet<ChainId>,
        poll_secs: &BTreeMap<ChainId, u32>,
        session: &Session,
    ) {
        let mut supervision = self.inner.chains.supervision.lock();
        supervision.retain(|chain, running| {
            let is_kept = kept.contains(chain);
            if !is_kept {
                running.cancel();
            }
            is_kept
        });
        for (chain, adapter) in set.adapters().filter(|(chain, _)| !kept.contains(chain)) {
            let running = session.cancel.child_token();
            supervision.insert(chain, running.clone());
            let default_secs = self.inner.table.spec(chain).poll_secs;
            let interval_secs = poll_secs.get(&chain).copied().unwrap_or(default_secs);
            let chain_loop = ChainLoop {
                chain,
                adapter: Arc::clone(adapter),
                slot: self.inner.chains.slot(chain),
                supervision: running,
                network_returned: self.inner.chains.network_returned.subscribe(),
                poll: Duration::from_secs(u64::from(interval_secs)),
            };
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
            synced_height: None,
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
