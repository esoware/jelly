use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::iter::once;
use std::ops::RangeBounds;
use std::sync::Arc;

use monero_interface::{
    EvaluateUnlocked, InterfaceError, ProvidesBlockchainMeta, ProvidesUnvalidatedDecoys,
    TransactionsError,
};
use monero_wallet::ed25519::Point;
use monero_wallet::ringct::clsag::Decoys;
use monero_wallet::{DEFAULT_LOCK_WINDOW, OutputWithDecoys, WalletOutput};
use parking_lot::Mutex;
use rand_core_06::{OsRng, RngCore as _};
use tokio::runtime::Handle;
use tokio::task::{JoinHandle, spawn_blocking};
use zeroize::Zeroizing;

use crate::address::has_prime_order;
use crate::cursor::Blobs;
use crate::error::MoneroError;
use crate::node::{MoneroNode, height_index};
use crate::params::RING_LEN;
use crate::state::{OwnedOutput, ScanState};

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

    /// With counts that put it in another block, a coin can be the newest member of its ring for
    /// everyone to see.
    fn holds(&self, coin: &OwnedOutput) -> bool {
        let depth =
            usize::try_from(self.height.saturating_sub(coin.height())).unwrap_or(usize::MAX);
        let mut older = self.cumulative_outputs.iter().rev().skip(depth);
        let place = coin.output().index_on_blockchain();
        older.next().is_some_and(|&end| place < end) && older.next().is_none_or(|&end| place >= end)
    }
}

/// Key (32), key offset (32), and commitment (40), which precede the decoys in the
/// encoding `OutputWithDecoys::read` takes.
const OUTPUT_DATA_BYTES: usize = 104;

/// Asked for with each ring, as in wallet2, because a second request for what a node denies would
/// show it the members the ring keeps.
const ASKED_POSITIONS: usize = 75;

/// Each copies every count, about twenty megabytes.
const PICKS_AT_ONCE: usize = 4;

/// Lets the library pick positions without a node hearing of them.
struct Picker<'a> {
    distribution: &'a Distribution,
    height: usize,
    real: [Point; 2],
}

impl ProvidesBlockchainMeta for Picker<'_> {
    fn latest_block_number(&self) -> impl Send + Future<Output = Result<usize, InterfaceError>> {
        async move { Ok(self.height) }
    }
}

impl ProvidesUnvalidatedDecoys for Picker<'_> {
    /// Always asked for through the height the distribution ends at.
    ///
    /// The library takes its rate from the newest count, and raised counts of blocks that are still
    /// locked would make every decoy far older than the coin.
    fn ringct_output_distribution(
        &self,
        _range: impl Send + RangeBounds<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u64>, InterfaceError>> {
        async move {
            let mut counts = self.distribution.cumulative_outputs.clone();
            if let Some(unlocked) = counts.len().checked_sub(DEFAULT_LOCK_WINDOW) {
                let count = counts[unlocked];
                counts[unlocked..].fill(count);
            }
            Ok(counts)
        }
    }

    /// The library keeps every position whose output it could put in a ring.
    fn unlocked_ringct_outputs(
        &self,
        indexes: &[u64],
        _evaluate_unlocked: EvaluateUnlocked,
    ) -> impl Send + Future<Output = Result<Vec<Option<[Point; 2]>>, TransactionsError>> {
        async move { Ok(vec![Some(self.real); indexes.len()]) }
    }
}

fn real_member(output: &WalletOutput) -> [Point; 2] {
    [output.key(), output.commitment().commit()]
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
    /// Whoever sees two rings for one coin finds it among the members they share. So each ring is
    /// stored before a node hears of it, and later keeps every member it can.
    pub(crate) async fn make(
        &self,
        coins: &[OwnedOutput],
    ) -> Result<Vec<OutputWithDecoys>, MoneroError> {
        let endpoint = self.distribution.endpoint();
        if let Some(coin) = coins.iter().find(|coin| !self.distribution.holds(coin)) {
            self.state.lock().doubt_index(coin.key_image(), endpoint);
            return Err(MoneroError::Decoys);
        }
        let mut offers = Vec::with_capacity(coins.len());
        for coins in coins.chunks(PICKS_AT_ONCE) {
            let picks: Vec<_> =
                coins.iter().map(|coin| self.pick(coin, ASKED_POSITIONS - 1)).collect();
            for (coin, picked) in coins.iter().zip(picks) {
                let picked = picked
                    .await
                    .map_err(|_| MoneroError::Task { what: "the decoy selection" })??;
                offers.push(self.offer(coin, picked));
            }
        }
        self.state.lock().sends_mut().remember_rings(rings_of(coins, &offers));
        // Also if none is new, since the last write may have failed.
        self.blobs.write_sends(self.state).await?;

        let asked: BTreeSet<u64> = offers.iter().flatten().copied().collect();
        let asked: Vec<u64> = asked.into_iter().collect();
        let answers = self.node.ring_members(endpoint, &asked).await?;
        let members: BTreeMap<u64, [Point; 2]> = asked
            .into_iter()
            .zip(answers)
            .filter_map(|(position, member)| Some((position, member?)))
            .collect();
        // Takes two point multiplications, so only the members a ring needs are checked.
        let usable = |position: &u64| {
            members.get(position).filter(|member| member.iter().copied().all(has_prime_order))
        };
        if let Some(coin) = coins.iter().find(|coin| {
            usable(&coin.output().index_on_blockchain()) != Some(&real_member(coin.output()))
        }) {
            // The node that served the coin's block may have misplaced it, not this one.
            self.state.lock().doubt_index(coin.key_image(), endpoint);
            return Err(MoneroError::Decoys);
        }
        for positions in &mut offers {
            let ring = positions.iter().filter(|&position| usable(position).is_some());
            *positions = ring.take(usize::from(RING_LEN)).copied().collect();
            if positions.len() < usize::from(RING_LEN) {
                return Err(MoneroError::Decoys);
            }
        }
        let rings = rings_of(coins, &offers);
        let inputs = coins
            .iter()
            .map(|coin| with_ring(coin.output(), &rings[&coin.key_image()], &members))
            .collect();
        if self.state.lock().sends_mut().remember_rings(rings) {
            self.blobs.write_sends(self.state).await?;
        }
        Ok(inputs)
    }

    /// The coin's own position, then the rest of the ring it was offered with, then new decoys.
    fn offer(&self, coin: &OwnedOutput, mut picked: Vec<u64>) -> Vec<u64> {
        picked.sort_by_cached_key(|_| OsRng.next_u64());
        let place = coin.output().index_on_blockchain();
        let state = self.state.lock();
        // A ring around a place the coin turned out not to have names the coin if it's kept.
        let ring =
            state.sends().rings().get(&coin.key_image()).filter(|ring| ring.contains(&place));
        // One position the node doesn't have fails the whole request.
        let count = self.distribution.output_count();
        let kept = ring.into_iter().flatten().copied().filter(|&position| position < count);
        let mut seen = BTreeSet::new();
        let positions = once(place).chain(kept).chain(picked);
        positions.filter(|&position| seen.insert(position)).take(ASKED_POSITIONS).collect()
    }

    /// The coin's own position and `decoys` others.
    ///
    /// Takes about ten milliseconds, because the library copies every count and checks the points
    /// of every decoy.
    fn pick(&self, coin: &OwnedOutput, decoys: usize) -> JoinHandle<Result<Vec<u64>, MoneroError>> {
        let ring_len = u8::try_from(decoys + 1).expect("the library counts a ring in a byte");
        let distribution = Arc::clone(self.distribution);
        let output = coin.output().clone();
        spawn_blocking(move || {
            let height = height_index(distribution.height())?;
            let picker = Picker { distribution: &distribution, height, real: real_member(&output) };
            Handle::current()
                .block_on(OutputWithDecoys::new(&mut OsRng, &picker, ring_len, height, output))
                .map(|picked| picked.decoys().positions())
                .map_err(|error| {
                    tracing::debug!(target: TARGET, %error, "ring selection failed");
                    MoneroError::Decoys
                })
        })
    }
}

/// The first sixteen positions of each offer in ascending order, by key image.
fn rings_of(coins: &[OwnedOutput], offers: &[Vec<u64>]) -> BTreeMap<[u8; 32], Vec<u64>> {
    let rings = offers.iter().map(|positions| {
        let mut ring = positions[..usize::from(RING_LEN)].to_vec();
        ring.sort_unstable();
        ring
    });
    coins.iter().map(OwnedOutput::key_image).zip(rings).collect()
}

fn with_ring(
    output: &WalletOutput,
    positions: &[u64],
    members: &BTreeMap<u64, [Point; 2]>,
) -> OutputWithDecoys {
    let signer = positions.partition_point(|&position| position < output.index_on_blockchain());
    let ring = positions.iter().map(|position| members[position]).collect();
    let offsets = positions
        .iter()
        .scan(0, |previous, &position| {
            let offset = position - *previous;
            *previous = position;
            Some(offset)
        })
        .collect();
    let signer = u8::try_from(signer).expect("a ring has sixteen members");
    let decoys =
        Decoys::new(offsets, signer, ring).expect("the ring was checked for shape").serialize();
    let mut bytes = Zeroizing::new(Vec::with_capacity(OUTPUT_DATA_BYTES + decoys.len()));
    bytes.extend_from_slice(&output.key().compress().to_bytes());
    output.key_offset().write(&mut *bytes).expect("writing to a Vec cannot fail");
    output.commitment().write(&mut *bytes).expect("writing to a Vec cannot fail");
    bytes.extend_from_slice(&decoys);
    OutputWithDecoys::read(&mut bytes.as_slice())
        .expect("an output and its decoys read back as they were written")
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::MemoryCursorStore;

    use super::*;
    use crate::fixtures::{PUBLIC_SPEND, pooled, recorded_outputs};
    use crate::subaddress::Lookahead;

    /// Drawn anew around the recorded coin, the first output of the chain.
    async fn decoys_picked(cumulative_outputs: Vec<u64>, count: usize) -> Vec<u64> {
        const AT_ONCE: usize = 150;
        let height = cumulative_outputs.len() as u64 - 1;
        let distribution =
            Arc::new(Distribution::new(cumulative_outputs, height, "https://node.invalid"));
        let (_runtime, node) = pooled(&[]);
        let maker = RingMaker {
            node: &node,
            distribution: &distribution,
            state: &Mutex::new(ScanState::new(PUBLIC_SPEND, 0, Lookahead::new(1, 1))),
            blobs: &Blobs::new(Arc::new(MemoryCursorStore::new())),
        };
        let coin = recorded_outputs().swap_remove(0);
        let mut decoys = Vec::new();
        while decoys.len() < count {
            let picked = maker.pick(&coin, AT_ONCE).await.expect("the pick runs");
            let picked = picked.expect("the chain has enough");
            assert_eq!(picked.len(), AT_ONCE + 1);
            decoys.extend(picked.into_iter().filter(|&position| position != 0));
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
        let honest: Vec<u64> = (1..=BLOCKS).collect();
        let mut raised = honest.clone();
        for count in raised.iter_mut().rev().take(9) {
            *count *= 1_000;
        }
        for (case, counts) in
            [("honest counts", honest), ("raised counts of locked blocks", raised)]
        {
            let mut ages: Vec<u64> = decoys_picked(counts, 3_000)
                .await
                .into_iter()
                .map(|position| newest.checked_sub(position).expect("no decoy is still locked"))
                .collect();
            ages.sort_unstable();
            let median = ages[ages.len() / 2];
            assert!(
                (BLOCKS_A_DAY * 9 / 10..=BLOCKS_A_DAY * 19 / 10).contains(&median),
                "with {case}, a median decoy is {median} blocks old"
            );
        }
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
        let decoys = decoys_picked(cumulative, 3_000).await;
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
