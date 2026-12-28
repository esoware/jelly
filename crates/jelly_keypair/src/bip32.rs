use std::fmt;

use bitcoin::bip32::{Fingerprint, Xpriv, Xpub};
use bitcoin::{NetworkKind, base58};
use jelly_core::KeyError;
use zeroize::Zeroizing;

use crate::path::Bip32Path;
use crate::secp256k1::{Secp256k1Key, signing_context};

/// [`Bip32Node::derive`] walks one step at a time so each intermediate node is erased
/// once its child exists.
pub(crate) struct Bip32Node {
    inner: Xpriv,
}

impl Bip32Node {
    pub(crate) fn from_seed_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let inner =
            Xpriv::new_master(NetworkKind::Main, bytes).map_err(|_| KeyError::Derivation)?;
        Ok(Self { inner })
    }

    pub(crate) fn derive(self, path: &Bip32Path) -> Result<Self, KeyError> {
        let context = signing_context();
        let mut node = self;
        for child in path {
            let next = node.inner.derive_priv(context, child).map_err(|_| KeyError::Derivation)?;
            node = Self { inner: next };
        }
        Ok(node)
    }

    pub(crate) fn to_secp256k1_key(&self) -> Result<Secp256k1Key, KeyError> {
        let secret = Zeroizing::new(self.inner.private_key.secret_bytes());
        Secp256k1Key::from_secret_bytes(&secret)
    }

    /// An xpub plus any non-hardened child private key recovers the parent xprv, which is
    /// why account levels and above are hardened.
    pub(crate) fn to_xpub_string(&self) -> String {
        Xpub::from_priv(signing_context(), &self.inner).to_string()
    }

    pub(crate) fn to_xpub_string_under(&self, version: [u8; 4]) -> String {
        let mut encoded = Xpub::from_priv(signing_context(), &self.inner).encode();
        encoded[..4].copy_from_slice(&version);
        base58::encode_check(&encoded)
    }

    pub(crate) fn fingerprint(&self) -> Fingerprint {
        self.inner.fingerprint(signing_context())
    }

    #[cfg(test)]
    fn to_xprv_string(&self) -> Zeroizing<String> {
        Zeroizing::new(self.inner.to_string())
    }

    #[cfg(test)]
    fn chain_code(&self) -> [u8; 32] {
        self.inner.chain_code.to_bytes()
    }
}

impl fmt::Debug for Bip32Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bip32Node(depth={}, <redacted>)", self.inner.depth)
    }
}

impl Drop for Bip32Node {
    fn drop(&mut self) {
        self.inner.private_key.non_secure_erase();
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::path;

    /// Vectors 1 to 4, verbatim from bip-0032.mediawiki.
    const BIP32_JSON: &str = include_str!("../tests/vectors/bip32.json");

    const VECTOR_1_SEED: &str = "000102030405060708090a0b0c0d0e0f";

    #[derive(Deserialize)]
    struct Bip32Vector {
        seed: String,
        chains: Vec<Bip32Step>,
    }

    #[derive(Deserialize)]
    struct Bip32Step {
        path: String,
        xpub: String,
        xprv: String,
    }

    fn master(seed_hex: &str) -> Bip32Node {
        let seed = hex::decode(seed_hex).expect("the vector seed is hex");
        Bip32Node::from_seed_bytes(&seed).expect("master node")
    }

    #[test]
    fn derivation_matches_the_published_bip32_vectors() {
        let vectors: Vec<Bip32Vector> =
            serde_json::from_str(BIP32_JSON).expect("the vector file parses");
        assert_eq!(vectors.len(), 4, "vectors 1 to 4 present");
        for vector in &vectors {
            for step in &vector.chains {
                let node = master(&vector.seed).derive(&path(&step.path)).expect("derive");
                assert_eq!(node.to_xprv_string().as_str(), step.xprv, "xprv at {}", step.path);
                assert_eq!(node.to_xpub_string(), step.xpub, "xpub at {}", step.path);
            }
        }
    }

    #[test]
    fn a_bip32_node_redacts_its_debug() {
        let node = master(VECTOR_1_SEED);
        let debug = format!("{node:?}");
        assert!(debug.contains("redacted"));
        assert!(!debug.contains(node.to_xprv_string().as_str()));
        assert!(!debug.contains(&hex::encode(node.chain_code())));
    }
}
