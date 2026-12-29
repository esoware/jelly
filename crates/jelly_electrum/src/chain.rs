use std::iter;

use bitcoin::BlockHash;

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
}

impl ElectrumChain {
    pub(crate) fn proofs(self) -> impl Iterator<Item = Checkpoint> {
        iter::once(Checkpoint { height: 0, hash: self.genesis }).chain(self.checkpoint)
    }
}
