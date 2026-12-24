use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;

use async_trait::async_trait;
use jelly_net::{Endpoint, NetError, Outcome, Pool, Standing};
use monero_interface::ScannableBlock;
use monero_wallet::ed25519::Point;
use monero_wallet::transaction::Transaction;
use parking_lot::Mutex;

use crate::broadcast::BroadcastReply;
use crate::daemon::DaemonEndpoint;
use crate::decoys::Distribution;
use crate::error::MoneroError;
use crate::fee::FeeLadder;
use crate::params::{CHAIN, check_chain};

const TARGET: &str = "jelly::monero::node";

/// An endpoint by its canonical URL.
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

    /// A second opinion on where a block's outputs are on the blockchain. Nothing in a
    /// block proves the position a node gives.
    async fn blocks_from(
        &self,
        source: BlockSource<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<ScannableBlock>, MoneroError>;

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError>;

    /// Includes `height`.
    async fn distribution(&self, height: u64) -> Result<Distribution, MoneroError>;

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
    pub(crate) fn new(pool: Arc<Pool<DaemonEndpoint>>) -> Result<Self, MoneroError> {
        check_chain(pool.chain())?;
        if pool.endpoints().is_empty() {
            return Err(MoneroError::Net(NetError::NoEndpoints { chain: CHAIN }));
        }
        Ok(Self { pool })
    }
}

#[async_trait]
impl MoneroNode for PooledNode {
    /// A node still catching up answers only when no other does, as when the user runs
    /// just one.
    async fn tip_height(&self) -> Result<u64, MoneroError> {
        let catching_up: Mutex<Option<u64>> = Mutex::new(None);
        let answered = self
            .pool
            .call("monero.tip_height", classify, async |node: Arc<DaemonEndpoint>| {
                let tip = node.tip().await?;
                if tip.is_synchronized {
                    return Ok(tip.height);
                }
                let mut highest = catching_up.lock();
                *highest = (*highest).max(Some(tip.height));
                Err(MoneroError::answer(node.label(), "the node is still syncing").into())
            })
            .await;
        match answered {
            Ok(height) => Ok(height),
            Err(error) => catching_up.into_inner().ok_or_else(|| error.into()),
        }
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

    async fn distribution(&self, height: u64) -> Result<Distribution, MoneroError> {
        let index = height_index(height)?;
        Ok(self
            .pool
            .call("monero.distribution", classify, async |node: Arc<DaemonEndpoint>| {
                let cumulative_outputs = node.output_distribution(index).await?;
                Ok(Distribution::new(cumulative_outputs, height, node.url()))
            })
            .await?)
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
        let send = async |node: Arc<DaemonEndpoint>| broadcast_through(&node, transaction).await;
        answered(match endpoint {
            Some(url) => self.pool.call_at(url, "monero.broadcast", classify_broadcast, send).await,
            None => self.pool.broadcast_once("monero.broadcast", classify_broadcast, send).await,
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
    /// The ring node may hold the transaction too, so a refusal from another node says
    /// nothing about it.
    pub may_be_held_elsewhere: bool,
}

pub(crate) async fn broadcast_through_ring(
    node: &dyn MoneroNode,
    endpoint: &str,
    transaction: &Transaction,
) -> Result<Delivery, MoneroError> {
    match node.broadcast(Some(endpoint), transaction).await {
        Ok(reply) => Ok(Delivery { reply, may_be_held_elsewhere: false }),
        Err(error) => {
            tracing::debug!(
                target: TARGET,
                %error,
                "the ring node did not answer a broadcast, so another node is offered it"
            );
            let reply = node.broadcast(None, transaction).await?;
            Ok(Delivery { reply, may_be_held_elsewhere: !error.is_unsent() })
        }
    }
}

/// Returns a refusal as an error so the pool's classifier stops the walk. [`answered`]
/// unwraps it.
async fn broadcast_through(
    node: &DaemonEndpoint,
    transaction: &Transaction,
) -> Result<BroadcastReply, NetError> {
    match node.send_raw_transaction(transaction).await? {
        BroadcastReply::Accepted => Ok(BroadcastReply::Accepted),
        BroadcastReply::Refused(rejection) => Err(MoneroError::Rejected(rejection).into()),
    }
}

fn answered(result: Result<BroadcastReply, NetError>) -> Result<BroadcastReply, MoneroError> {
    result.or_else(|error| {
        let error = MoneroError::from(error);
        if let MoneroError::Rejected(rejection) = error {
            Ok(BroadcastReply::Refused(rejection))
        } else {
            Err(error)
        }
    })
}

pub(crate) fn height_index(height: u64) -> Result<usize, MoneroError> {
    usize::try_from(height).map_err(|_| MoneroError::HeightOutOfRange { height })
}

const fn classify(error: &NetError) -> Outcome {
    if let NetError::Rpc { code, .. } = *error {
        jelly_net::json_rpc_outcome(code)
    } else {
        Outcome::Rotate
    }
}

/// Accepting a refusal keeps the typed [`jelly_core::Rejection`] out of `AllFailed`.
fn classify_broadcast(error: &NetError) -> Outcome {
    if matches!(error.source_of::<MoneroError>(), Some(MoneroError::Rejected(_))) {
        Outcome::Accept
    } else {
        Outcome::Rotate
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        ChainId, Clock, Transport,
        test_util::{FakeClock, endpoint},
    };
    use jelly_net::{Connect, Identity, NetRuntime};

    use super::*;
    use crate::broadcast::BroadcastRefusal;

    #[derive(Debug)]
    struct NeverDials;

    #[async_trait]
    impl Connect<DaemonEndpoint> for NeverDials {
        async fn connect(&self, _endpoint: &Endpoint) -> Result<Arc<DaemonEndpoint>, NetError> {
            Err(NetError::NoEndpoints { chain: CHAIN })
        }

        async fn identify(
            &self,
            _endpoint: &Endpoint,
            _connection: &DaemonEndpoint,
        ) -> Result<Identity, NetError> {
            Ok(Identity::Unchecked)
        }
    }

    fn pool(chain: ChainId, urls: &[&str]) -> Arc<Pool<DaemonEndpoint>> {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
        let runtime = NetRuntime::new(clock);
        let endpoints = urls
            .iter()
            .filter_map(|url| Endpoint::parse(chain, Transport::MoneroRpc, url).ok())
            .collect();
        Arc::new(runtime.pool(chain, Transport::MoneroRpc, Arc::new(NeverDials), endpoints))
    }

    #[test]
    fn a_pool_for_another_chain_or_with_no_endpoints_is_refused_at_construction() {
        let wrong = PooledNode::new(pool(ChainId::Ethereum, &["https://node.invalid"]));
        assert!(matches!(wrong, Err(MoneroError::ForeignChain { chain: ChainId::Ethereum })));
        let empty = PooledNode::new(pool(CHAIN, &[]));
        assert!(matches!(empty, Err(MoneroError::Net(NetError::NoEndpoints { .. }))));
        PooledNode::new(pool(CHAIN, &["https://node.invalid:18081"])).expect("it builds");
    }

    #[test]
    fn a_refusal_is_accepted_by_the_broadcast_classifier_and_rotated_by_the_read_one() {
        let rejected =
            MoneroError::Rejected(BroadcastRefusal::FeeTooLow.into_rejection("fee too low"));
        let carried = NetError::from(rejected);
        assert_eq!(classify_broadcast(&carried), Outcome::Accept);
        assert_eq!(classify(&carried), Outcome::Rotate);

        let answered = MoneroError::answer(&endpoint(), "the node quoted no fee");
        let carried = NetError::from(answered);
        assert_eq!(classify_broadcast(&carried), Outcome::Rotate);
        assert!(matches!(MoneroError::from(carried), MoneroError::Answer { .. }));
    }
}
