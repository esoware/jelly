use std::fmt;

use bitcoin::bip32::ChildNumber;
use hmac::{Hmac, KeyInit as _, Mac as _};
use jelly_core::KeyError;
use sha2::Sha512;
use zeroize::Zeroizing;

use crate::ed25519::Ed25519Key;
use crate::path::Bip32Path;

const ED25519_CURVE: &[u8] = b"ed25519 seed";

type HmacSha512 = Hmac<Sha512>;

/// SLIP-10 defines only hardened ed25519 children. A normal component is an error, not
/// silently hardened, because wallets disagree on its meaning and a wrong guess restores
/// the wrong addresses.
pub(crate) struct Slip10Node {
    key: Zeroizing<[u8; 32]>,
    chain_code: Zeroizing<[u8; 32]>,
}

impl Slip10Node {
    /// Every `IL` is a valid ed25519 seed, so unlike BIP-32 there's no retry loop.
    pub(crate) fn from_seed_bytes(seed: &[u8]) -> Self {
        let mut mac =
            HmacSha512::new_from_slice(ED25519_CURVE).expect("HMAC takes a key of any length");
        mac.update(seed);
        Self::split(&Zeroizing::new(mac.finalize().into_bytes().into()))
    }

    fn split(raw: &Zeroizing<[u8; 64]>) -> Self {
        let (key_half, chain_code_half) = raw.split_at(32);
        let mut key = Zeroizing::new([0u8; 32]);
        let mut chain_code = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(key_half);
        chain_code.copy_from_slice(chain_code_half);
        Self { key, chain_code }
    }

    fn child(&self, child: ChildNumber) -> Self {
        let mut mac = HmacSha512::new_from_slice(self.chain_code.as_ref())
            .expect("HMAC takes a key of any length");
        mac.update(&[0u8]);
        mac.update(self.key.as_ref());
        mac.update(&u32::from(child).to_be_bytes());
        Self::split(&Zeroizing::new(mac.finalize().into_bytes().into()))
    }

    pub(crate) fn derive(self, path: &Bip32Path) -> Result<Self, KeyError> {
        let mut node = self;
        for (component, child) in path.into_iter().enumerate() {
            if !child.is_hardened() {
                return Err(KeyError::PathNotHardened { component });
            }
            node = node.child(*child);
        }
        Ok(node)
    }

    /// Not a scalar, so don't clamp or reduce it here.
    pub(crate) fn with_key_bytes<R>(&self, read: impl FnOnce(&[u8; 32]) -> R) -> R {
        read(&self.key)
    }

    pub(crate) fn to_ed25519_key(&self) -> Ed25519Key {
        Ed25519Key::from_seed_bytes(&self.key)
    }
}

impl fmt::Debug for Slip10Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Slip10Node(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::path;

    /// Verbatim from slip-0010.md.
    const SLIP10_JSON: &str = include_str!("../tests/vectors/slip10_ed25519.json");

    const VECTOR_1_SEED: &str = "000102030405060708090a0b0c0d0e0f";

    #[derive(Deserialize)]
    struct Slip10Vector {
        seed: String,
        chains: Vec<Slip10Step>,
    }

    #[derive(Deserialize)]
    struct Slip10Step {
        path: String,
        chain_code: String,
        private: String,
        public: String,
    }

    fn master(seed_hex: &str) -> Slip10Node {
        let seed = hex::decode(seed_hex).expect("the vector seed is hex");
        Slip10Node::from_seed_bytes(&seed)
    }

    #[test]
    fn derivation_matches_the_published_slip10_ed25519_vectors() {
        let vectors: Vec<Slip10Vector> =
            serde_json::from_str(SLIP10_JSON).expect("the vector file parses");
        assert_eq!(vectors.len(), 2);
        for vector in &vectors {
            for step in &vector.chains {
                let node = master(&vector.seed).derive(&path(&step.path)).expect("derive");
                assert_eq!(
                    node.with_key_bytes(|key| hex::encode(key)),
                    step.private,
                    "key at {}",
                    step.path
                );
                assert_eq!(
                    hex::encode(node.chain_code.as_slice()),
                    step.chain_code,
                    "chain code at {}",
                    step.path
                );
                // SLIP-10 prefixes an ed25519 public key with 0x00.
                assert_eq!(
                    format!("00{}", hex::encode(node.to_ed25519_key().public_bytes())),
                    step.public,
                    "public key at {}",
                    step.path
                );
            }
        }
    }

    #[test]
    fn a_normal_component_is_refused_at_its_position() {
        assert!(matches!(
            master(VECTOR_1_SEED).derive(&path("m/0'/1")),
            Err(KeyError::PathNotHardened { component: 1 })
        ));
    }

    #[test]
    fn a_slip10_node_redacts_its_debug() {
        let node = master(VECTOR_1_SEED);
        let debug = format!("{node:?}");
        assert!(debug.contains("redacted"));
        node.with_key_bytes(|key| assert!(!debug.contains(&hex::encode(key))));
        assert!(!debug.contains(&hex::encode(node.chain_code.as_slice())));
    }
}
