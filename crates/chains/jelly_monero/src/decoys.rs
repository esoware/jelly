use std::collections::BTreeMap;
use std::fmt;
use std::future::ready;
use std::ops::RangeBounds;
use std::sync::Arc;

use futures_util::FutureExt as _;
use monero_interface::{
    EvaluateUnlocked, InterfaceError, ProvidesBlockchainMeta, ProvidesUnvalidatedDecoys,
    TransactionsError,
};
use monero_wallet::ed25519::Point;
use monero_wallet::ringct::clsag::Decoys;
use monero_wallet::{OutputWithDecoys, WalletOutput};
use parking_lot::Mutex;
use rand_core_06::{OsRng, RngCore as _};
use tokio::task::spawn_blocking;
use zeroize::Zeroizing;

use crate::address::has_prime_order;
use crate::cursor::Blobs;
use crate::error::MoneroError;
use crate::node::{MoneroNode, height_index};
use crate::params::{LOCK_WINDOW, RING_LEN};
use crate::state::ScanState;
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
#[derive(Clone)]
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

/// A ring and these make up the 75 positions wallet2 asks for.
const SPARES: u8 = 59;

/// Lets the library pick positions without asking a node for them.
struct Picker<'a> {
    distribution: &'a Distribution,
    height: usize,
    real: [Point; 2],
}

impl ProvidesBlockchainMeta for Picker<'_> {
    fn latest_block_number(&self) -> impl Send + Future<Output = Result<usize, InterfaceError>> {
        ready(Ok(self.height))
    }
}

impl ProvidesUnvalidatedDecoys for Picker<'_> {
    /// Always asked for through the height the distribution ends at.
    fn ringct_output_distribution(
        &self,
        _range: impl Send + RangeBounds<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u64>, InterfaceError>> {
        ready(Ok(self.distribution.cumulative_outputs.clone()))
    }

    /// The library keeps every position whose output it could put in a ring.
    fn unlocked_ringct_outputs(
        &self,
        indexes: &[u64],
        _evaluate_unlocked: EvaluateUnlocked,
    ) -> impl Send + Future<Output = Result<Vec<Option<[Point; 2]>>, TransactionsError>> {
        ready(Ok(vec![Some(self.real); indexes.len()]))
    }
}

/// The coin's own position and `decoys` others, ascending.
fn pick(
    distribution: &Distribution,
    output: &WalletOutput,
    decoys: u8,
) -> Result<Vec<u64>, MoneroError> {
    let height = height_index(distribution.height())?;
    let picker = Picker { distribution, height, real: real_member(output) };
    let picked = OutputWithDecoys::new(&mut OsRng, &picker, decoys + 1, height, output.clone())
        .now_or_never()
        .expect("the picker has every answer at hand")
        .map_err(|error| {
            tracing::debug!(target: TARGET, %error, "no decoys could be picked");
            MoneroError::Decoys
        })?;
    Ok(picked.decoys().positions())
}

fn real_member(output: &WalletOutput) -> [Point; 2] {
    [output.key(), output.commitment().commit()]
}

struct Draw {
    coin: Candidate,
    /// Ascending, the coin included.
    ring: Vec<u64>,
    /// In random order. They stand in for members the node denies.
    spares: Vec<u64>,
}

impl Draw {
    /// Keeps what it can of the ring the coin was offered with. Whoever saw both would find the
    /// coin among the members they share.
    fn new(distribution: &Distribution, coin: Candidate) -> Result<Self, MoneroError> {
        let place = coin.output.index_on_blockchain();
        // A ring around a place the coin turned out not to have names the coin if it's kept.
        let known = coin.ring.as_ref().filter(|ring| ring.contains(&place));
        let mut ring = if let Some(known) = known {
            // One position the node doesn't have fails the whole request.
            let bound = distribution.output_count();
            known.iter().copied().filter(|&position| position < bound).collect()
        } else {
            let ring = pick(distribution, &coin.output, RING_LEN - 1)?;
            // Before the node sees a ring that would never be used.
            if distribution.is_too_old(&ring) {
                return Err(MoneroError::Decoys);
            }
            ring
        };
        let mut left = pick(distribution, &coin.output, SPARES)?;
        left.retain(|position| !ring.contains(position));
        let mut spares = Vec::with_capacity(left.len());
        while !left.is_empty() {
            let at = OsRng.next_u64() % left.len() as u64;
            spares.push(left.swap_remove(usize::try_from(at).expect("an index of the list")));
        }
        let missing = usize::from(RING_LEN).saturating_sub(ring.len()).min(spares.len());
        ring.extend(spares.drain(..missing));
        ring.sort_unstable();
        Ok(Self { coin, ring, spares })
    }

    /// Ascending, so the node can't tell a spare or the coin from the rest.
    fn asked(&self) -> Vec<u64> {
        let mut asked: Vec<u64> = self.ring.iter().chain(&self.spares).copied().collect();
        asked.sort_unstable();
        asked
    }

    fn complete(&self, answers: &BTreeMap<u64, [Point; 2]>) -> Result<Completed, Refusal> {
        let place = self.coin.output.index_on_blockchain();
        if answers.get(&place) != Some(&real_member(&self.coin.output)) {
            return Err(Refusal::Coin(self.coin.key_image));
        }
        let ring: BTreeMap<u64, [Point; 2]> = self
            .ring
            .iter()
            .chain(&self.spares)
            .filter_map(|&position| Some((position, *answers.get(&position)?)))
            .filter(|(_, member)| member.iter().copied().all(has_prime_order))
            .take(usize::from(RING_LEN))
            .collect();
        if ring.len() < usize::from(RING_LEN) {
            return Err(Refusal::Members);
        }
        let output = with_ring(&self.coin.output, &ring);
        let ring = ring.into_keys().collect();
        Ok(Completed { key_image: self.coin.key_image, ring, output })
    }
}

enum Refusal {
    /// The node denies the coin itself, by its key image.
    Coin([u8; 32]),
    /// It denies most of the outputs it counted itself.
    Members,
}

struct Completed {
    key_image: [u8; 32],
    ring: Vec<u64>,
    output: OutputWithDecoys,
}

fn with_ring(output: &WalletOutput, ring: &BTreeMap<u64, [Point; 2]>) -> OutputWithDecoys {
    let offsets = ring
        .keys()
        .scan(0, |previous, &position| {
            let offset = position - *previous;
            *previous = position;
            Some(offset)
        })
        .collect();
    let signer = ring.range(..output.index_on_blockchain()).count();
    let signer = u8::try_from(signer).expect("a ring has sixteen members");
    let decoys = Decoys::new(offsets, signer, ring.values().copied().collect())
        .expect("the ring holds the coin and fifteen others");
    let mut bytes =
        Zeroizing::new(Vec::with_capacity(OUTPUT_DATA_BYTES + decoys.serialize().len()));
    bytes.extend_from_slice(&output.key().compress().to_bytes());
    output.key_offset().write(&mut *bytes).expect("writing to a Vec cannot fail");
    output.commitment().write(&mut *bytes).expect("writing to a Vec cannot fail");
    decoys.write(&mut *bytes).expect("writing to a Vec cannot fail");
    OutputWithDecoys::read(&mut bytes.as_slice())
        .expect("an output and its decoys read back as they were written")
}

/// All members come from one node, because a ring stitched from two nodes' answers tells each
/// something about the real member.
pub(crate) struct RingMaker<'a> {
    pub node: &'a dyn MoneroNode,
    pub distribution: &'a Arc<Distribution>,
    pub state: &'a Mutex<ScanState>,
    pub blobs: &'a Blobs,
}

impl RingMaker<'_> {
    /// Asks once for the rings of all these coins. A request for the rest of a ring would name
    /// the decoys in it.
    pub(crate) async fn make(
        &self,
        coins: &[Candidate],
    ) -> Result<Vec<OutputWithDecoys>, MoneroError> {
        let endpoint = self.distribution.endpoint();
        if let Some(coin) = coins.iter().find(|coin| !self.distribution.holds(coin.place)) {
            self.state.lock().doubt_index(coin.key_image, endpoint);
            return Err(MoneroError::Decoys);
        }
        let coins = coins.to_vec();
        let distribution = Arc::clone(self.distribution);
        let drawn = off_thread(move || {
            coins
                .into_iter()
                .map(|coin| Draw::new(&distribution, coin))
                .collect::<Result<Vec<_>, _>>()
        })
        .await?
        // Its counts gave no ring, or one far older than the chain should give.
        .inspect_err(|_| self.node.distrust(endpoint))?;

        // The node has seen a ring once it's asked for it, whether or not its answer arrives.
        self.keep(drawn.iter().map(|draw| (draw.coin.key_image, draw.ring.clone())).collect())
            .await?;
        let asked: Vec<u64> = drawn.iter().flat_map(Draw::asked).collect();
        let members = self.node.ring_members(endpoint, &asked).await?;
        if members.len() != asked.len() {
            return Err(MoneroError::Decoys);
        }
        let answers: BTreeMap<u64, [Point; 2]> = asked
            .into_iter()
            .zip(members)
            .filter_map(|(position, member)| Some((position, member?)))
            .collect();
        let completed = off_thread(move || {
            drawn.iter().map(|draw| draw.complete(&answers)).collect::<Result<Vec<_>, _>>()
        })
        .await?;
        let completed = completed.map_err(|refusal| {
            match refusal {
                // The node that served the coin's block may have misplaced it, not this one.
                Refusal::Coin(key_image) => self.state.lock().doubt_index(key_image, endpoint),
                Refusal::Members => self.node.distrust(endpoint),
            }
            MoneroError::Decoys
        })?;
        self.keep(completed.iter().map(|coin| (coin.key_image, coin.ring.clone())).collect())
            .await?;
        Ok(completed.into_iter().map(|coin| coin.output).collect())
    }

    async fn keep(&self, rings: BTreeMap<[u8; 32], Vec<u64>>) -> Result<(), MoneroError> {
        let has_changed = self.state.lock().sends_mut().remember_rings(rings);
        if has_changed { self.blobs.write_sends(self.state).await } else { Ok(()) }
    }
}

/// Each pick copies the whole distribution, and a sweep makes hundreds.
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, MoneroError> {
    spawn_blocking(work)
        .await
        .map_err(|_| MoneroError::Internal { context: "the ring selection did not finish" })
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;
    use std::slice;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use jelly_core::test_util::MemoryCursorStore;
    use monero_interface::ScannableBlock;
    use monero_wallet::ed25519::CompressedPoint;
    use monero_wallet::transaction::{Pruned, Transaction};

    use super::*;
    use crate::broadcast::BroadcastReply;
    use crate::fee::FeeLadder;
    use crate::fixtures::{PUBLIC_SPEND, recorded_outputs};
    use crate::node::{Answered, NodeChoice};

    /// Holds one real output and makes up the rest.
    #[derive(Debug)]
    struct RingNode {
        place: u64,
        real: [Point; 2],
        asked: AtomicUsize,
        distrusted: AtomicUsize,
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
            self.distrusted.fetch_add(1, Ordering::Relaxed);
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

        async fn pool_txids(&self) -> Result<Answered<Vec<[u8; 32]>>, MoneroError> {
            unreachable!("a ring asks for members only")
        }

        async fn pool_transactions(
            &self,
            _endpoint: &str,
            _txids: &[[u8; 32]],
        ) -> Result<Vec<([u8; 32], Transaction<Pruned>)>, MoneroError> {
            unreachable!("a ring asks for members only")
        }
    }

    /// The recorded coin, the first output of the chain.
    fn coin() -> Candidate {
        let owned = recorded_outputs().swap_remove(0);
        Candidate {
            place: OutputPlace { height: 0, index: owned.output().index_on_blockchain() },
            subaddress: Subaddress::PRIMARY,
            output: owned.output().clone(),
            key_image: owned.key_image(),
            ring: None,
        }
    }

    /// The decoys and the spares of `count` rings, each drawn anew.
    fn decoys_drawn(cumulative_outputs: Vec<u64>, count: usize) -> Vec<u64> {
        let coin = coin();
        let height = cumulative_outputs.len() as u64 - 1;
        let distribution = Distribution::new(cumulative_outputs, height, "https://node.invalid");
        let mut decoys = Vec::new();
        for _ in 0..count {
            let draw = Draw::new(&distribution, coin.clone()).expect("a ring is drawn");
            assert_eq!(draw.ring.len(), usize::from(RING_LEN));
            decoys.extend(draw.asked().into_iter().filter(|&at| at != coin.place.index));
        }
        decoys
    }

    /// wallet2's `gamma` test wants a median from 1.3 to 1.4 days over 100,000 picks. Over
    /// 3,000 the median strays from 1.35 by 0.09, so this takes five times that each way.
    #[test]
    fn decoys_are_as_old_as_wallet2_picks_them() {
        const BLOCKS: u64 = 300_000;
        const BLOCKS_A_DAY: u64 = 720;
        let newest = BLOCKS - 10;
        let mut ages: Vec<u64> = decoys_drawn((1..=BLOCKS).collect(), 40)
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

    #[test]
    fn decoys_come_from_the_block_that_just_unlocked_and_from_none_after_it() {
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
        let decoys = decoys_drawn(cumulative, 100);
        assert!(decoys.iter().all(|&position| position < past), "a decoy is still locked");
        assert!(decoys.iter().any(|&position| position >= first), "none is as new as it may be");
    }

    #[tokio::test]
    async fn a_ring_older_than_the_chain_should_give_is_not_asked_for() {
        // Every block claims the whole count, so decoys come from anywhere on the chain.
        const OUTPUTS: u64 = 100_000;
        const RINGS: usize = 40;
        let coin = coin();
        let node = RingNode {
            place: coin.place.index,
            real: real_member(&coin.output),
            asked: AtomicUsize::new(0),
            distrusted: AtomicUsize::new(0),
        };
        let counts = vec![OUTPUTS; 3_000];
        let distribution = Arc::new(Distribution::new(counts, 2_999, "https://node.invalid"));
        let blobs = Blobs::new(Arc::new(MemoryCursorStore::new()));
        let mut kept = 0;
        for _ in 0..RINGS {
            let state = Mutex::new(ScanState::new(PUBLIC_SPEND, 0, (1, 1)));
            let rings = RingMaker {
                node: &node,
                distribution: &distribution,
                state: &state,
                blobs: &blobs,
            };
            let made = rings.make(slice::from_ref(&coin)).await;
            let stored = state.lock().sends().rings().get(&coin.key_image).cloned();
            match made {
                Ok(_) => {
                    let ring = stored.expect("the ring is kept");
                    assert!(ring[7] + ring[8] >= OUTPUTS * 2 * 6 / 10, "{ring:?} is too old");
                    kept += 1;
                }
                Err(error) => {
                    assert!(matches!(error, MoneroError::Decoys), "{error}");
                    assert!(stored.is_none(), "a refused ring is not kept");
                }
            }
        }
        assert!(kept < RINGS, "four rings of five are too old");
        assert_eq!(node.asked.load(Ordering::Relaxed), kept, "the node sees no refused ring");
        assert_eq!(node.distrusted.load(Ordering::Relaxed), RINGS - kept, "for each refused one");
    }

    #[test]
    fn a_stored_ring_gives_up_only_the_members_the_node_does_not_have() {
        let distribution = |blocks: u64| Distribution::new((1..=blocks).collect(), blocks - 1, "");
        let ring: Vec<u64> = (0..16).map(|member| member * 60).collect();
        let draw = |blocks, ring: &[u64]| {
            let coin = Candidate { ring: Some(ring.to_vec()), ..coin() };
            Draw::new(&distribution(blocks), coin).expect("a ring is drawn").ring
        };
        assert_eq!(draw(1_000, &ring), ring);
        let shorter = draw(850, &ring);
        assert_eq!(shorter.len(), 16);
        assert!(shorter.iter().all(|&position| position < 850), "{shorter:?}");
        assert!(ring[..15].iter().all(|position| shorter.contains(position)), "{shorter:?}");

        let elsewhere: Vec<u64> = (1..17).map(|member| member * 60).collect();
        let anew = draw(1_000, &elsewhere);
        assert!(anew.contains(&0));
        assert!(
            anew.iter().filter(|position| elsewhere.contains(position)).count() < 8,
            "keeping the ring around another place would point out the coin: {anew:?}"
        );
    }

    #[test]
    fn a_node_that_denies_most_of_what_it_counted_gives_no_ring() {
        let distribution = Distribution::new((1..=3_000).collect(), 2_999, "");
        let draw = Draw::new(&distribution, coin()).expect("a ring is drawn");
        let real = real_member(&draw.coin.output);
        let decoy = [Point::biased_hash([1; 32]); 2];
        let answers = |members: usize| {
            let mut answers = BTreeMap::from([(draw.coin.place.index, real)]);
            answers.extend(draw.spares.iter().take(members).map(|&position| (position, decoy)));
            answers
        };
        assert!(matches!(draw.complete(&answers(14)), Err(Refusal::Members)));
        let Ok(completed) = draw.complete(&answers(20)) else { panic!("fifteen are enough") };
        let mut expected: Vec<u64> = draw.spares[..15].to_vec();
        expected.push(draw.coin.place.index);
        expected.sort_unstable();
        assert_eq!(completed.ring, expected, "the spares stand in by their random order");
        assert_eq!(completed.output.decoys().positions(), expected);

        let mut other = answers(20);
        other.insert(draw.coin.place.index, decoy);
        assert!(matches!(draw.complete(&other), Err(Refusal::Coin(_))));
        let mut identity = [0; 32];
        identity[0] = 1;
        let identity = CompressedPoint::from(identity).decompress().expect("the identity");
        let mut unusable = answers(15);
        unusable.insert(draw.spares[0], [decoy[0], identity]);
        assert!(matches!(draw.complete(&unusable), Err(Refusal::Members)));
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
