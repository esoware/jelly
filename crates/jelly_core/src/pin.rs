use std::fmt;

use crate::chain::ChainId;
use crate::error::CoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpkiPin {
    /// SHA-256 of the DER `SubjectPublicKeyInfo`, header included.
    pub sha256: [u8; 32],
    pub first_seen_unix_secs: i64,
}

impl fmt::Display for SpkiPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.sha256))
    }
}

/// The certificate verifier calls it synchronously, so answer from memory without blocking
/// I/O. Callers lowercase hosts, and `put` replaces any existing pin.
pub trait PinStore: Send + Sync + fmt::Debug {
    fn get(&self, chain: ChainId, host: &str, port: u16) -> Result<Option<SpkiPin>, CoreError>;

    fn put(&self, chain: ChainId, host: &str, port: u16, pin: SpkiPin) -> Result<(), CoreError>;
}
