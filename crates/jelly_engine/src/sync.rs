use std::future::ready;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::FutureExt as _;
use jelly_core::{
    Address, ChainAdapter, ChainError, ChainId, ChainSyncProgress, CoreError, Deadline, KeyKind,
    Subaddresses, TxId, WalletEvent, WatchedAddress, confirmations, full_jitter,
};
use jelly_keypair::Ed25519Key;
use jelly_store::{AddressRow, ChainStatePatch, MinedTx};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::chains::ChainSlot;
use crate::engine::Inner;
use crate::session::Session;
use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::sync";

const SYNC_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Each write costs an fsync, and a fast chain has a new tip on every pass.
const TIP_WRITE_INTERVAL: Duration = Duration::from_secs(60);

/// What a loop last stored of its progress.
#[derive(Debug, Default)]
struct Written {
    progress: ChainStatePatch,
    next_tip_due: Option<Deadline>,
}

/// Exactly one runs per chain per supervision token, so a pass never overlaps itself.
#[derive(Debug)]
pub(crate) struct ChainLoop {
    pub(crate) chain: ChainId,
    pub(crate) adapter: Arc<dyn ChainAdapter>,
    pub(crate) slot: Arc<ChainSlot>,
    pub(crate) supervision: CancellationToken,
    pub(crate) network_returned: watch::Receiver<()>,
    pub(crate) poll: Duration,
}

impl ChainLoop {
    pub(crate) async fn run(mut self, weak: Weak<Inner>) {
        let mut failures: u32 = 0;
        let mut written = Written::default();
        while let Some(inner) = weak.upgrade() {
            self.network_returned.mark_unchanged();
            let interrupted = self.slot.interrupt.notified();
            let pass = async {
                let _turn = self.slot.turn.lock().await;
                let pass = AssertUnwindSafe(self.pass(&inner, &mut written)).catch_unwind();
                tokio::select! {
                    biased;
                    () = interrupted => None,
                    outcome = pass => Some(outcome.unwrap_or_else(|_| {
                        Err(CoreError::internal_without_source("a sync pass panicked"))
                    })),
                }
            };
            let Some(outcome) = self.supervision.run_until_cancelled(pass).await else {
                break;
            };
            // A send ended it. The next one waits for the send and reads the same again.
            let Some(outcome) = outcome else {
                continue;
            };
            let has_synced = matches!(outcome, Ok(Some(_)));
            let is_behind = matches!(outcome, Ok(Some(progress)) if progress.is_behind);
            // Adding an address kicks the loop.
            let has_no_address = matches!(outcome, Ok(None));
            let wait = match outcome {
                Ok(_) => {
                    failures = 0;
                    inner.chains.status.set_stale(self.chain, None);
                    self.poll
                }
                Err(CoreError::Locked) => break,
                Err(ref error) => {
                    tracing::warn!(
                        target: TARGET,
                        chain = self.chain.as_str(),
                        %error,
                        "sync pass failed"
                    );
                    failures = failures.saturating_add(1);
                    // A chain that fails for a moment recovers by itself.
                    if failures > 1 {
                        inner.chains.status.set_stale(self.chain, Some(error.code()));
                    }
                    backoff(self.poll, failures)
                }
            };
            drop(inner);
            #[cfg(any(test, feature = "test-util"))]
            self.slot.passes.finished(outcome.err().map(|error| {
                if let CoreError::Internal { context, .. } = error {
                    context.to_owned()
                } else {
                    error.to_string()
                }
            }));

            tokio::select! {
                biased;
                () = self.supervision.cancelled() => break,
                () = self.slot.kicked() => {}
                Ok(()) = self.network_returned.changed(), if failures > 0 => {}
                () = ready(()), if is_behind => {}
                () = self.adapter.wait_activity(), if has_synced => {}
                () = sleep(wait), if !has_no_address => {}
            }
        }
    }

    /// Canceling the supervision token drops the pass at an await. Committed batches stay
    /// atomic, and uncommitted work resumes from the last cursor.
    ///
    /// `None` for a chain without an address.
    async fn pass(
        &self,
        inner: &Arc<Inner>,
        written: &mut Written,
    ) -> Result<Option<ChainSyncProgress>, CoreError> {
        let chain = self.chain;
        let session = inner.session.current().ok_or(CoreError::Locked)?;
        let rows = inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
        if rows.is_empty() {
            inner.chains.status.set_loading(chain, false);
            return Ok(None);
        }
        inner.chains.status.expect_first_pass(chain);
        self.adapter.set_watch_set(&watch_set(&session, rows).await?).await?;

        let losses = inner.events.losses();
        let sink = inner.events.sink(session.wallet_id());
        let deadline = inner.clock.deadline_in(inner.config.pass_budget);
        let watchdog = inner.config.pass_budget + inner.config.pass_grace;
        let pass = timeout(watchdog, self.adapter.sync(deadline, &sink)).await;
        let progress = pass.unwrap_or_else(|_elapsed| {
            Err(ChainError::endpoints_down(chain, "a pass inside its budget", Vec::new()))
        })?;
        inner.events.stored_since(losses).await?;
        inner.chains.status.record_success(chain, progress, inner.clock.now_secs().ok());
        self.persist_progress(inner, session.wallet_id(), progress, written).await;
        if let Some(tip) = progress.tip_height {
            let prior_tip = self.slot.announce_tip(tip);
            announce_confirmations(inner, session.wallet_id(), chain, prior_tip, tip).await;
        }
        // Another copy of the wallet can be paid on subaddresses that this one never made.
        let engine = WalletEngine { inner: Arc::clone(inner) };
        for (major, minors) in self.adapter.subaddresses().map_or_default(Subaddresses::unlisted) {
            for minor in minors {
                match engine.insert_subaddress(&session, chain, major, minor, None).await {
                    Ok(_) | Err(CoreError::AlreadyExists { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(Some(progress))
    }

    /// Only this writes these columns. A tip can wait, since it only stands in until the first
    /// pass after an unlock.
    async fn persist_progress(
        &self,
        inner: &Inner,
        wallet_id: i64,
        progress: ChainSyncProgress,
        written: &mut Written,
    ) {
        let progress = ChainStatePatch {
            synced_height: progress.tip_height.or(written.progress.synced_height),
            is_history_complete: Some(progress.is_history_complete),
            ..ChainStatePatch::default()
        };
        let is_due = progress.is_history_complete != written.progress.is_history_complete
            || written.next_tip_due.is_none_or(|due| due.is_expired(inner.clock.as_ref()));
        if !is_due || progress == written.progress {
            return;
        }
        match inner.store.set_chain_state(wallet_id, self.chain, progress).await {
            Ok(()) => {
                let next_tip_due = Some(inner.clock.deadline_in(TIP_WRITE_INTERVAL));
                *written = Written { progress, next_tip_due };
            }
            Err(error) => tracing::warn!(
                target: TARGET,
                %error,
                "could not record how far a chain is synced"
            ),
        }
    }
}

async fn watch_set(
    session: &Arc<Session>,
    rows: Vec<AddressRow>,
) -> Result<Vec<WatchedAddress>, CoreError> {
    session
        .derive(move |session| {
            rows.into_iter()
                .map(|row| {
                    let is_ed25519 =
                        session.entry(row.chain).spec().key_kind == KeyKind::Ed25519Seed;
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
                })
                .collect::<Result<_, CoreError>>()
        })
        .await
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
    let mined = match inner.store.newest_mined(wallet_id, chain).await {
        Ok(mined) => mined,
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
    let is_announceable = |height: u64, at: u64| {
        let depth = confirmations(Some(height), at);
        depth > 0 && depth <= ceiling
    };
    for MinedTx { txid, height } in mined {
        let is_announceable_before = prior_tip.is_some_and(|prior| is_announceable(height, prior));
        if is_announceable_before || is_announceable(height, tip) {
            inner.events.publish(WalletEvent::TxConfirmed(TxId::new(chain, txid)));
        }
    }
}

/// Never sooner than after a pass that went well.
fn backoff(base: Duration, failures: u32) -> Duration {
    full_jitter((base * (1 << failures.min(16))).min(SYNC_BACKOFF_MAX)).max(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_never_exceeds_its_cap() {
        let base = Duration::from_secs(5);
        for failures in 1..=20 {
            assert!(backoff(base, failures) <= SYNC_BACKOFF_MAX);
        }
    }

    #[test]
    fn bug_a_failed_pass_never_runs_again_sooner_than_a_normal_one() {
        for base in [Duration::from_secs(30), Duration::from_secs(600)] {
            for failures in (1..=20).cycle().take(1_000) {
                assert!(backoff(base, failures) >= base, "{base:?} after {failures} failures");
            }
        }
    }
}
