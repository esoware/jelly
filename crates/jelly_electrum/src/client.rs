use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bitcoin::{ScriptBuf, Transaction, Txid, block};
use jelly_core::{EndpointLabel, FailureKind, FeeRate, Transport};
use jelly_net::{Identity, NetError, TimeoutPolicy};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use crate::chain::ElectrumChain;
use crate::connection::Connection;
use crate::connector::SocketSource;
use crate::error::ElectrumError;
use crate::fee::{EstimationMode, HistogramBucket, MempoolInfo};
use crate::history::HistoryEntry;
use crate::tx::ServedTx;
use crate::unspent::Unspent;
#[cfg(feature = "test-util")]
use crate::version::ProtocolVersion;

const TARGET: &str = "jelly::electrum::client";

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const _: () = assert!(
    RECONNECT_TIMEOUT.as_millis()
        < TimeoutPolicy::for_transport(Transport::ElectrumSsl).per_attempt.as_millis(),
    "the pool counts an attempt that runs out of time as a send"
);

pub struct ElectrumClient {
    sockets: Box<dyn SocketSource>,
    chain: ElectrumChain,
    cached: AsyncMutex<Option<Cached>>,
    sockets_opened: AtomicU64,
}

struct Cached {
    connection: Arc<Connection>,
    is_proved: bool,
}

impl fmt::Debug for ElectrumClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ElectrumClient")
            .field("label", self.label())
            .field("sockets_opened", &self.sockets_opened.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ElectrumClient {
    /// Defers the chain proof to first use, so [`Self::verify_identity`] reports a wrong
    /// chain as a mismatch instead of a failed connect.
    pub(crate) async fn open(
        sockets: Box<dyn SocketSource>,
        chain: ElectrumChain,
    ) -> Result<Self, ElectrumError> {
        let connection = Arc::new(Connection::open(sockets.as_ref(), chain).await?);
        Ok(Self {
            sockets,
            chain,
            cached: AsyncMutex::new(Some(Cached { connection, is_proved: false })),
            sockets_opened: AtomicU64::new(1),
        })
    }

    pub fn label(&self) -> &EndpointLabel {
        self.sockets.label()
    }

    #[cfg(feature = "test-util")]
    pub async fn protocol(&self) -> Option<ProtocolVersion> {
        self.cached.lock().await.as_ref().map(|cached| cached.connection.protocol())
    }

    #[cfg(feature = "test-util")]
    pub async fn software(&self) -> Option<String> {
        self.cached.lock().await.as_ref().map(|cached| cached.connection.software().to_owned())
    }

    pub async fn verify_identity(&self) -> Result<Identity, ElectrumError> {
        match self.connection().await {
            Ok(connection) => Ok(Identity::confirmed(format!(
                "{} on genesis {}",
                connection.software(),
                self.chain.genesis
            ))),
            Err(ElectrumError::WrongChain { expected, found, .. }) => {
                Ok(Identity::Mismatch { expected: expected.to_string(), found: found.to_string() })
            }
            Err(other) => Err(other),
        }
    }

    pub async fn tip_height(&self) -> Result<u32, ElectrumError> {
        self.read(async |connection| connection.tip_height().await).await
    }

    pub async fn block_headers(
        &self,
        heights: &[u32],
    ) -> Result<Vec<block::Header>, ElectrumError> {
        self.read(async |connection| connection.block_headers(heights).await).await
    }

    /// `ElectrumX` and Blockstream's electrs refuse an address with a long history. That error
    /// stays with its address, here and in [`Self::unspents`].
    pub async fn histories(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        self.read(async |connection| connection.histories(scripts).await).await
    }

    pub async fn unspents(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<Unspent>, ElectrumError>>, ElectrumError> {
        self.read(async |connection| connection.unspents(scripts).await).await
    }

    pub async fn txs(&self, txids: &[Txid]) -> Result<Vec<ServedTx>, ElectrumError> {
        self.read(async |connection| connection.txs(txids).await).await
    }

    /// `None` when the server has no estimate, which it signals with a negative number.
    pub async fn estimate_fee(
        &self,
        target_blocks: u16,
        mode: EstimationMode,
    ) -> Result<Option<FeeRate>, ElectrumError> {
        self.read(async |connection| connection.estimate_fee(target_blocks, mode).await).await
    }

    pub async fn fee_histogram(&self) -> Result<Vec<HistogramBucket>, ElectrumError> {
        self.read(async |connection| connection.fee_histogram().await).await
    }

    pub async fn mempool_info(&self) -> Result<MempoolInfo, ElectrumError> {
        self.read(async |connection| connection.mempool_info().await).await
    }

    /// Returns at once on a fresh registration, so the caller also syncs after a
    /// reconnect. Canceling the wait loses no push.
    pub async fn watch(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        self.connection().await?.watch(scripts).await
    }

    /// Never retries, since a transport failure leaves the outcome unknown. Look the txid
    /// up before resending.
    ///
    /// A reconnect that fails is a failed connect however it failed, so the pool can tell that the
    /// transaction never went out.
    pub async fn broadcast(&self, tx: &Transaction) -> Result<Txid, ElectrumError> {
        let connection = timeout(RECONNECT_TIMEOUT, self.connection())
            .await
            .unwrap_or_else(|_| Err(NetError::timed_out(self.label(), RECONNECT_TIMEOUT).into()))
            .map_err(|error| {
                ElectrumError::Net(NetError::endpoint(self.label(), FailureKind::Connect, error))
            })?;
        connection.broadcast(tx).await
    }

    /// Holds the lock across the dial so concurrent callers share one reconnect.
    async fn connection(&self) -> Result<Arc<Connection>, ElectrumError> {
        let mut guard = self.cached.lock().await;
        if let Some(cached) = guard.as_mut()
            && cached.connection.is_live()
        {
            if !cached.is_proved {
                if let Err(error) = cached.connection.prove().await {
                    *guard = None;
                    return Err(error);
                }
                cached.is_proved = true;
            }
            return Ok(Arc::clone(&cached.connection));
        }
        *guard = None;
        let fresh = Arc::new(self.dial().await?);
        *guard = Some(Cached { connection: Arc::clone(&fresh), is_proved: true });
        Ok(fresh)
    }

    async fn dial(&self) -> Result<Connection, ElectrumError> {
        let connection = Connection::open(self.sockets.as_ref(), self.chain).await?;
        self.sockets_opened.fetch_add(1, Ordering::Relaxed);

        connection.prove().await?;

        tracing::debug!(
            target: TARGET,
            endpoint = %self.label(),
            protocol = %connection.protocol(),
            sockets = self.sockets_opened.load(Ordering::Relaxed),
            "electrum socket opened"
        );
        Ok(connection)
    }

    async fn read<T, F, Fut>(&self, call: F) -> Result<T, ElectrumError>
    where
        F: Fn(Arc<Connection>) -> Fut + Send,
        Fut: Future<Output = Result<T, ElectrumError>> + Send,
    {
        let connection = self.connection().await?;
        let outcome = call(Arc::clone(&connection)).await;
        if matches!(outcome, Err(ElectrumError::Closed { .. })) {
            self.discard(&connection).await;
            let fresh = self.connection().await?;
            return call(fresh).await;
        }
        outcome
    }

    async fn discard(&self, stale: &Arc<Connection>) {
        let mut guard = self.cached.lock().await;
        if guard.as_ref().is_some_and(|cached| Arc::ptr_eq(&cached.connection, stale)) {
            *guard = None;
        }
    }
}

const fn assert_send_sync<T: Send + Sync>() {}
const _: () = assert_send_sync::<ElectrumClient>();
