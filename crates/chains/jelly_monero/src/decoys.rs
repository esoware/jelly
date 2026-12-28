use std::collections::BTreeMap;
use std::fmt;
use std::ops::{Bound, RangeBounds};

use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::traits::IsIdentity as _;
use monero_interface::{
    EvaluateUnlocked, InterfaceError, ProvidesBlockchainMeta, ProvidesUnvalidatedDecoys,
    TransactionsError,
};
use monero_wallet::ed25519::Point;
use monero_wallet::ringct::clsag::Decoys;
use monero_wallet::{OutputWithDecoys, WalletOutput};
use parking_lot::Mutex;
use rand_core_06::OsRng;
use zeroize::Zeroizing;

use crate::error::MoneroError;
use crate::node::{MoneroNode, height_index};
use crate::params::RING_LEN;

const TARGET: &str = "jelly::monero::decoys";

/// Covers every block since `RingCT` began, a download of three megabytes on mainnet, so it's
/// cached for a window.
///
/// `endpoint` is the canonical URL, since only the URL tells two endpoints on one host
/// apart. It can carry credentials, so `Debug` omits it.
pub struct Distribution {
    cumulative_outputs: Vec<u64>,
    height: u64,
    endpoint: String,
}

impl fmt::Debug for Distribution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Distribution")
            .field("height", &self.height)
            .field("blocks", &self.cumulative_outputs.len())
            .finish_non_exhaustive()
    }
}

impl Distribution {
    pub fn new(cumulative_outputs: Vec<u64>, height: u64, endpoint: &str) -> Self {
        Self { cumulative_outputs, height, endpoint: endpoint.to_owned() }
    }

    pub(crate) const fn height(&self) -> u64 {
        self.height
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn output_count(&self) -> u64 {
        self.cumulative_outputs.last().copied().unwrap_or_default()
    }
}

/// No `Debug`, because the output carries its key offset.
pub(crate) struct Candidate {
    pub output: WalletOutput,
    pub key_image: [u8; 32],
    pub ring: Option<Vec<u64>>,
}

/// Key (32), key offset (32), and commitment (40), which precede the decoys in the
/// encoding `OutputWithDecoys::read` takes.
const OUTPUT_DATA_BYTES: usize = 104;

struct RingSource<'a> {
    node: &'a dyn MoneroNode,
    distribution: &'a Distribution,
    height: usize,
    /// `InterfaceError` can't carry a [`MoneroError`], so the real one waits here.
    failure: Mutex<Option<MoneroError>>,
}

impl RingSource<'_> {
    fn stash(&self, error: MoneroError) -> InterfaceError {
        let text = error.to_string();
        *self.failure.lock() = Some(error);
        InterfaceError::InterfaceError(text)
    }
}

impl ProvidesBlockchainMeta for RingSource<'_> {
    fn latest_block_number(&self) -> impl Send + Future<Output = Result<usize, InterfaceError>> {
        async move { Ok(self.height) }
    }
}

impl ProvidesUnvalidatedDecoys for RingSource<'_> {
    fn ringct_output_distribution(
        &self,
        range: impl Send + RangeBounds<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u64>, InterfaceError>> {
        async move {
            let block_count = match range.end_bound() {
                Bound::Included(end) => end.saturating_add(1),
                Bound::Excluded(end) => *end,
                Bound::Unbounded => usize::MAX,
            };
            Ok(self.distribution.cumulative_outputs.iter().take(block_count).copied().collect())
        }
    }

    fn unlocked_ringct_outputs(
        &self,
        indexes: &[u64],
        _evaluate_unlocked: EvaluateUnlocked,
    ) -> impl Send + Future<Output = Result<Vec<Option<[Point; 2]>>, TransactionsError>> {
        async move {
            self.node
                .ring_members(self.distribution.endpoint(), indexes)
                .await
                .map_err(|error| TransactionsError::InterfaceError(self.stash(error)))
        }
    }
}

/// Fills `chosen` as it goes, so a failure on a later candidate loses none of the
/// earlier rings.
///
/// A candidate's earlier ring is reused while it still holds, because two rings for
/// one output reveal it by intersection. All members come from one node, because a
/// ring stitched from two nodes' answers tells each something about the real member.
pub(crate) async fn select_rings(
    node: &dyn MoneroNode,
    distribution: &Distribution,
    candidates: &[Candidate],
    chosen: &mut BTreeMap<[u8; 32], Vec<u64>>,
) -> Result<Vec<OutputWithDecoys>, MoneroError> {
    let height = height_index(distribution.height())?;
    let source = RingSource { node, distribution, height, failure: Mutex::new(None) };
    let mut selected = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(positions) = &candidate.ring
            && let Some(reused) = reuse(node, distribution, &candidate.output, positions).await?
        {
            chosen.insert(candidate.key_image, positions.clone());
            selected.push(reused);
            continue;
        }
        let with_decoys =
            OutputWithDecoys::new(&mut OsRng, &source, RING_LEN, height, candidate.output.clone())
                .await
                .map_err(|error| {
                    source.failure.lock().take().unwrap_or_else(|| {
                        tracing::debug!(target: TARGET, %error, "ring selection failed");
                        MoneroError::Decoys
                    })
                })?;
        chosen.insert(candidate.key_image, with_decoys.decoys().positions());
        selected.push(with_decoys);
    }
    Ok(selected)
}

async fn reuse(
    node: &dyn MoneroNode,
    distribution: &Distribution,
    output: &WalletOutput,
    positions: &[u64],
) -> Result<Option<OutputWithDecoys>, MoneroError> {
    let Ok(signer) = positions.binary_search(&output.index_on_blockchain()) else {
        return Ok(None);
    };
    let is_shaped = positions.len() == usize::from(RING_LEN)
        && positions.is_sorted_by(|before, after| before < after)
        && positions.last().is_some_and(|last| *last < distribution.output_count());
    if !is_shaped {
        return Ok(None);
    }
    let members = node.ring_members(distribution.endpoint(), positions).await?;
    if members.len() != positions.len() {
        return Err(MoneroError::Decoys);
    }
    let real = [output.key(), output.commitment().commit()];
    let mut ring = Vec::with_capacity(members.len());
    for (index, member) in members.into_iter().enumerate() {
        let Some(member) = member else { return Ok(None) };
        let is_usable = if index == signer {
            member == real
        } else {
            member.iter().all(|point| {
                CompressedEdwardsY(point.compress().to_bytes())
                    .decompress()
                    .is_some_and(|point| point.is_torsion_free() && !point.is_identity())
            })
        };
        if !is_usable {
            return Ok(None);
        }
        ring.push(member);
    }
    let offsets = positions
        .iter()
        .scan(0, |previous, &position| {
            let offset = position - *previous;
            *previous = position;
            Some(offset)
        })
        .collect();
    let signer = u8::try_from(signer).expect("a ring has sixteen members");
    let decoys = Decoys::new(offsets, signer, ring).expect("the ring was checked for shape");
    let mut bytes =
        Zeroizing::new(Vec::with_capacity(OUTPUT_DATA_BYTES + decoys.serialize().len()));
    bytes.extend_from_slice(&output.key().compress().to_bytes());
    output.key_offset().write(&mut *bytes).expect("writing to a Vec cannot fail");
    output.commitment().write(&mut *bytes).expect("writing to a Vec cannot fail");
    decoys.write(&mut *bytes).expect("writing to a Vec cannot fail");
    let assembled = OutputWithDecoys::read(&mut bytes.as_slice())
        .expect("an output and its decoys read back as they were written");
    Ok(Some(assembled))
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use async_trait::async_trait;
    use monero_interface::ScannableBlock;
    use monero_wallet::transaction::Transaction;

    use super::*;
    use crate::broadcast::BroadcastReply;
    use crate::fee::FeeLadder;
    use crate::fixtures::recorded_outputs;
    use crate::node::BlockSource;

    /// Holds one real output and makes up the rest.
    #[derive(Debug)]
    struct RingNode {
        place: u64,
        real: [Point; 2],
    }

    #[async_trait]
    impl MoneroNode for RingNode {
        async fn tip_height(&self) -> Result<u64, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn blocks(
            &self,
            _range: RangeInclusive<u64>,
        ) -> Result<Vec<ScannableBlock>, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn blocks_from(
            &self,
            _source: BlockSource<'_>,
            _range: RangeInclusive<u64>,
        ) -> Result<Vec<ScannableBlock>, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn distribution(&self, _height: u64) -> Result<Distribution, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn ring_members(
            &self,
            _endpoint: &str,
            indexes: &[u64],
        ) -> Result<Vec<Option<[Point; 2]>>, MoneroError> {
            let decoy = Point::biased_hash([1; 32]);
            let member = |&index| if index == self.place { self.real } else { [decoy; 2] };
            Ok(indexes.iter().map(member).map(Some).collect())
        }

        async fn broadcast(
            &self,
            _endpoint: Option<&str>,
            _transaction: &Transaction,
        ) -> Result<BroadcastReply, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn is_known(
            &self,
            _endpoint: Option<&str>,
            _txid: [u8; 32],
        ) -> Result<bool, MoneroError> {
            unreachable!("a ring asks for members only")
        }
    }

    /// The decoys of `count` rings, each drawn anew.
    async fn decoys_drawn(cumulative_outputs: Vec<u64>, count: usize) -> Vec<u64> {
        let owned = recorded_outputs().swap_remove(0);
        let output = owned.output().clone();
        let place = output.index_on_blockchain();
        let node = RingNode { place, real: [output.key(), output.commitment().commit()] };
        let height = cumulative_outputs.len() as u64 - 1;
        let distribution = Distribution::new(cumulative_outputs, height, "https://node.invalid");
        let mut decoys = Vec::new();
        for _ in 0..count {
            let candidate =
                Candidate { output: output.clone(), key_image: owned.key_image(), ring: None };
            let mut chosen = BTreeMap::new();
            select_rings(&node, &distribution, &[candidate], &mut chosen)
                .await
                .expect("a ring is drawn");
            let ring = chosen.remove(&owned.key_image()).expect("the ring is kept");
            assert_eq!(ring.len(), usize::from(RING_LEN));
            decoys.extend(ring.into_iter().filter(|&position| position != place));
        }
        decoys
    }

    /// wallet2's `gamma` test wants a median from 1.3 to 1.4 days over 100,000 picks. Over
    /// 3,000 the median strays from 1.35 by 0.09, so this takes five times that each way.
    #[tokio::test]
    async fn decoys_are_as_old_as_wallet2_picks_them() {
        const BLOCKS: u64 = 300_000;
        const BLOCKS_A_DAY: u64 = 720;
        let newest = BLOCKS - 10;
        let mut ages: Vec<u64> = decoys_drawn((1..=BLOCKS).collect(), 200)
            .await
            .into_iter()
            .map(|position| newest.checked_sub(position).expect("no decoy is still locked"))
            .collect();
        ages.sort_unstable();
        let median = ages[ages.len() / 2];
        assert!(
            (BLOCKS_A_DAY * 9 / 10..=BLOCKS_A_DAY * 19 / 10).contains(&median),
            "a median decoy is {median} blocks old"
        );
    }

    #[tokio::test]
    async fn decoys_come_from_the_block_that_just_unlocked_and_from_none_after_it() {
        const BLOCKS: u64 = 300_000;
        const CROWD: u64 = 1_000_000;
        let height = BLOCKS - 1;
        let unlocked = height - 9;
        let cumulative = (0..BLOCKS)
            .map(|block| {
                block
                    + 1
                    + CROWD * u64::from(block >= unlocked)
                    + CROWD * u64::from(block > unlocked)
            })
            .collect::<Vec<_>>();
        let (first, past) = (unlocked, unlocked + 1 + CROWD);
        let decoys = decoys_drawn(cumulative, 100).await;
        assert!(decoys.iter().all(|&position| position < past), "a decoy is still locked");
        assert!(decoys.iter().any(|&position| position >= first), "none is as new as it may be");
    }

    #[test]
    fn a_distribution_never_prints_the_url_it_came_from() {
        let url = "https://user:secret@node.invalid:18081";
        let distribution = Distribution::new(vec![1, 2, 3], 2, url);
        let printed = format!("{distribution:?}");
        assert!(!printed.contains("user"), "{printed}");
        assert!(!printed.contains("secret"), "{printed}");
        assert_eq!(distribution.endpoint(), url, "the ring is still pinned to that node");
    }
}
