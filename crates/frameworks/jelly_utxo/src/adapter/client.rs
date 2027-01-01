use std::cmp::Reverse;
use std::collections::{BTreeSet, HashSet};
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bitcoin::{Script, ScriptBuf, Transaction, Txid};
use jelly_core::{
    EndpointLabel, FailureKind, FeeRate, RejectionKind, RetryPolicy, Undelivered,
    is_too_young_to_lag,
};
use jelly_electrum::{
    ElectrumClient, ElectrumError, EstimationMode, HistogramBucket, MAX_BATCH, MempoolInfo, Tip,
    classify_broadcast,
};
use jelly_net::{Endpoint, NetError, Pool, Standing};
use parking_lot::Mutex;

use crate::error::{UtxoError, classify};
use crate::original::Original;
use crate::pass::{Fetched, Snapshot, WatchedScript};

const MAX_REFUSALS: usize = 3;

/// A node whose newest block is older has stopped, or the chain has. Electrum's figure.
const OLD_TIP_SECONDS: i64 = 8 * 3_600;

#[derive(Debug, Clone, Copy)]
pub(super) struct Horizon {
    pub(super) highest_seen: u32,
    pub(super) now_unix_seconds: i64,
    pub(super) block_interval_seconds: u32,
}

impl Horizon {
    fn age_seconds(self, tip: Tip) -> i64 {
        self.now_unix_seconds.saturating_sub(i64::from(tip.unix_seconds))
    }

    /// An earlier server may have overstated `highest_seen`, as a tip too young to lag that far
    /// shows.
    fn is_past(self, tip: Tip) -> bool {
        let lag_blocks = self.highest_seen.saturating_sub(tip.height);
        let interval = self.block_interval_seconds;
        lag_blocks > 0 && !is_too_young_to_lag(lag_blocks, self.age_seconds(tip), interval)
    }
}

#[derive(Debug)]
pub(super) struct UtxoClient {
    pool: Arc<Pool<ElectrumClient>>,
    /// Servers whose chain was old or incomplete, or that listed what no server has.
    pub(super) outdated: Mutex<HashSet<EndpointLabel>>,
}

impl UtxoClient {
    pub(super) fn new(pool: Arc<Pool<ElectrumClient>>) -> Self {
        Self { pool, outdated: Mutex::default() }
    }

    fn standing(&self, endpoint: &Endpoint) -> Standing {
        if self.outdated.lock().contains(endpoint.label()) {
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
                return UtxoError::Net(NetError::passed_over(endpoint, "it lacks a transaction"));
            }
            UtxoError::Electrum(error)
        };
        self.call("original transaction", async |client| {
            let mut fetched = client.txs(&[txid]).await?;
            let tx = fetched.pop().expect("the client refuses a short batch").map_err(lacking)?;
            let parents: BTreeSet<Txid> =
                tx.input.iter().map(|txin| txin.previous_output.txid).collect();
            let funding: Vec<Transaction> = client
                .txs(&parents.into_iter().collect::<Vec<Txid>>())
                .await?
                .into_iter()
                .collect::<Result<_, _>>()
                .map_err(lacking)?;
            Original::new(tx, &funding)
                .map_err(|error| UtxoError::from_server(client.label(), error))
        })
        .await
        .map_err(|error| {
            let is_lost = matches!(error, UtxoError::Net(NetError::AllFailed { ref attempts, .. })
                if attempts.iter().all(|attempt| attempt.kind == FailureKind::MissingData));
            if is_lost { UtxoError::LostOriginal { txid } } else { error }
        })
    }

    /// Whether each script has a history. A server refuses only one that is too long for it.
    pub(super) async fn used(&self, scripts: &[ScriptBuf]) -> Result<Vec<bool>, UtxoError> {
        let scripts: Vec<&Script> = scripts.iter().map(ScriptBuf::as_script).collect();
        self.call("address history", async |client| {
            let histories = client.histories(&scripts).await?.into_iter();
            Ok(histories.map(|history| !history.is_ok_and(|entries| entries.is_empty())).collect())
        })
        .await
    }

    /// Offers `tx` to one server after the other, three at most, until one takes it or refuses it
    /// for good. One that never answers, or answers nothing clear, may have it.
    pub(super) async fn broadcast(&self, tx: &Transaction) -> Result<(), Undelivered> {
        let asked: Mutex<Vec<EndpointLabel>> = Mutex::default();
        let standing = |endpoint: &Endpoint| {
            let is_asked = asked.lock().contains(endpoint.label());
            if is_asked { Standing::Excluded } else { self.standing(endpoint) }
        };
        let offer = async |client: Arc<ElectrumClient>| {
            asked.lock().push(client.label().clone());
            client.broadcast(tx).await.map_err(NetError::from)
        };
        let mut is_absent = true;
        let mut failure = None;
        for _ in 0..MAX_REFUSALS {
            let pool = &self.pool;
            let sent =
                pool.broadcast_once_ranked("broadcast", classify_broadcast, standing, offer).await;
            let Err(error) = sent else { return Ok(()) };
            let is_unsent = error.is_unsent();
            let error = UtxoError::from_net(error);
            match error.rejection() {
                Some(refusal) if refusal.retry == RetryPolicy::AlreadyLanded => return Ok(()),
                // It lacks the newest block, which the locktime names.
                Some(refusal) if refusal.kind == RejectionKind::NotYetFinal => {
                    failure = failure.or(Some(error));
                }
                Some(refusal) if refusal.retry.proves_absent() => {
                    failure = Some(error);
                    break;
                }
                None if is_unsent => {
                    failure = failure.or(Some(error));
                    break;
                }
                Some(_) | None => {
                    is_absent = false;
                    failure = Some(error);
                }
            }
        }
        let error = failure.expect("the first server failed, or this had returned");
        Err(Undelivered { error: error.into_chain_error(self.pool.chain()), is_absent })
    }

    /// The subscription waits outside the pool, so the per-attempt timeout can't cut it
    /// off or count it as slowness.
    pub(super) async fn watch_client(&self) -> Result<Arc<ElectrumClient>, UtxoError> {
        self.call("watch", async |client| Ok(client)).await
    }

    /// A server that is behind would give back coins spent since. It may only be catching up, so it
    /// is passed over rather than failed.
    ///
    /// Servers limit an address's history differently, so another may serve one this one refuses. One
    /// can also be stuck at an old block, or have lost part of its index. When no server does better,
    /// the clock is wrong, or the chain stalled or reorganized that deep.
    pub(super) async fn snapshot(
        &self,
        watched: &[WatchedScript<'_>],
        horizon: Horizon,
    ) -> Result<Snapshot, UtxoError> {
        let is_only_server = self.pool.endpoints().len() == 1;
        let is_outdated = |snapshot: &Snapshot| {
            horizon.age_seconds(snapshot.tip) > OLD_TIP_SECONDS || snapshot.has_lost_history
        };
        let best_of = |doubted: Vec<Snapshot>| {
            let is_alone = doubted.len() == 1;
            let best = doubted.into_iter().min_by_key(|snapshot| {
                let Snapshot { has_lost_history, ref refused, tip, .. } = *snapshot;
                (is_outdated(snapshot), has_lost_history, refused.len(), Reverse(tip.height))
            });
            best.filter(|snapshot| !(is_alone && snapshot.has_lost_history))
        };
        let doubted: Mutex<Vec<Snapshot>> = Mutex::default();
        let whole = self
            .call("sync", async |client| {
                let tip = client.tip().await?;
                if horizon.is_past(tip) {
                    let detail = "it is behind a block the wallet has seen";
                    return Err(UtxoError::Net(NetError::passed_over(client.label(), detail)));
                }
                let snapshot = Snapshot::fetch(&client, watched, tip)
                    .await
                    .map_err(|error| UtxoError::from_server(client.label(), error))?;
                let is_outdated = is_outdated(&snapshot);
                if is_only_server || (!is_outdated && snapshot.refused.is_empty()) {
                    return Ok(snapshot);
                }
                if is_outdated {
                    self.outdated.lock().insert(client.label().clone());
                }
                let mut doubted = doubted.lock();
                doubted.push(snapshot);
                if doubted.len() < MAX_REFUSALS {
                    let detail = "another server may list more";
                    return Err(UtxoError::Net(NetError::set_aside(client.label(), detail)));
                }
                Ok(best_of(mem::take(&mut *doubted)).expect("three servers answered"))
            })
            .await;
        whole.or_else(|error| best_of(doubted.into_inner()).ok_or(error))
    }

    /// `fetched` fills two batches at a time, so a server too slow for all of it still brings the next
    /// attempt closer. Leaves out what none of [`MAX_REFUSALS`] servers has.
    pub(super) async fn fetch_txs(
        &self,
        txids: &[Txid],
        fetched: &mut Fetched,
    ) -> Result<(), UtxoError> {
        let fetched = Mutex::new(fetched);
        let answers = AtomicUsize::new(0);
        let outcome = self
            .call("transactions", async |client| {
                let missing = fetched.lock().lacking(txids);
                for batches in missing.chunks(2 * MAX_BATCH) {
                    let served = batches.iter().copied().zip(client.txs(batches).await?);
                    fetched.lock().add(served.filter_map(|(txid, tx)| Some((txid, tx.ok()?))));
                }
                let is_last = answers.fetch_add(1, Ordering::Relaxed) + 1 == MAX_REFUSALS;
                if is_last || fetched.lock().lacking(txids).is_empty() {
                    return Ok(());
                }
                let detail = "it lacks a transaction that a server listed";
                Err(UtxoError::Net(NetError::set_aside(client.label(), detail)))
            })
            .await;
        if answers.into_inner() == 0 { outcome } else { Ok(()) }
    }

    pub(super) async fn fetch_headers(
        &self,
        heights: &[u32],
        fetched: &mut Fetched,
    ) -> Result<(), UtxoError> {
        let headers = Mutex::new(&mut fetched.headers);
        self.call("block headers", async |client| {
            let missing: Vec<u32> = {
                let headers = headers.lock();
                heights.iter().filter(|height| !headers.contains_key(*height)).copied().collect()
            };
            for batches in missing.chunks(2 * MAX_BATCH) {
                let served = client.block_headers(batches).await?;
                headers.lock().extend(batches.iter().copied().zip(served));
            }
            Ok(())
        })
        .await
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
        let standing = |endpoint: &Endpoint| self.standing(endpoint);
        let answered = self.pool.call_ranked(operation, classify, standing, mapped).await;
        answered.map_err(UtxoError::from_net)
    }
}
