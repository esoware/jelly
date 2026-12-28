use std::collections::BTreeSet;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use jelly_net::{BestAnswer, Endpoint, NetError, Outcome, Pool, Standing};
use monero_interface::ScannableBlock;
use monero_wallet::ed25519::Point;
use monero_wallet::transaction::{Pruned, Transaction};
use parking_lot::Mutex;

use crate::broadcast::BroadcastReply;
use crate::daemon::DaemonEndpoint;
use crate::decoys::{Distribution, OutputPlace};
use crate::error::MoneroError;
use crate::fee::FeeLadder;

const TARGET: &str = "jelly::monero::node";

/// Endpoints go by their URL, the canonical one.
#[derive(Debug, Clone, Copy)]
pub enum NodeChoice<'a> {
    Any,
    Only(&'a str),
    AnyBut(&'a str),
}

#[derive(Debug)]
pub struct Answered<T> {
    pub value: T,
    pub endpoint: String,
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
    async fn blocks(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Answered<Vec<ScannableBlock>>, MoneroError>;

    async fn block_hashes(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<[u8; 32]>, MoneroError>;

    /// Asks every other node before this one from now on.
    fn distrust(&self, endpoint: &str);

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

    /// In a block or in the node's pool, also where a restricted node leaves it out of
    /// [`MoneroNode::pool_txids`].
    async fn is_known(
        &self,
        choice: NodeChoice<'_>,
        txid: [u8; 32],
    ) -> Result<Answered<bool>, MoneroError>;

    async fn pool_txids(&self) -> Result<Answered<Vec<[u8; 32]>>, MoneroError>;

    /// Leaves out those the pool has lost since it was listed. A restricted node takes at most
    /// 100 at once.
    async fn pool_transactions(
        &self,
        endpoint: &str,
        txids: &[[u8; 32]],
    ) -> Result<Vec<([u8; 32], Transaction<Pruned>)>, MoneroError>;
}

pub(crate) struct PooledNode {
    pool: Arc<Pool<DaemonEndpoint>>,
    /// By URL. The pool's own ranking counts answers, and a node on another branch gives them.
    distrusted: Mutex<BTreeSet<String>>,
}

impl fmt::Debug for PooledNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledNode")
            .field("endpoints", &self.pool.endpoints().len())
            .field("distrusted", &self.distrusted.lock().len())
            .finish()
    }
}

impl PooledNode {
    pub(crate) const fn new(pool: Arc<Pool<DaemonEndpoint>>) -> Self {
        Self { pool, distrusted: Mutex::new(BTreeSet::new()) }
    }

    fn standing(&self, endpoint: &Endpoint) -> Standing {
        if self.distrusted.lock().contains(endpoint.url()) {
            Standing::Fallback
        } else {
            Standing::Preferred
        }
    }

    async fn ask<T, F, Fut>(
        &self,
        choice: NodeChoice<'_>,
        operation: &'static str,
        read: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<DaemonEndpoint>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        let excluded = match choice {
            NodeChoice::Any => None,
            NodeChoice::Only(url) => {
                return self.pool.call_at(url, operation, classify, read).await;
            }
            NodeChoice::AnyBut(url) => Some(url),
        };
        let standing = |endpoint: &Endpoint| {
            if excluded == Some(endpoint.url()) {
                Standing::Excluded
            } else {
                self.standing(endpoint)
            }
        };
        self.pool.call_ranked(operation, classify, standing, read).await
    }
}

#[async_trait]
impl MoneroNode for PooledNode {
    /// Falls back to a node still catching up, since a user may run just one.
    async fn tip_height(&self) -> Result<u64, MoneroError> {
        let best = BestAnswer::default();
        let answered = self
            .ask(NodeChoice::Any, "monero.tip_height", async |node: Arc<DaemonEndpoint>| {
                let tip = node.tip().await?;
                if tip.is_synchronized {
                    return Ok(tip.height);
                }
                Err(best.set_aside(node.label(), tip.height, tip.height))
            })
            .await;
        Ok(best.settle(answered)?)
    }

    async fn blocks(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Answered<Vec<ScannableBlock>>, MoneroError> {
        let from = height_index(*range.start())?;
        let to = height_index(*range.end())?;
        let read = async |node: Arc<DaemonEndpoint>| {
            let value = node.scannable_blocks(from..=to).await?;
            Ok(Answered { value, endpoint: node.url().to_owned() })
        };
        Ok(self.ask(choice, "monero.blocks", read).await?)
    }

    async fn block_hashes(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<[u8; 32]>, MoneroError> {
        let read = async |node: Arc<DaemonEndpoint>| node.block_hashes(range.clone()).await;
        Ok(self.ask(choice, "monero.block_hashes", read).await?)
    }

    fn distrust(&self, endpoint: &str) {
        self.distrusted.lock().insert(endpoint.to_owned());
    }

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
        let read = async |node: Arc<DaemonEndpoint>| node.fee_ladder().await;
        Ok(self.ask(NodeChoice::Any, "monero.fee_ladder", read).await?)
    }

    async fn distribution(
        &self,
        height: u64,
        own: &[OutputPlace],
    ) -> Result<Distribution, MoneroError> {
        let best = BestAnswer::default();
        let has_passed_over = AtomicBool::new(false);
        let answered = self
            .ask(NodeChoice::Any, "monero.distribution", async |node: Arc<DaemonEndpoint>| {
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
        let read = async |node: Arc<DaemonEndpoint>| node.ring_members(indexes).await;
        Ok(self.ask(NodeChoice::Only(endpoint), "monero.ring_members", read).await?)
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

    async fn is_known(
        &self,
        choice: NodeChoice<'_>,
        txid: [u8; 32],
    ) -> Result<Answered<bool>, MoneroError> {
        let read = async |node: Arc<DaemonEndpoint>| {
            let value = node.is_known(txid).await?;
            Ok(Answered { value, endpoint: node.url().to_owned() })
        };
        Ok(self.ask(choice, "monero.is_known", read).await?)
    }

    async fn pool_txids(&self) -> Result<Answered<Vec<[u8; 32]>>, MoneroError> {
        let read = async |node: Arc<DaemonEndpoint>| {
            let value = node.pool_txids().await?;
            Ok(Answered { value, endpoint: node.url().to_owned() })
        };
        Ok(self.ask(NodeChoice::Any, "monero.pool_txids", read).await?)
    }

    async fn pool_transactions(
        &self,
        endpoint: &str,
        txids: &[[u8; 32]],
    ) -> Result<Vec<([u8; 32], Transaction<Pruned>)>, MoneroError> {
        let read = async |node: Arc<DaemonEndpoint>| node.pool_transactions(txids).await;
        Ok(self.ask(NodeChoice::Only(endpoint), "monero.pool_transactions", read).await?)
    }
}

#[derive(Debug)]
pub(crate) struct Delivery {
    pub reply: BroadcastReply,
    /// The ring node may hold the transaction, so another node's refusal proves nothing.
    pub can_be_held_elsewhere: bool,
}

/// An error is unsent only if neither node was offered the transaction.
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
            match node.broadcast(None, transaction).await {
                Ok(reply) => Ok(Delivery { reply, can_be_held_elsewhere: !error.is_unsent() }),
                Err(other) => Err(if error.is_unsent() { other } else { error }),
            }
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
