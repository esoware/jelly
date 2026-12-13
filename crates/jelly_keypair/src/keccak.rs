use sha3::{Digest as _, Keccak256};

/// Keccak-256 with the original padding, not SHA3-256.
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    Keccak256::digest(data).into()
}
