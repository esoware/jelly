use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bitcoin::{ScriptBuf, Transaction, Txid};
use jelly_core::{Clock, Deadline, EndpointLabel, FeeRate, is_too_young_to_lag};
use jelly_electrum::{
    ElectrumClient, EstimationMode, HistogramBucket, MAX_BATCH, MempoolInfo, classify_broadcast,
};
use jelly_net::{Endpoint, NetError, Pool, Standing};
use parking_lot::Mutex;

use crate::error::{UtxoError, classify};
use crate::original::Original;
use crate::pass::{Fetched, Snapshot, WatchedScript};

const MAX_REFUSALS: usize = 3;

/// Long enough for a node to catch up, short enough that a user's own server isn't left for good.
const DEMOTED_FOR: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy)]
pub(super) struct Horizon {
    pub(super) highest_seen: u32,
    pub(super) now_unix_seconds: i64,
    pub(super) block_interval_seconds: u32,
}

#[derive(Debug)]
pub(super) struct UtxoClient {
    pool: Arc<Pool<ElectrumClient>>,
    clock: Arc<dyn Clock>,
    demoted: Mutex<HashMap<EndpointLabel, Deadline>>,
}

impl UtxoClient {
    pub(super) fn new(pool: Arc<Pool<ElectrumClient>>, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock, demoted: Mutex::default() }
    }

    /// Asks every other server first for a while. Its answers came in time, so its health says
    /// nothing.
    pub(super) fn demote(&self, server: &EndpointLabel) {
        let until = self.clock.deadline_in(DEMOTED_FOR);
        self.demoted.lock().insert(server.clone(), until);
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
        self.call("tip", async |client| Ok(client.tip_height().await?)).await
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
        self.call("original transaction", async |client| {
            let mut fetched = client.txs(&[txid]).await?;
            let tx = fetched.pop().expect("the client refuses a short batch")?;
            let parents: BTreeSet<Txid> =
                tx.input.iter().map(|txin| txin.previous_output.txid).collect();
            let parents: Vec<Txid> = parents.into_iter().collect();
            let funding =
                client.txs(&parents).await?.into_iter().collect::<Result<Vec<Transaction>, _>>()?;
            Original::new(tx, &funding)
                .map_err(|error| UtxoError::from_server(client.label(), error))
        })
        .await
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

    /// One attempt only, since a failed send leaves its outcome unknown.
    pub(super) async fn broadcast(&self, tx: &Transaction) -> Result<Txid, UtxoError> {
        self.pool
            .broadcast_once_ranked(
                "broadcast",
                classify_broadcast,
                |endpoint| self.standing(endpoint),
                async |client: Arc<ElectrumClient>| {
                    client.broadcast(tx).await.map_err(NetError::from)
                },
            )
            .await
            .map_err(UtxoError::from_net)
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
    pub(super) async fn snapshot(
        &self,
        watched: &[WatchedScript<'_>],
        horizon: Horizon,
    ) -> Result<Snapshot, UtxoError> {
        let partial: Mutex<Vec<Snapshot>> = Mutex::new(Vec::new());
        let whole = self
            .call("sync", async |client| {
                let tip = client.tip_height().await?;
                if is_stale(&client, tip, horizon).await? {
                    let detail = "it is behind a block the wallet has seen";
                    return Err(UtxoError::Net(NetError::passed_over(client.label(), detail)));
                }
                let snapshot = Snapshot::fetch(&client, watched, tip)
                    .await
                    .map_err(|error| UtxoError::from_server(client.label(), error))?;
                if snapshot.refused.is_empty() {
                    return Ok(snapshot);
                }
                let mut partial = partial.lock();
                partial.push(snapshot);
                if partial.len() < MAX_REFUSALS {
                    let detail = "it won't serve the history of every address";
                    return Err(UtxoError::Net(NetError::set_aside(client.label(), detail)));
                }
                Ok(fullest(&mut partial).expect("one was just added"))
            })
            .await;
        whole.or_else(|error| fullest(&mut partial.lock()).ok_or(error))
    }

    /// `fetched` fills a batch at a time, so a server too slow for all of it still brings the next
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
                for batch in missing.chunks(MAX_BATCH) {
                    let served = client.txs(batch).await?;
                    fetched.lock().add(served.into_iter().flatten());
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
            for batch in missing.chunks(MAX_BATCH) {
                let served = client.block_headers(batch).await?;
                headers.lock().extend(batch.iter().copied().zip(served));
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
        self.pool
            .call_ranked(operation, classify, |endpoint| self.standing(endpoint), mapped)
            .await
            .map_err(UtxoError::from_net)
    }
}

fn fullest(partial: &mut Vec<Snapshot>) -> Option<Snapshot> {
    let fewest = (0..partial.len()).min_by_key(|&index| partial[index].refused.len())?;
    Some(partial.swap_remove(fewest))
}

/// An earlier server may have overstated `highest_seen`, as a tip too young to lag that far shows.
async fn is_stale(
    client: &ElectrumClient,
    tip_height: u32,
    horizon: Horizon,
) -> Result<bool, UtxoError> {
    let Horizon { highest_seen, now_unix_seconds, block_interval_seconds } = horizon;
    let lag_blocks = highest_seen.saturating_sub(tip_height);
    if lag_blocks == 0 {
        return Ok(false);
    }
    let headers = client.block_headers(&[tip_height]).await?;
    let mined_unix_seconds = headers.first().map_or(0, |header| i64::from(header.time));
    let age_seconds = now_unix_seconds.saturating_sub(mined_unix_seconds);
    Ok(!is_too_young_to_lag(lag_blocks, age_seconds, block_interval_seconds))
}
