use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use bitcoin::{ScriptBuf, Transaction, Txid, block};
use jelly_core::{EndpointLabel, FailureKind, FeeRate, Transport};
use jelly_net::{Identity, NetError, Sockets, TimeoutPolicy};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Interval, MissedTickBehavior, interval, timeout};

use crate::chain::{ElectrumChain, OldBlocks};
use crate::connection::Connection;
use crate::error::ElectrumError;
use crate::fee::{EstimationMode, HistogramBucket, MempoolInfo};
use crate::header::Tip;
use crate::history::HistoryEntry;
use crate::rpc_socket::MAX_BATCHES_IN_FLIGHT;
use crate::unspent::Unspent;
#[cfg(feature = "test-util")]
use crate::version::ProtocolVersion;

const TARGET: &str = "jelly::electrum::client";

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Leaves half of [`RECONNECT_TIMEOUT`] to dial the same server again.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

const WATCH_FLOOR: Duration = Duration::from_secs(2);

const _: () = assert!(
    RECONNECT_TIMEOUT.as_millis()
        < TimeoutPolicy::for_transport(Transport::ElectrumSsl).per_attempt.as_millis(),
    "the pool counts an attempt that runs out of time as a send"
);

pub struct ElectrumClient {
    sockets: Box<dyn Sockets>,
    chain: ElectrumChain,
    cached: AsyncMutex<Option<Cached>>,
    sockets_opened: AtomicU64,
    /// One, once the server refused more.
    batches_in_flight: AtomicUsize,
    /// Outlives a socket, or a server that keeps hanging up would set the pace.
    wakes: AsyncMutex<Interval>,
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
        sockets: Box<dyn Sockets>,
        chain: ElectrumChain,
    ) -> Result<Self, ElectrumError> {
        let connection =
            Arc::new(Connection::open(sockets.as_ref(), chain, MAX_BATCHES_IN_FLIGHT).await?);
        let mut wakes = interval(WATCH_FLOOR);
        wakes.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Self {
            sockets,
            chain,
            cached: AsyncMutex::new(Some(Cached { connection, is_proved: false })),
            sockets_opened: AtomicU64::new(1),
            batches_in_flight: AtomicUsize::new(MAX_BATCHES_IN_FLIGHT),
            wakes: AsyncMutex::new(wakes),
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

    pub async fn tip(&self) -> Result<Tip, ElectrumError> {
        self.read(async |connection| connection.tip().await).await
    }

    pub async fn block_headers(
        &self,
        heights: &[u32],
    ) -> Result<Vec<block::Header>, ElectrumError> {
        self.read(async |connection| connection.block_headers(heights).await).await
    }

    /// The header of the block that holds each of `mined`. `None` where the server can't show that
    /// it does. A chain without a [`BlockProof`] has to believe the server.
    ///
    /// [`BlockProof`]: crate::chain::BlockProof
    pub async fn inclusions(
        &self,
        mined: &[(Txid, u32)],
        old_blocks: OldBlocks,
    ) -> Result<Vec<Option<block::Header>>, ElectrumError> {
        self.read(async |connection| connection.inclusions(mined, old_blocks).await).await
    }

    /// `ElectrumX` and Blockstream's electrs refuse an address with a long history.
    pub async fn histories(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        self.read(async |connection| connection.histories(scripts).await).await
    }

    /// Leaves out what makes [`Self::histories`] cheap to repeat, for addresses nobody watches.
    pub async fn histories_once(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        self.read(async |connection| connection.histories_once(scripts).await).await
    }

    pub async fn unspents(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<Unspent>, ElectrumError>>, ElectrumError> {
        self.read(async |connection| connection.unspents(scripts).await).await
    }

    pub async fn txs(
        &self,
        txids: &[Txid],
    ) -> Result<Vec<Result<Transaction, ElectrumError>>, ElectrumError> {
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

    /// A server below protocol 1.6 states only the least it relays.
    pub async fn mempool_info(&self) -> Result<MempoolInfo, ElectrumError> {
        self.read(async |connection| connection.mempool_info().await).await
    }

    /// Doesn't wait for a push on a fresh registration, so the caller also syncs after a
    /// reconnect. Canceling the wait loses no push.
    ///
    /// Each wake is a whole sync, so one comes at most every two seconds. The first after a quiet
    /// spell is immediate.
    pub async fn watch(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        let connection = self.connection().await?;
        connection.wait(scripts).await?;
        self.wakes.lock().await.tick().await;
        connection.mark_read().await;
        Ok(())
    }

    /// Never retries, since a transport failure leaves the outcome unknown. Look the txid
    /// up before resending.
    ///
    /// Any failed reconnect counts as `Connect`, so the pool knows the transaction never went out.
    pub async fn broadcast(&self, tx: &Transaction) -> Result<Txid, ElectrumError> {
        let connection = timeout(RECONNECT_TIMEOUT, self.answering_connection())
            .await
            .unwrap_or_else(|_| Err(NetError::timed_out(self.label(), RECONNECT_TIMEOUT).into()))
            .map_err(|error| {
                ElectrumError::Net(NetError::endpoint(self.label(), FailureKind::Connect, error))
            })?;
        connection.broadcast(tx).await
    }

    /// A network that went away closes no socket, and a transaction written into a dead one may or
    /// may not have been sent. A ping proves nothing was.
    async fn answering_connection(&self) -> Result<Arc<Connection>, ElectrumError> {
        let connection = self.connection().await?;
        if timeout(PING_TIMEOUT, connection.is_answering()).await.unwrap_or(false) {
            return Ok(connection);
        }
        self.discard(&connection).await;
        self.connection().await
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
        let batches_in_flight = self.batches_in_flight.load(Ordering::Relaxed);
        let connection =
            Connection::open(self.sockets.as_ref(), self.chain, batches_in_flight).await?;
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
        let is_crowded = matches!(outcome, Err(ElectrumError::Crowded { .. }));
        if is_crowded {
            self.batches_in_flight.store(1, Ordering::Relaxed);
        }
        if is_crowded || matches!(outcome, Err(ElectrumError::Closed { .. })) {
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
