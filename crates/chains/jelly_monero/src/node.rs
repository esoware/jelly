use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use jelly_net::{BestAnswer, Endpoint, NetError, Outcome, Pool, Standing};
use monero_interface::ScannableBlock;
use monero_wallet::ed25519::Point;
use monero_wallet::transaction::Transaction;

use crate::broadcast::BroadcastReply;
use crate::daemon::DaemonEndpoint;
use crate::decoys::{Distribution, OutputPlace};
use crate::error::MoneroError;
use crate::fee::FeeLadder;

const TARGET: &str = "jelly::monero::node";

#[derive(Debug, Clone, Copy)]
pub enum BlockSource<'a> {
    Only(&'a str),
    AnyBut(&'a str),
}

/// The library's `Provides*` traits return `impl Trait` and can't be trait objects.
///
/// A ring, the transaction built on it, and every question about that transaction go
/// to the endpoint that served the ring, and to another only when it gives no answer.
#[async_trait]
pub trait MoneroNode: Send + Sync + fmt::Debug {
    async fn tip_height(&self) -> Result<u64, MoneroError>;

    /// Each block builds on the one before and carries the transactions its header
    /// names.
    async fn blocks(&self, range: RangeInclusive<u64>) -> Result<Vec<ScannableBlock>, MoneroError>;

    /// For a second opinion, since nothing in a block proves the output positions a node gives.
    async fn blocks_from(
        &self,
        source: BlockSource<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<ScannableBlock>, MoneroError>;

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError>;

    /// Includes `height`. Passes over one node whose counts leave no room for the wallet's `own`
    /// outputs. A second one means that the wallet has an output placed wrongly.
    async fn distribution(
        &self,
        height: u64,
        own: &[OutputPlace],
    ) -> Result<Distribution, MoneroError>;

    async fn ring_members(
        &self,
        endpoint: &str,
        indexes: &[u64],
    ) -> Result<Vec<Option<[Point; 2]>>, MoneroError>;

    /// Exactly one attempt. A transport failure leaves the outcome unknown, so the
    /// caller rechecks by txid before it resends the same bytes.
    async fn broadcast(
        &self,
        endpoint: Option<&str>,
        transaction: &Transaction,
    ) -> Result<BroadcastReply, MoneroError>;

    /// In a block or in the node's pool. Scanning sees only blocks, so only this tells
    /// a send still in a mempool from a forgotten one.
    async fn is_known(&self, endpoint: Option<&str>, txid: [u8; 32]) -> Result<bool, MoneroError>;
}

pub(crate) struct PooledNode {
    pool: Arc<Pool<DaemonEndpoint>>,
}

impl fmt::Debug for PooledNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledNode").field("endpoints", &self.pool.endpoints().len()).finish()
    }
}

impl PooledNode {
    pub(crate) const fn new(pool: Arc<Pool<DaemonEndpoint>>) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MoneroNode for PooledNode {
    /// Falls back to a node still catching up, since a user may run just one.
    async fn tip_height(&self) -> Result<u64, MoneroError> {
        let best = BestAnswer::default();
        let answered = self
            .pool
            .call("monero.tip_height", classify, async |node: Arc<DaemonEndpoint>| {
                let tip = node.tip().await?;
                if tip.is_synchronized {
                    return Ok(tip.height);
                }
                Err(best.set_aside(node.label(), tip.height, tip.height))
            })
            .await;
        Ok(best.settle(answered)?)
    }

    async fn blocks(&self, range: RangeInclusive<u64>) -> Result<Vec<ScannableBlock>, MoneroError> {
        let from = height_index(*range.start())?;
        let to = height_index(*range.end())?;
        Ok(self
            .pool
            .call("monero.blocks", classify, async |node: Arc<DaemonEndpoint>| {
                node.scannable_blocks(from..=to).await
            })
            .await?)
    }

    async fn blocks_from(
        &self,
        source: BlockSource<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<ScannableBlock>, MoneroError> {
        const OPERATION: &str = "monero.blocks_from";
        let from = height_index(*range.start())?;
        let to = height_index(*range.end())?;
        let read = async |node: Arc<DaemonEndpoint>| node.scannable_blocks(from..=to).await;
        Ok(match source {
            BlockSource::Only(url) => self.pool.call_at(url, OPERATION, classify, read).await?,
            BlockSource::AnyBut(url) => {
                let standing = |endpoint: &Endpoint| {
                    if endpoint.url() == url { Standing::Excluded } else { Standing::Preferred }
                };
                self.pool.call_ranked(OPERATION, classify, standing, read).await?
            }
        })
    }

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
        Ok(self
            .pool
            .call("monero.fee_ladder", classify, async |node: Arc<DaemonEndpoint>| {
                node.fee_ladder().await
            })
            .await?)
    }

    async fn distribution(
        &self,
        height: u64,
        own: &[OutputPlace],
    ) -> Result<Distribution, MoneroError> {
        let best = BestAnswer::default();
        let has_passed_over = AtomicBool::new(false);
        let answered = self
            .pool
            .call("monero.distribution", classify, async |node: Arc<DaemonEndpoint>| {
                let cumulative_outputs = node.output_distribution(height).await?;
                let distribution = Distribution::new(cumulative_outputs, height, node.url());
                if own.iter().all(|&output| distribution.holds(output))
                    || has_passed_over.swap(true, Ordering::Relaxed)
                {
                    return Ok(distribution);
                }
                Err(best.set_aside(node.label(), 0, distribution))
            })
            .await;
        Ok(best.settle(answered)?)
    }

    async fn ring_members(
        &self,
        endpoint: &str,
        indexes: &[u64],
    ) -> Result<Vec<Option<[Point; 2]>>, MoneroError> {
        Ok(self
            .pool
            .call_at(
                endpoint,
                "monero.ring_members",
                classify,
                async |node: Arc<DaemonEndpoint>| node.ring_members(indexes).await,
            )
            .await?)
    }

    async fn broadcast(
        &self,
        endpoint: Option<&str>,
        transaction: &Transaction,
    ) -> Result<BroadcastReply, MoneroError> {
        let send = async |node: Arc<DaemonEndpoint>| node.send_raw_transaction(transaction).await;
        Ok(match endpoint {
            Some(url) => self.pool.call_at(url, "monero.broadcast", classify, send).await?,
            None => self.pool.broadcast_once("monero.broadcast", classify, send).await?,
        })
    }

    async fn is_known(&self, endpoint: Option<&str>, txid: [u8; 32]) -> Result<bool, MoneroError> {
        let ask = async |node: Arc<DaemonEndpoint>| node.is_known(txid).await;
        Ok(match endpoint {
            Some(url) => self.pool.call_at(url, "monero.is_known", classify, ask).await?,
            None => self.pool.call("monero.is_known", classify, ask).await?,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Delivery {
    pub reply: BroadcastReply,
    /// The ring node may hold the transaction, so another node's refusal proves nothing.
    pub can_be_held_elsewhere: bool,
}

pub(crate) async fn broadcast_through_ring(
    node: &dyn MoneroNode,
    endpoint: &str,
    transaction: &Transaction,
) -> Result<Delivery, MoneroError> {
    match node.broadcast(Some(endpoint), transaction).await {
        Ok(reply) => Ok(Delivery { reply, can_be_held_elsewhere: false }),
        Err(error) => {
            tracing::debug!(
                target: TARGET,
                %error,
                "the ring node did not answer a broadcast, so another node is offered it"
            );
            let reply = node.broadcast(None, transaction).await?;
            Ok(Delivery { reply, can_be_held_elsewhere: !error.is_unsent() })
        }
    }
}

pub(crate) fn height_index(height: u64) -> Result<usize, MoneroError> {
    usize::try_from(height).map_err(|_| MoneroError::HeightOutOfRange { height })
}

const fn classify(_error: &NetError) -> Outcome {
    Outcome::Rotate
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;

    #[test]
    fn an_unusable_answer_comes_back_from_the_pool_unwrapped() {
        let answered = MoneroError::answer(&endpoint(), "the node quoted no fee");
        let carried = NetError::from(answered);
        assert!(matches!(MoneroError::from(carried), MoneroError::Answer { .. }));
    }
}
