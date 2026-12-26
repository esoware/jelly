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

/// Covers every block since `RingCT` began, tens of megabytes on mainnet, so it's cached for a
/// window.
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
    use super::*;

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
