use std::fmt;

use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use jelly_core::{KeyError, KeyKind, KeyMaterial};
use zeroize::Zeroizing;

use crate::secp256k1::FAULT;

/// The public key is always recomputed from the seed, never taken from a caller, because
/// signing with a mismatched pair can leak the private scalar.
pub struct Ed25519Key {
    seed: Zeroizing<[u8; 32]>,
    public: [u8; 32],
}

impl Ed25519Key {
    pub fn from_seed_bytes(seed: &[u8; 32]) -> Self {
        let signing = SigningKey::from_bytes(seed);
        let public = signing.verifying_key().to_bytes();
        Self { seed: Zeroizing::new(*seed), public }
    }

    pub fn from_keypair_bytes(keypair: &[u8; 64]) -> Result<Self, KeyError> {
        let (seed, public) = keypair.split_first_chunk().expect("64 bytes hold a seed");
        let key = Self::from_seed_bytes(seed);
        if key.public == public { Ok(key) } else { Err(KeyError::InvalidSecretKey) }
    }

    pub fn with_secret_bytes<R>(&self, read: impl FnOnce(&[u8; 32]) -> R) -> R {
        read(&self.seed)
    }

    pub const fn public_bytes(&self) -> [u8; 32] {
        self.public
    }

    pub fn key_material(&self) -> KeyMaterial {
        ed25519_seed_material(&self.seed)
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let signature = SigningKey::from_bytes(&self.seed).sign(message);
        VerifyingKey::from_bytes(&self.public)
            .and_then(|public| public.verify_strict(message, &signature))
            .expect(FAULT);
        signature.to_bytes()
    }
}

impl TryFrom<&KeyMaterial> for Ed25519Key {
    type Error = KeyError;

    fn try_from(material: &KeyMaterial) -> Result<Self, KeyError> {
        if material.kind() != KeyKind::Ed25519Seed {
            return Err(KeyError::WrongKeyKind { got: material.kind() });
        }
        material.with_bytes(|bytes| {
            let seed = <&[u8; 32]>::try_from(bytes)
                .map_err(|_| KeyError::InvalidKeyLength { got: bytes.len() })?;
            Ok(Self::from_seed_bytes(seed))
        })
    }
}

impl fmt::Debug for Ed25519Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ed25519Key({}, <redacted>)", hex::encode(self.public))
    }
}

pub(crate) fn ed25519_seed_material(seed: &[u8; 32]) -> KeyMaterial {
    KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(seed.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From `MyTonWallet`'s `tonMnemonic.ts`.
    #[test]
    fn a_keypair_gives_its_seed_only_with_the_matching_public_half() {
        const SEED: &str = "e99b542a1216dc62d840855cdc0dd69b5bf86be836fe9426d7fae11f25bf0cf3";
        const PUBLIC: &str = "b6b02c67c0b8daeec37a26fa6e6d653e35aef662545524f8dfacd2989ffb3d7a";
        let mut keypair = [0u8; 64];
        hex::decode_to_slice(format!("{SEED}{PUBLIC}"), &mut keypair).unwrap();
        let key = Ed25519Key::from_keypair_bytes(&keypair).unwrap();
        assert_eq!(key.with_secret_bytes(|seed| hex::encode(seed)), SEED);
        assert_eq!(hex::encode(key.public_bytes()), PUBLIC);

        keypair[63] ^= 1;
        let refused = Ed25519Key::from_keypair_bytes(&keypair);
        assert!(matches!(refused, Err(KeyError::InvalidSecretKey)), "{refused:?}");
    }

    #[test]
    #[should_panic(expected = "only a memory or CPU fault")]
    fn a_signature_that_does_not_verify_is_never_returned() {
        let other = Ed25519Key::from_seed_bytes(&[2; 32]);
        let faulty = Ed25519Key { public: other.public, ..Ed25519Key::from_seed_bytes(&[1; 32]) };
        faulty.sign(b"a payment");
    }
}
