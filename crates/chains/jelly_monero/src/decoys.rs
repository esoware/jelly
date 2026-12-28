use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeBounds;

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
use crate::params::{LOCK_WINDOW, RING_LEN};
use crate::subaddress::Subaddress;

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

/// Where the wallet found an output of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputPlace {
    pub height: u64,
    pub index: u64,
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

    /// The outputs a ring can hold. The rest are still locked.
    fn unlocked_count(&self) -> u64 {
        let blocks = self.cumulative_outputs.len();
        let newest =
            usize::try_from(LOCK_WINDOW).ok().and_then(|window| blocks.checked_sub(window));
        newest.map_or(0, |newest| self.cumulative_outputs[newest])
    }

    /// Whether the counts put an unlocked output of the wallet in the block it was found in. With
    /// counts that end or slow down below it, it's the newest member of its ring for everyone to
    /// see.
    pub(crate) fn holds(&self, output: OutputPlace) -> bool {
        let block = self
            .height
            .checked_sub(output.height)
            .and_then(|blocks_above| usize::try_from(blocks_above).ok())
            .and_then(|blocks_above| self.cumulative_outputs.len().checked_sub(1 + blocks_above));
        let Some(block) = block else { return false };
        let before = block.checked_sub(1).map_or(0, |previous| self.cumulative_outputs[previous]);
        (before..self.cumulative_outputs[block]).contains(&output.index)
            && output.index < self.unlocked_count()
    }

    /// monerod's `tx_sanity_check`, which it skips for this wallet's transactions. The median of a
    /// ring lies in the last two fifths of the chain unless the counts are false.
    fn is_too_old(&self, positions: &[u64]) -> bool {
        const FEWEST_POSITIONS: usize = 11;
        const FEWEST_OUTPUTS: u64 = 10_000;
        let available = self.unlocked_count();
        if positions.len() < FEWEST_POSITIONS || available < FEWEST_OUTPUTS {
            return false;
        }
        let half = positions.len() / 2;
        let upper = u128::from(positions[half]);
        let median = if positions.len().is_multiple_of(2) {
            u128::midpoint(u128::from(positions[half - 1]), upper)
        } else {
            upper
        };
        median < u128::from(available) * 6 / 10
    }
}

/// No `Debug`, because the output carries its key offset.
pub(crate) struct Candidate {
    pub place: OutputPlace,
    pub subaddress: Subaddress,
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
    /// Always asked for through the height the distribution ends at.
    fn ringct_output_distribution(
        &self,
        _range: impl Send + RangeBounds<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u64>, InterfaceError>> {
        async move { Ok(self.distribution.cumulative_outputs.clone()) }
    }

    fn unlocked_ringct_outputs(
        &self,
        indexes: &[u64],
        _evaluate_unlocked: EvaluateUnlocked,
    ) -> impl Send + Future<Output = Result<Vec<Option<[Point; 2]>>, TransactionsError>> {
        async move {
            // Before the node sees a ring that would never be used.
            if self.distribution.is_too_old(indexes) {
                return Err(TransactionsError::InterfaceError(self.stash(MoneroError::Decoys)));
            }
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
        // In turn, so the caller can tell which coin failed.
        if !distribution.holds(candidate.place) {
            return Err(MoneroError::Decoys);
        }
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use monero_interface::ScannableBlock;
    use monero_wallet::transaction::Transaction;

    use super::*;
    use crate::broadcast::BroadcastReply;
    use crate::fee::FeeLadder;
    use crate::fixtures::recorded_outputs;
    use crate::node::{Answered, NodeChoice};

    /// Holds one real output and makes up the rest.
    #[derive(Debug)]
    struct RingNode {
        place: u64,
        real: [Point; 2],
        asked: AtomicUsize,
    }

    #[async_trait]
    impl MoneroNode for RingNode {
        async fn tip_height(&self) -> Result<u64, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn blocks(
            &self,
            _choice: NodeChoice<'_>,
            _range: RangeInclusive<u64>,
        ) -> Result<Answered<Vec<ScannableBlock>>, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn block_hashes(
            &self,
            _choice: NodeChoice<'_>,
            _range: RangeInclusive<u64>,
        ) -> Result<Vec<[u8; 32]>, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        fn distrust(&self, _endpoint: &str) {
            unreachable!("a ring asks for members only")
        }

        async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn distribution(
            &self,
            _height: u64,
            _own: &[OutputPlace],
        ) -> Result<Distribution, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn ring_members(
            &self,
            _endpoint: &str,
            indexes: &[u64],
        ) -> Result<Vec<Option<[Point; 2]>>, MoneroError> {
            self.asked.fetch_add(1, Ordering::Relaxed);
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
            _choice: NodeChoice<'_>,
            _txid: [u8; 32],
        ) -> Result<Answered<bool>, MoneroError> {
            unreachable!("a ring asks for members only")
        }
    }

    /// The decoys of `count` rings, each drawn anew.
    async fn decoys_drawn(cumulative_outputs: Vec<u64>, count: usize) -> Vec<u64> {
        let owned = recorded_outputs().swap_remove(0);
        let output = owned.output().clone();
        let place = output.index_on_blockchain();
        let node = RingNode {
            place,
            real: [output.key(), output.commitment().commit()],
            asked: AtomicUsize::new(0),
        };
        let height = cumulative_outputs.len() as u64 - 1;
        let distribution = Distribution::new(cumulative_outputs, height, "https://node.invalid");
        let mut decoys = Vec::new();
        for _ in 0..count {
            let candidate = Candidate {
                place: OutputPlace { height: 0, index: place },
                subaddress: Subaddress::PRIMARY,
                output: output.clone(),
                key_image: owned.key_image(),
                ring: None,
            };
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
        const BLOCKS: u64 = 3_000;
        const CROWD: u64 = 5_000;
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

    #[tokio::test]
    async fn a_ring_older_than_the_chain_should_give_is_not_asked_for() {
        // Every block claims the whole count, so decoys come from anywhere on the chain.
        const OUTPUTS: u64 = 100_000;
        const RINGS: usize = 40;
        let owned = recorded_outputs().swap_remove(0);
        let output = owned.output().clone();
        let place = output.index_on_blockchain();
        let node = RingNode {
            place,
            real: [output.key(), output.commitment().commit()],
            asked: AtomicUsize::new(0),
        };
        let distribution = Distribution::new(vec![OUTPUTS; 3_000], 2_999, "https://node.invalid");
        let mut kept = 0;
        for _ in 0..RINGS {
            let candidate = Candidate {
                place: OutputPlace { height: 0, index: place },
                subaddress: Subaddress::PRIMARY,
                output: output.clone(),
                key_image: owned.key_image(),
                ring: None,
            };
            let mut chosen = BTreeMap::new();
            match select_rings(&node, &distribution, &[candidate], &mut chosen).await {
                Ok(_) => {
                    let ring = &chosen[&owned.key_image()];
                    assert!(ring[7] + ring[8] >= OUTPUTS * 2 * 6 / 10, "{ring:?} is too old");
                    kept += 1;
                }
                Err(error) => {
                    assert!(matches!(error, MoneroError::Decoys), "{error}");
                    assert!(chosen.is_empty(), "a refused ring is not kept");
                }
            }
        }
        assert!(kept < RINGS, "four rings of five are too old");
        assert_eq!(node.asked.load(Ordering::Relaxed), kept, "the node sees no refused ring");
    }

    #[test]
    fn a_median_below_three_fifths_of_a_grown_chain_is_too_old() {
        let distribution = |outputs| Distribution::new(vec![outputs; 10], 9, "");
        let ring = |median: u64| {
            let mut ring = [0; 16];
            ring[7..].fill(median + 1);
            ring[7] = median - 1;
            ring
        };
        assert!(!distribution(10_000).is_too_old(&ring(6_000)));
        assert!(distribution(10_000).is_too_old(&ring(5_999)));
        assert!(!distribution(9_999).is_too_old(&ring(100)), "too few outputs to judge by");
        assert!(!distribution(10_000).is_too_old(&[1; 10]), "too few positions to judge by");
        assert!(distribution(10_000).is_too_old(&[1; 11]));
        assert!(!Distribution::new(vec![10_000; 9], 8, "").is_too_old(&[1; 16]), "none unlocked");
    }

    #[test]
    fn an_output_is_held_only_where_the_counts_put_its_block() {
        // Blocks 100 to 119, with ten outputs each.
        let counts = (1..=20).map(|blocks| blocks * 10).collect();
        let distribution = Distribution::new(counts, 119, "");
        let holds = |height, index| distribution.holds(OutputPlace { height, index });
        for (height, index, is_held) in [
            (105, 49, false),
            (105, 50, true),
            (105, 59, true),
            (105, 60, false),
            (100, 0, true),
            (100, 9, true),
            (99, 0, false),
            (110, 109, true),
            (111, 110, false),
            (120, 200, false),
            (u64::MAX, 0, false),
        ] {
            assert_eq!(holds(height, index), is_held, "output {index} in block {height}");
        }
        let short = Distribution::new(vec![5; 9], 119, "");
        assert!(!short.holds(OutputPlace { height: 119, index: 1 }), "nothing is unlocked");
        assert!(!Distribution::new(Vec::new(), 0, "").holds(OutputPlace { height: 0, index: 0 }));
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
