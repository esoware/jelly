use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bitcoin::{ScriptBuf, Transaction, Txid};
use jelly_core::{
    Clock, Deadline, EndpointLabel, FailureKind, FeeRate, RejectionKind, RetryPolicy,
    is_too_young_to_lag,
};
use jelly_electrum::{
    ElectrumClient, ElectrumError, EstimationMode, HistogramBucket, HistoryEntry, MAX_BATCH,
    MempoolInfo, OldBlocks, Tip, classify_broadcast,
};
use jelly_net::{Endpoint, EndpointOrigin, NetError, Pool, Standing};
use parking_lot::Mutex;
use tokio::join;
use tokio::time::timeout;

use crate::error::{UtxoError, classify};
use crate::original::Original;
use crate::pass::{Fetched, Snapshot, WatchedScript};
use crate::prevout::PrevoutMap;

const MAX_REFUSALS: usize = 3;

/// A node whose newest block is older has stopped, or the chain has. Electrum's figure.
const STALE_AFTER_SECONDS: i64 = 8 * 3_600;

/// The newest blocks of two servers that keep up can be one apart, and Bitcoin's can take over an
/// hour.
const TIPS_APART_SECONDS: u32 = 2 * 3_600;

/// Long enough for a node to catch up, short enough that a user's own server isn't left for good.
const DEMOTED_FOR: Duration = Duration::from_mins(10);

/// How long a broadcast that one server left unclear waits for another to be ready and answer.
const NEXT_SERVER_WITHIN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
pub(super) struct Horizon {
    pub(super) highest_seen: u32,
    /// `None` when the system clock can't be read.
    pub(super) now_unix_seconds: Option<i64>,
    pub(super) block_interval_seconds: u32,
}

impl Horizon {
    fn age_seconds(self, tip: Tip) -> Option<i64> {
        Some(self.now_unix_seconds?.saturating_sub(i64::from(tip.unix_seconds)))
    }

    /// An earlier server may have overstated `highest_seen`, as a tip too young to lag that far
    /// shows.
    fn is_past(self, tip: Tip) -> bool {
        let lag_blocks = self.highest_seen.saturating_sub(tip.height);
        let is_young = self.age_seconds(tip).is_some_and(|age_seconds| {
            is_too_young_to_lag(lag_blocks, age_seconds, self.block_interval_seconds)
        });
        lag_blocks > 0 && !is_young
    }

    fn is_stale(self, tip: Tip) -> bool {
        self.age_seconds(tip).is_some_and(|age_seconds| age_seconds > STALE_AFTER_SECONDS)
    }
}

/// Why no server took a transaction.
#[derive(Debug)]
pub(super) struct Refused {
    pub(super) error: Box<UtxoError>,
    /// One of them may have it all the same.
    pub(super) can_be_kept: bool,
}

#[derive(Debug)]
pub(super) struct Listed {
    pub(super) server: EndpointLabel,
    tip: Tip,
    pub(super) histories: Vec<Option<Vec<HistoryEntry>>>,
}

#[derive(Debug)]
pub(super) struct UtxoClient {
    pool: Arc<Pool<ElectrumClient>>,
    clock: Arc<dyn Clock>,
    demoted: Mutex<HashMap<EndpointLabel, Deadline>>,
    suspect: Mutex<Option<Deadline>>,
}

impl UtxoClient {
    pub(super) fn new(pool: Arc<Pool<ElectrumClient>>, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock, demoted: Mutex::default(), suspect: Mutex::default() }
    }

    /// Asks every other server first for a while. Its answers came in time, so its health says
    /// nothing.
    pub(super) fn demote(&self, server: &EndpointLabel) {
        let until = self.clock.deadline_in(DEMOTED_FOR);
        self.demoted.lock().insert(server.clone(), until);
    }

    /// For what an honest server can do too. Only one at a time, or it could push back every server
    /// in turn.
    pub(super) fn suspect(&self, server: &EndpointLabel) {
        let mut suspect = self.suspect.lock();
        if suspect.is_none_or(|until| until.is_expired(self.clock.as_ref())) {
            *suspect = Some(self.clock.deadline_in(DEMOTED_FOR));
            self.demote(server);
        }
    }

    fn standing(&self, endpoint: &Endpoint) -> Standing {
        let demoted = self.demoted.lock();
        let until = demoted.get(endpoint.label());
        if until.is_some_and(|until| !until.is_expired(self.clock.as_ref())) {
            Standing::Fallback
        } else {
            Standing::Preferred
        }
    }

    pub(super) async fn tip_height(&self) -> Result<u32, UtxoError> {
        self.call("tip", async |client| Ok(client.tip().await?.height)).await
    }

    pub(super) async fn mempool_info(&self) -> Result<MempoolInfo, UtxoError> {
        self.call("mempool info", async |client| Ok(client.mempool_info().await?)).await
    }

    pub(super) async fn estimate_fee(
        &self,
        target_blocks: u16,
        mode: EstimationMode,
    ) -> Result<Option<FeeRate>, UtxoError> {
        self.call("fee estimate", async |client| {
            Ok(client.estimate_fee(target_blocks, mode).await?)
        })
        .await
    }

    pub(super) async fn fee_histogram(&self) -> Result<Vec<HistogramBucket>, UtxoError> {
        self.call("fee histogram", async |client| Ok(client.fee_histogram().await?)).await
    }

    /// Fetches the funding too, so a bump prices the original from its inputs rather
    /// than a fee the server reports.
    pub(super) async fn original(&self, txid: Txid) -> Result<Original, UtxoError> {
        let lacking = |error: ElectrumError| {
            if let ElectrumError::Rpc { ref endpoint, .. } = error {
                let detail = "it does not have the transaction";
                return UtxoError::Net(NetError::passed_over(endpoint, detail));
            }
            UtxoError::Electrum(error)
        };
        self.call("original transaction", async |client| {
            let mut fetched = client.txs(&[txid]).await?;
            let tx = fetched.pop().expect("the client refuses a short batch").map_err(lacking)?;
            let parents: BTreeSet<Txid> =
                tx.input.iter().map(|txin| txin.previous_output.txid).collect();
            let parents: Vec<Txid> = parents.into_iter().collect();
            let funding = client.txs(&parents).await?.into_iter();
            let funding = funding.collect::<Result<Vec<Transaction>, _>>().map_err(lacking)?;
            Original::new(tx, PrevoutMap::index(&funding))
                .map_err(|error| UtxoError::from_server(client.label(), error))
        })
        .await
        .map_err(|error| {
            if let UtxoError::Net(NetError::AllFailed { ref attempts, .. }) = error
                && attempts.iter().all(|attempt| attempt.kind == FailureKind::MissingData)
            {
                return UtxoError::LostOriginal { txid };
            }
            error
        })
    }

    /// Whether each script has a history. A server refuses only one that is too long for it.
    pub(super) async fn used(&self, scripts: &[ScriptBuf]) -> Result<Vec<bool>, UtxoError> {
        self.call("address history", async |client| {
            let histories = client.histories(scripts).await?;
            Ok(histories
                .into_iter()
                .map(|history| history.map_or(true, |entries| !entries.is_empty()))
                .collect())
        })
        .await
    }

    /// Goes on to the next server until one has `tx` or refuses it for good, three at most.
    ///
    /// A server that never answers, or answers nothing clear, may have it. From then on no refusal
    /// is the last word. Every chain's node uses Bitcoin Core's reasons.
    pub(super) async fn broadcast(&self, tx: &Transaction) -> Result<(), Refused> {
        let asked: Mutex<Vec<EndpointLabel>> = Mutex::default();
        let standing = |endpoint: &Endpoint| {
            if asked.lock().contains(endpoint.label()) {
                Standing::Excluded
            } else {
                self.standing(endpoint)
            }
        };
        let offer = async |client: Arc<ElectrumClient>| {
            asked.lock().push(client.label().clone());
            client.broadcast(tx).await.map(drop).map_err(NetError::from)
        };
        let mut can_be_kept = false;
        let mut failure = None;
        while asked.lock().len() < MAX_REFUSALS {
            let known = asked.lock().len();
            let walk =
                self.pool.broadcast_once_ranked("broadcast", classify_broadcast, standing, offer);
            // With one answer at hand, a server that rests isn't worth waiting for.
            let wait = if known == 0 { Duration::MAX } else { NEXT_SERVER_WITHIN };
            let Ok(sent) = timeout(wait, walk).await else {
                can_be_kept |= asked.lock().len() > known;
                break;
            };
            let error = match sent {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            let is_unsent = error.is_unsent();
            let error = UtxoError::from_net(error);
            let Some(rejection) = error.rejection() else {
                if is_unsent {
                    failure.get_or_insert(error);
                    break;
                }
                can_be_kept = true;
                failure = Some(error);
                continue;
            };
            if rejection.retry == RetryPolicy::AlreadyLanded {
                return Ok(());
            }
            if rejection.kind == RejectionKind::NotYetFinal {
                // It lacks the newest block, which the locktime names.
                failure.get_or_insert(error);
            } else if rejection.retry.proves_absent() {
                failure = Some(error);
                break;
            } else {
                can_be_kept = true;
                failure = Some(error);
            }
        }
        let error = failure.expect("the first server failed, or this had returned");
        Err(Refused { error: Box::new(error), can_be_kept })
    }

    /// The subscription waits outside the pool, so the per-attempt timeout can't cut it
    /// off or count it as slowness.
    pub(super) async fn watch_client(&self) -> Result<Arc<ElectrumClient>, UtxoError> {
        self.call("watch", async |client| Ok(client)).await
    }

    /// A server that is behind would give back coins spent since. It may only be catching up, so it
    /// is passed over rather than failed.
    ///
    /// Servers limit an address's history differently, so another may serve one this one refuses.
    /// An old tip can also mean that the clock is wrong or the chain has stalled, so the newest of
    /// those counts when no server does better. Without one that serves everything, each address is
    /// left as its cursor has it where [`Snapshot::agree`] says so.
    pub(super) async fn snapshot(
        &self,
        watched: &[WatchedScript<'_>],
        horizon: Horizon,
        fetched: &Fetched,
    ) -> Result<Snapshot, UtxoError> {
        let set_aside: Mutex<Vec<Snapshot>> = Mutex::new(Vec::new());
        let whole = self
            .call("sync", async |client| {
                let tip = client.tip().await?;
                if horizon.is_past(tip) {
                    let detail = "it is behind a block the wallet has seen";
                    return Err(UtxoError::Net(NetError::passed_over(client.label(), detail)));
                }
                let snapshot = Snapshot::fetch(&client, watched, tip, fetched)
                    .await
                    .map_err(|error| UtxoError::from_server(client.label(), error))?;
                let detail = if horizon.is_stale(tip) {
                    "its newest block is hours old"
                } else if !snapshot.refused.is_empty() {
                    "it won't serve the history of every address"
                } else if snapshot.takes_back_settled() {
                    "it no longer has a transaction that was settled"
                } else {
                    return Ok(Some(snapshot));
                };
                let mut set_aside = set_aside.lock();
                set_aside.push(snapshot);
                if set_aside.len() < MAX_REFUSALS {
                    return Err(UtxoError::Net(NetError::set_aside(client.label(), detail)));
                }
                Ok(None)
            })
            .await;
        let mut snapshots = set_aside.into_inner();
        let failure = match whole {
            Ok(whole) => {
                snapshots.extend(whole);
                None
            }
            Err(error) => Some(error),
        };
        Snapshot::agree(&mut snapshots, watched, self.pool.endpoints().len() == 1);
        let used = best(&mut snapshots, horizon, |other| (other.tip, other.refused.len()))
            .ok_or_else(|| failure.expect("a walk without a snapshot failed"))?;
        for other in snapshots {
            let newer_seconds = used.tip.unix_seconds.saturating_sub(other.tip.unix_seconds);
            let is_left_behind = horizon.is_stale(other.tip) && newer_seconds > TIPS_APART_SECONDS;
            if is_left_behind || other.is_overruled() {
                self.demote(&other.server);
            }
        }
        Ok(used)
    }

    /// Which server [`Self::snapshot`] would believe, and what it lists for each script. `None` is a
    /// history too long for every server that was asked.
    pub(super) async fn histories(
        &self,
        scripts: &[ScriptBuf],
        horizon: Horizon,
    ) -> Result<Listed, UtxoError> {
        let set_aside: Mutex<Vec<Listed>> = Mutex::new(Vec::new());
        let whole = self
            .call("used addresses", async |client| {
                let tip = client.tip().await?;
                if horizon.is_past(tip) {
                    let detail = "it is behind a block the wallet has seen";
                    return Err(UtxoError::Net(NetError::passed_over(client.label(), detail)));
                }
                let histories = client.histories_once(scripts).await?;
                let histories: Vec<_> = histories.into_iter().map(Result::ok).collect();
                let server = client.label().clone();
                let detail = if horizon.is_stale(tip) {
                    "its newest block is hours old"
                } else if histories.contains(&None) {
                    "it won't serve the history of every address"
                } else {
                    return Ok(Some(Listed { server, tip, histories }));
                };
                let mut set_aside = set_aside.lock();
                set_aside.push(Listed { server, tip, histories });
                if set_aside.len() < MAX_REFUSALS {
                    return Err(UtxoError::Net(NetError::set_aside(client.label(), detail)));
                }
                Ok(None)
            })
            .await;
        let mut answers = set_aside.into_inner();
        match whole {
            Ok(whole) => answers.extend(whole),
            Err(error) if answers.is_empty() => return Err(error),
            Err(_) => {}
        }
        let refused = |listed: &Listed| listed.histories.iter().filter(|it| it.is_none()).count();
        let best = best(&mut answers, horizon, |listed| (listed.tip, refused(listed)));
        Ok(best.expect("the walk ends well only after an answer"))
    }

    /// Which of `txids` a server besides `first` has too. Nothing proves what waits in the mempool,
    /// so there the word of one server counts only when there is no other to ask.
    pub(super) async fn known_elsewhere(
        &self,
        txids: &BTreeSet<Txid>,
        first: &EndpointLabel,
    ) -> BTreeSet<Txid> {
        if txids.is_empty() || self.pool.endpoints().len() == 1 {
            return txids.clone();
        }
        let asked: Vec<Txid> = txids.iter().copied().collect();
        let known: Mutex<BTreeSet<Txid>> = Mutex::default();
        let refusals = AtomicUsize::new(0);
        // What was heard before a failure still counts.
        let _ = self
            .call("transactions", async |client| {
                if client.label() == first {
                    let detail = "it is the one that listed them";
                    return Err(UtxoError::Net(NetError::set_aside(client.label(), detail)));
                }
                let served = client.txs(&asked).await?.into_iter().flatten();
                let mut known = known.lock();
                known.extend(served.map(|tx| tx.compute_txid()));
                if known.len() == txids.len()
                    || refusals.fetch_add(1, Ordering::Relaxed) + 1 == MAX_REFUSALS
                {
                    return Ok(());
                }
                let detail = "it lacks a transaction this request needs";
                Err(UtxoError::Net(NetError::set_aside(client.label(), detail)))
            })
            .await;
        known.into_inner()
    }

    /// `fetched` fills a batch at a time, two of them at once, so a server too slow for all of it still brings the next
    /// attempt closer. Leaves out what none of [`MAX_REFUSALS`] servers has.
    pub(super) async fn fetch_txs(
        &self,
        txids: &[Txid],
        fetched: &mut Fetched,
    ) -> Result<(), UtxoError> {
        let fetched = Mutex::new(fetched);
        let refusals = AtomicUsize::new(0);
        let outcome = self
            .call("transactions", async |client| {
                let missing = fetched.lock().lacking(txids);
                let fetch = async |batch: &[Txid]| -> Result<(), ElectrumError> {
                    let served = client.txs(batch).await?;
                    fetched.lock().add(client.label(), served.into_iter().flatten());
                    Ok(())
                };
                for pair in missing.chunks(2 * MAX_BATCH) {
                    let (first, second) = pair.split_at(pair.len().min(MAX_BATCH));
                    let (first, second) = join!(Box::pin(fetch(first)), Box::pin(fetch(second)));
                    first.and(second)?;
                }
                if fetched.lock().lacking(txids).is_empty()
                    || refusals.fetch_add(1, Ordering::Relaxed) + 1 == MAX_REFUSALS
                {
                    return Ok(());
                }
                let detail = "it lacks a transaction this request needs";
                Err(UtxoError::Net(NetError::set_aside(client.label(), detail)))
            })
            .await;
        if refusals.into_inner() == 0 { outcome } else { Ok(()) }
    }

    /// Fills in batches, as [`Self::fetch_txs`] does. Leaves out what none of [`MAX_REFUSALS`]
    /// servers can show the block of.
    pub(super) async fn fetch_blocks(
        &self,
        mined: &[(Txid, u32)],
        fetched: &mut Fetched,
    ) -> Result<(), UtxoError> {
        let fetched = Mutex::new(fetched);
        let refusals = AtomicUsize::new(0);
        let outcome = self
            .call("block proofs", async |client| {
                let old_blocks = self.old_blocks(client.label());
                let missing = fetched.lock().lacking_blocks(mined);
                let fetch = async |batch: &[(Txid, u32)]| -> Result<(), ElectrumError> {
                    let headers = client.inclusions(batch, old_blocks).await?;
                    let shown = batch.iter().copied().zip(headers);
                    let shown = shown.filter_map(|(mined, header)| Some((mined, header?)));
                    fetched.lock().included.extend(shown);
                    Ok(())
                };
                for pair in missing.chunks(2 * MAX_BATCH) {
                    let (first, second) = pair.split_at(pair.len().min(MAX_BATCH));
                    let (first, second) = join!(Box::pin(fetch(first)), Box::pin(fetch(second)));
                    first.and(second)?;
                }
                if fetched.lock().lacking_blocks(mined).is_empty()
                    || refusals.fetch_add(1, Ordering::Relaxed) + 1 == MAX_REFUSALS
                {
                    return Ok(());
                }
                let detail = "it can't show the block of a transaction it calls mined";
                Err(UtxoError::Net(NetError::set_aside(client.label(), detail)))
            })
            .await;
        if refusals.into_inner() == 0 { outcome } else { Ok(()) }
    }

    /// The user vouches for a server they added or pinned.
    fn old_blocks(&self, server: &EndpointLabel) -> OldBlocks {
        let mut rows = self.pool.endpoints().iter();
        if rows.any(|row| row.label() == server && row.origin() == EndpointOrigin::Default) {
            OldBlocks::Proven
        } else {
            OldBlocks::Trusted
        }
    }

    async fn call<T, F, Fut>(&self, operation: &'static str, attempt: F) -> Result<T, UtxoError>
    where
        T: Send,
        F: Fn(Arc<ElectrumClient>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, UtxoError>> + Send,
    {
        let mapped = |client: Arc<ElectrumClient>| {
            let running = attempt(client);
            async move { running.await.map_err(NetError::from) }
        };
        self.pool
            .call_ranked(operation, classify, |endpoint| self.standing(endpoint), mapped)
            .await
            .map_err(UtxoError::from_net)
    }
}

/// A current tip first, then the newest, then the fewest addresses refused.
fn best<T>(
    set_aside: &mut Vec<T>,
    horizon: Horizon,
    tip_and_refused: impl Fn(&T) -> (Tip, usize),
) -> Option<T> {
    let rank = |answer: &T| {
        let (tip, refused) = tip_and_refused(answer);
        let stale_since = horizon.is_stale(tip).then_some(tip.unix_seconds);
        (stale_since.is_none(), stale_since, Reverse(refused))
    };
    let index = (0..set_aside.len()).rev().max_by_key(|&index| rank(&set_aside[index]))?;
    Some(set_aside.swap_remove(index))
}
