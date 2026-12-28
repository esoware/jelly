use std::iter;

use bitcoin::hashes::sha256d;
use bitcoin::{BlockHash, CompactTarget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    pub height: u32,
    pub hash: BlockHash,
}

/// Every coin's Electrum servers share one protocol and one set of ports, so only the
/// blocks a server serves identify its chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElectrumChain {
    pub genesis: BlockHash,
    /// A block past the fork from a chain with the same genesis, as Bitcoin Cash has from
    /// Bitcoin.
    pub checkpoint: Option<Checkpoint>,
    /// Headers may carry the parent chain's proof of work after the 80 bytes, as
    /// Dogecoin's do. Nothing checks that proof.
    pub is_merge_mined: bool,
    /// Without it, a block is whatever a server says it is.
    pub block_proof: Option<BlockProof>,
}

/// What a block has to show before a transaction in it counts as mined. A server writes the header
/// too, so a merkle branch alone proves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockProof {
    /// The last block under `root`.
    pub height: u32,
    /// Over the hashes of all blocks up to `height`, as the protocol's `cp_height` asks for.
    pub root: sha256d::Hash,
    /// The least work of any block after `height`.
    pub max_target: CompactTarget,
    /// False where the consensus rules make every transaction longer than an inner node.
    pub has_short_txs: bool,
}

/// Whether a server that can't prove an old block is believed. romanz/electrs can't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldBlocks {
    Proven,
    /// For a server the user chose. Any other could just say that it can't.
    Trusted,
}

impl ElectrumChain {
    pub(crate) fn proofs(self) -> impl Iterator<Item = Checkpoint> {
        iter::once(Checkpoint { height: 0, hash: self.genesis }).chain(self.checkpoint)
    }
}
