use std::fmt;

use crate::chain::ChainId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpkiPin {
    /// SHA-256 of the DER `SubjectPublicKeyInfo`, header included.
    pub sha256: [u8; 32],
}

/// The certificate verifier calls it synchronously, so answer from memory without blocking
/// I/O. Callers lowercase hosts, and `put` replaces any existing pin.
pub trait PinStore: Send + Sync + fmt::Debug {
    fn get(&self, chain: ChainId, host: &str, port: u16) -> Option<SpkiPin>;

    fn put(&self, chain: ChainId, host: &str, port: u16, pin: SpkiPin);
}
