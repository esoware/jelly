use std::collections::BTreeSet;
use std::sync::Arc;

use bitcoin::{Transaction, Txid};
use jelly_core::{EventSink, FeeRate};
use jelly_electrum::{
    ElectrumClient, EstimationMode, HistogramBucket, MempoolInfo, classify_broadcast,
};
use jelly_net::{NetError, Pool};

use crate::error::{UtxoError, classify};
use crate::original::Original;
use crate::params::UtxoParams;
use crate::pass::{self, PassOutcome, WatchedScript};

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
        let reading = self
            .call("fee estimate", async |client| {
                Ok(client.estimate_fee(target_blocks, mode).await?)
            })
            .await?;
        Ok(reading.rate())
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
                .map_err(|error| UtxoError::from_server(client.endpoint(), error))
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

    pub(super) async fn pass(
        &self,
        params: &UtxoParams,
        watched: &[WatchedScript<'_>],
        events: &dyn EventSink,
    ) -> Result<PassOutcome, UtxoError> {
        self.call("sync", async |client| {
            pass::run(params, &client, watched, events)
                .await
                .map_err(|error| UtxoError::from_server(client.endpoint(), error))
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
