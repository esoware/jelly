use std::fmt;

use crate::chain::ChainId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpkiPin {
    /// SHA-256 of the DER `SubjectPublicKeyInfo`, header included.
    pub sha256: [u8; 32],
}

impl SpkiPin {
    pub fn parse(text: &str) -> Option<Self> {
        let mut sha256 = [0u8; 32];
        hex::decode_to_slice(text, &mut sha256).ok()?;
        Some(Self { sha256 })
    }
}

impl fmt::Display for SpkiPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.sha256))
    }
}

/// The certificate verifier calls it synchronously, so answer from memory without blocking
/// I/O. Callers lowercase hosts, and `put` replaces any existing pin.
pub trait PinStore: Send + Sync + fmt::Debug {
    fn get(&self, chain: ChainId, host: &str, port: u16) -> Option<SpkiPin>;

    fn put(&self, chain: ChainId, host: &str, port: u16, pin: SpkiPin);
}
