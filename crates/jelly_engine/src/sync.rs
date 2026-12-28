use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::FutureExt as _;
use jelly_core::{
    Address, ChainAdapter, ChainError, ChainId, ChainSyncProgress, CoreError, Deadline, KeyKind,
    TxId, WalletEvent, WatchedAddress, confirmations, full_jitter,
};
use jelly_keypair::Ed25519Key;
use jelly_store::{AddressRow, ChainStatePatch, TxFilter};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::address::list_paid_subaddresses;
use crate::chains::ChainSlot;
use crate::engine::Inner;
use crate::session::Session;
use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::sync";

const SYNC_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Exactly one runs per chain per supervision token, so a pass never overlaps itself.
#[derive(Debug)]
pub(crate) struct ChainLoop {
    pub(crate) chain: ChainId,
    pub(crate) adapter: Arc<dyn ChainAdapter>,
    pub(crate) slot: Arc<ChainSlot>,
    pub(crate) supervision: CancellationToken,
}

impl ChainLoop {
    pub(crate) async fn run(self, weak: Weak<Inner>) {
        let supervision = self.supervision.clone();
        supervision.run_until_cancelled(self.run_passes(weak)).await;
    }

    async fn run_passes(self, weak: Weak<Inner>) {
        let mut accepted = None;
        if self.slot.takes_rest_first() {
            self.rest(false).await;
        }
        loop {
            self.slot.passes_resumed().await;
            self.slot.drain_kick();
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let began_elapsed_millis = inner.clock.elapsed_millis();
            let pass = AssertUnwindSafe(self.bounded_pass(&inner, &mut accepted)).catch_unwind();
            let pass = tokio::select! {
                biased;
                // The next one reads again what this one hadn't stored.
                () = self.slot.passes_paused() => continue,
                finished = pass => finished,
            };
            let has_panicked = pass.is_err();
            let outcome = pass.unwrap_or_else(|_| {
                Err(CoreError::internal_without_source("a sync pass panicked"))
            });
            let has_synced = matches!(outcome, Ok(true));
            match outcome {
                Ok(_) => self.slot.reset_failures(),
                Err(CoreError::Locked) => return,
                Err(ref error) => {
                    tracing::warn!(
                        target: TARGET,
                        chain = self.chain.as_str(),
                        %error,
                        "sync pass failed"
                    );
                    inner.chains.status.record_failure(
                        self.chain,
                        error.code(),
                        began_elapsed_millis,
                        inner.clock.elapsed_millis(),
                    );
                    self.slot.count_failure();
                }
            }
            #[cfg(any(test, feature = "test-util"))]
            self.slot.passes.finished(outcome.err().map(|error| {
                if let CoreError::Internal { context, .. } = error {
                    context.to_owned()
                } else {
                    error.to_string()
                }
            }));
            if has_panicked {
                self.slot.rest_first();
                WalletEngine { inner }.replace_adapter(self.chain, &self.adapter);
                return;
            }
            drop(inner);
            self.rest(has_synced).await;
        }
    }

    /// Starts over when the interval changes.
    async fn rest(&self, has_synced: bool) {
        let mut poll = self.slot.poll();
        loop {
            let interval =
                (*poll.borrow_and_update()).expect("a loop starts once its interval is known");
            tokio::select! {
                biased;
                () = self.slot.kicked() => return,
                // An adapter with history left to read answers at once until its next sync.
                () = self.adapter.wait_activity(), if has_synced => return,
                Ok(()) = poll.changed() => {}
                () = sleep(wait_after(interval, self.slot.failures())) => return,
            }
        }
    }

    /// One that never returned would stop the chain until a lock, and a kick couldn't reach it.
    async fn bounded_pass(
        &self,
        inner: &Inner,
        accepted: &mut Option<Vec<AddressRow>>,
    ) -> Result<bool, CoreError> {
        let deadline = inner.clock.deadline_in(inner.config.pass_budget);
        let cutoff = inner.config.pass_budget + inner.config.pass_grace;
        timeout(cutoff, self.pass(inner, accepted, deadline)).await.unwrap_or_else(|_elapsed| {
            let operation = "a sync pass inside its deadline";
            Err(ChainError::endpoints_down(self.chain, operation, Vec::new()).into())
        })
    }

    /// Canceling the supervision token or a send drops the pass at an await. Committed batches
    /// stay atomic, and uncommitted work resumes from the last cursor.
    async fn pass(
        &self,
        inner: &Inner,
        accepted: &mut Option<Vec<AddressRow>>,
        deadline: Deadline,
    ) -> Result<bool, CoreError> {
        let chain = self.chain;
        let session = inner.session.current().ok_or(CoreError::Locked)?;
        let mut rows = inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
        if rows.is_empty() {
            inner.chains.status.set_loading(chain, false);
            inner.chains.status.forget_failures(chain);
            return Ok(false);
        }
        inner.chains.status.expect_first_pass(chain);
        // Nothing an adapter watches.
        for row in &mut rows {
            row.label = None;
            row.has_unchecked_scripts = false;
        }
        if accepted.as_ref() != Some(&rows) {
            // One the adapter refuses, or takes only in part, is handed over again.
            *accepted = None;
            let watched = watch_set(&session, rows.clone()).await?;
            if watched.is_empty() {
                inner.chains.status.set_loading(chain, false);
                return Ok(false);
            }
            self.adapter.set_watch_set(&watched).await?;
            *accepted = Some(rows);
        }

        let sink = inner.events.sink(session.wallet_id());
        let progress = self.adapter.sync(deadline, &sink).await?;
        let now_unix_secs = inner.clock.now_secs().ok();
        inner.chains.status.record_success(chain, progress, now_unix_secs);
        self.persist_progress(inner, session.wallet_id(), progress).await;
        if let Some(tip) = progress.tip_height {
            let prior_tip = self.slot.announce_tip(tip);
            announce_confirmations(inner, session.wallet_id(), chain, prior_tip, tip).await;
        }
        if list_paid_subaddresses(inner, &session, chain, self.adapter.as_ref()).await {
            // Their balances and payments come with the next pass.
            self.slot.kick();
        }
        Ok(true)
    }

    async fn persist_progress(&self, inner: &Inner, wallet_id: i64, progress: ChainSyncProgress) {
        let patch = ChainStatePatch {
            synced_height: progress.synced_height,
            is_history_complete: Some(progress.is_history_complete),
            ..ChainStatePatch::default()
        };
        if self.slot.has_stored(patch) {
            return;
        }
        match inner.store.set_chain_state(wallet_id, progress.chain, patch).await {
            Ok(()) => self.slot.record_stored(patch),
            Err(error) => tracing::warn!(
                target: TARGET,
                %error,
                "could not record how far a chain is synced"
            ),
        }
    }
}

/// Leaves out a row that no key accounts for, whose money the wallet couldn't move.
async fn watch_set(
    session: &Arc<Session>,
    rows: Vec<AddressRow>,
) -> Result<Vec<WatchedAddress>, CoreError> {
    session
        .derive(move |session| {
            let mut addresses = Vec::with_capacity(rows.len());
            for row in rows {
                let address_id = row.id;
                match watched(session, row) {
                    Ok(address) => addresses.push(address),
                    Err(error) => tracing::warn!(
                        target: TARGET,
                        address_id,
                        %error,
                        "an address isn't synced, because the wallet has no key for it"
                    ),
                }
            }
            Ok::<_, CoreError>(addresses)
        })
        .await
}

fn watched(session: &Session, row: AddressRow) -> Result<WatchedAddress, CoreError> {
    derive::verify_row(session, &row)?;
    let is_ed25519 = session.entry(row.chain).spec().key_kind == KeyKind::Ed25519Seed;
    let pubkey = if is_ed25519 {
        let key = derive::resolve_key(session, &row)?;
        Some(Ed25519Key::try_from(&key)?.public_bytes())
    } else {
        None
    };
    Ok(WatchedAddress {
        id: row.id,
        address: Address::assume_canonical(row.chain, row.address),
        source: row.source,
        pubkey,
    })
}

/// Unchanged history would otherwise leave the interface's counts stale.
///
/// Depths up to one past settled are announced so the move to settled shows. So is every
/// row unsettled at the prior tip, because a tip that jumps many blocks, as on the first
/// pass after an unlock, can carry a row straight past settled.
async fn announce_confirmations(
    inner: &Inner,
    wallet_id: i64,
    chain: ChainId,
    prior_tip: Option<u64>,
    tip: u64,
) {
    if prior_tip == Some(tip) {
        return;
    }
    let filter = TxFilter { chain: Some(chain), ..TxFilter::new(wallet_id) };
    let page = match inner.store.list_txs(filter).await {
        Ok(page) => page,
        Err(error) => {
            tracing::debug!(
                target: TARGET,
                chain = chain.as_str(),
                %error,
                "recent transactions could not be read for a confirmation refresh"
            );
            return;
        }
    };
    let ceiling = inner.table.spec(chain).settled_confirmations + 1;
    let is_announceable = |height: Option<u64>, at: u64| {
        let depth = confirmations(height, at);
        depth > 0 && depth <= ceiling
    };
    for row in page.rows {
        let is_announceable_before =
            prior_tip.is_some_and(|prior| is_announceable(row.height, prior));
        if is_announceable_before || is_announceable(row.height, tip) {
            inner.events.publish(WalletEvent::TxConfirmed(TxId::new(chain, row.txid)));
        }
    }
}

fn wait_after(interval: Duration, failures: u32) -> Duration {
    if failures == 0 { interval } else { backoff(interval, failures) }
}

/// Never sooner than after a pass that went well.
fn backoff(base: Duration, failures: u32) -> Duration {
    full_jitter((base * (1 << failures.min(16))).min(SYNC_BACKOFF_MAX)).max(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_a_failed_pass_never_runs_again_sooner_than_a_normal_one() {
        for base in [Duration::from_secs(30), Duration::from_secs(600)] {
            for failures in (1..=20).cycle().take(1_000) {
                assert!(backoff(base, failures) >= base, "{base:?} after {failures} failures");
            }
        }
    }

    #[test]
    fn backoff_never_exceeds_its_cap() {
        let base = Duration::from_secs(5);
        for failures in 1..=20 {
            assert!(backoff(base, failures) <= SYNC_BACKOFF_MAX);
        }
    }
}
