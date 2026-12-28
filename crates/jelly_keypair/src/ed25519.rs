use std::fmt;

use ed25519_dalek::{Signer as _, SigningKey};
use jelly_core::{KeyError, KeyKind, KeyMaterial};
use zeroize::Zeroizing;

/// The public key is always recomputed from the seed, never taken from a caller, because two
/// signatures with a mismatched pair leak the private scalar.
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

    /// Reads the seed and public key side by side, as Solana's keypair files and `@ton/crypto`
    /// write them.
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
        KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(self.seed.to_vec()))
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        SigningKey::from_bytes(&self.seed).sign(message).to_bytes()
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
}
