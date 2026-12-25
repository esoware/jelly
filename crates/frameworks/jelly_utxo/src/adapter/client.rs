use std::collections::BTreeSet;
use std::sync::Arc;

use bitcoin::{Transaction, Txid};
use jelly_core::FeeRate;
use jelly_electrum::{
    ElectrumClient, EstimationMode, HistogramBucket, MAX_BATCH, MempoolInfo, classify_broadcast,
};
use jelly_net::{NetError, Pool};
use parking_lot::Mutex;

use crate::error::{UtxoError, classify};
use crate::original::Original;
use crate::pass::{Fetched, Snapshot, WatchedScript};

/// Past this many refusals a pass goes on without the refused addresses.
const MAX_REFUSALS: usize = 3;

/// Blocks come at random, so a shorter lag says nothing about which side is wrong.
const MIN_JUDGED_LAG: u32 = 10;

/// Ten blocks in a quarter of the time they should take is a one in thousands chance.
const MAX_BLOCK_RATE: i64 = 4;

/// What a server's tip is judged against.
#[derive(Debug, Clone, Copy)]
pub(super) struct Horizon {
    pub(super) highest_seen: u32,
    pub(super) now_unix_seconds: i64,
    pub(super) block_interval_seconds: u32,
}

#[derive(Debug)]
pub(super) struct UtxoClient {
    pool: Arc<Pool<ElectrumClient>>,
}

impl UtxoClient {
    pub(super) const fn new(pool: Arc<Pool<ElectrumClient>>) -> Self {
        Self { pool }
    }

    pub(super) async fn tip_height(&self) -> Result<u32, UtxoError> {
        self.call("tip", async |client| Ok(client.tip_height().await?)).await
    }

    /// Needs protocol 1.6. On an older server the call fails unsent and penalizes no
    /// server.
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
            let tx = fetched.pop().expect("the client refuses a short batch").tx;
            let parents: BTreeSet<Txid> =
                tx.input.iter().map(|txin| txin.previous_output.txid).collect();
            let funding: Vec<Transaction> = client
                .txs(&parents.into_iter().collect::<Vec<Txid>>())
                .await?
                .into_iter()
                .map(|parent| parent.tx)
                .collect();
            Original::new(tx, &funding)
                .map_err(|error| UtxoError::from_server(client.label(), error))
        })
        .await
    }

    /// One attempt only, since a failed send leaves its outcome unknown.
    pub(super) async fn broadcast(&self, tx: &Transaction) -> Result<Txid, UtxoError> {
        self.pool
            .broadcast_once("broadcast", classify_broadcast, async |client: Arc<ElectrumClient>| {
                client.broadcast(tx).await.map_err(NetError::from)
            })
            .await
            .map_err(UtxoError::from_net)
    }

    /// The subscription waits outside the pool, so the per-attempt timeout can't cut it
    /// off or count it as slowness.
    pub(super) async fn watch_client(&self) -> Result<Arc<ElectrumClient>, UtxoError> {
        self.call("watch", async |client| Ok(client)).await
    }

    /// A server behind what the wallet has seen would give back coins that a transaction mined
    /// since has spent. It may only be catching up, so it is passed over rather than failed.
    ///
    /// Limits on an address's history differ between servers, so one that refuses an address is
    /// passed over while another might serve them all.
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

    /// Whatever a server answers goes into `fetched` as it arrives, so one too slow for all of it
    /// still brings the next attempt closer. In a larger batch, what it answered would wait on what
    /// it never sends.
    pub(super) async fn fetch_txs(
        &self,
        txids: &[Txid],
        fetched: &mut Fetched,
    ) -> Result<(), UtxoError> {
        let fetched = Mutex::new(fetched);
        self.call("transactions", async |client| {
            let missing = fetched.lock().lacking(txids);
            for batch in missing.chunks(MAX_BATCH) {
                let served = client.txs(batch).await?;
                fetched.lock().add(served);
            }
            Ok(())
        })
        .await
    }

    /// Keeps what arrives as [`Self::fetch_txs`] does.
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
        self.pool.call(operation, classify, mapped).await.map_err(UtxoError::from_net)
    }
}

fn fullest(partial: &mut Vec<Snapshot>) -> Option<Snapshot> {
    let fewest = (0..partial.len()).min_by_key(|&index| partial[index].refused.len())?;
    Some(partial.swap_remove(fewest))
}

/// A wrong server can state a height the chain hasn't reached. The tip of one that is truly
/// behind is as old as the blocks it lacks, so a younger tip proves the height seen wrong.
async fn is_stale(
    client: &ElectrumClient,
    tip_height: u32,
    horizon: Horizon,
) -> Result<bool, UtxoError> {
    let Horizon { highest_seen, now_unix_seconds, block_interval_seconds } = horizon;
    let lag = highest_seen.saturating_sub(tip_height);
    if lag <= MIN_JUDGED_LAG {
        return Ok(lag > 0);
    }
    let headers = client.block_headers(&[tip_height]).await?;
    let mined_unix_seconds = headers.first().map_or(0, |header| i64::from(header.time));
    let age_seconds = now_unix_seconds.saturating_sub(mined_unix_seconds);
    Ok(age_seconds >= i64::from(lag) * i64::from(block_interval_seconds) / MAX_BLOCK_RATE)
}

#[cfg(test)]
mod tests {
    use jelly_core::{Transport, test_util::FakeClock};
    use jelly_electrum::test_util::bitcoin_chain;
    use jelly_net::{Endpoint, NetRuntime, PacerPolicy};

    use super::*;
    use crate::test_util::{BITCOIN, BLOCK_UNIX_SECONDS, FakeChain, TIP};

    const URL: &str = "ssl://node.invalid:50002";

    #[tokio::test]
    async fn bug_a_server_a_few_blocks_behind_is_passed_over_and_not_failed() {
        let chain = FakeChain::new();
        chain.server.serves_bitcoin();
        chain.tip(TIP, BLOCK_UNIX_SECONDS);
        let runtime =
            NetRuntime::with_pacing(Arc::new(FakeClock::default()), PacerPolicy::UNTHROTTLED);
        let connector = Arc::new(chain.server.connector(bitcoin_chain()));
        let endpoint = Endpoint::parse(BITCOIN.chain, Transport::ElectrumSsl, URL).unwrap();
        let pool =
            runtime.pool(BITCOIN.chain, Transport::ElectrumSsl, connector, vec![endpoint.clone()]);
        let client = UtxoClient::new(Arc::new(pool));
        let horizon = |highest_seen| Horizon {
            highest_seen,
            now_unix_seconds: i64::from(BLOCK_UNIX_SECONDS),
            block_interval_seconds: BITCOIN.block_interval_seconds,
        };

        client.snapshot(&[], horizon(TIP + 3)).await.expect_err("it lacks three blocks");
        let health = runtime.health().entry(BITCOIN.chain, endpoint.url()).health;
        assert_eq!(health.failures, 0, "it is only catching up: {health:?}");
        client.snapshot(&[], horizon(TIP)).await.expect("it has caught up");
    }
}
