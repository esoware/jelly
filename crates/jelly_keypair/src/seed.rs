use std::fmt;

use jelly_core::{AccountKeyFormat, KeyError, KeyKind, KeyMaterial};
use secrecy::{ExposeSecret as _, SecretBox};

use crate::bip32::Bip32Node;
use crate::ed25519::Ed25519Key;
use crate::monero_spend::monero_spend_material;
use crate::path::Bip32Path;
use crate::secp256k1::Secp256k1Key;
use crate::slip10::Slip10Node;

/// Deliberately not `Clone`. Built on the heap so the seed never passes through the stack.
///
/// The session holds this, not the entropy and passphrase. Re-deriving per call would keep
/// both alive anyway and add a PBKDF2 pass to every address.
pub struct Seed(SecretBox<[u8; Self::LEN]>);

impl Seed {
    pub const LEN: usize = 64;

    pub fn from_boxed(bytes: Box<[u8; Self::LEN]>) -> Self {
        Self(SecretBox::new(bytes))
    }

    pub fn with_bytes<R>(&self, read: impl FnOnce(&[u8; Self::LEN]) -> R) -> R {
        read(self.0.expose_secret())
    }

    fn bip32_at(&self, path: &Bip32Path) -> Result<Bip32Node, KeyError> {
        self.with_bytes(|bytes| Bip32Node::from_seed_bytes(bytes))?.derive(path)
    }

    fn slip10_at(&self, path: &Bip32Path) -> Result<Slip10Node, KeyError> {
        self.with_bytes(|bytes| Slip10Node::from_seed_bytes(bytes)).derive(path)
    }

    pub fn xpub_at(&self, path: &Bip32Path) -> Result<String, KeyError> {
        Ok(self.bip32_at(path)?.to_xpub_string())
    }

    pub fn account_key_at(
        &self,
        path: &Bip32Path,
        format: AccountKeyFormat,
    ) -> Result<String, KeyError> {
        let account = self.bip32_at(path)?;
        Ok(match format {
            AccountKeyFormat::Xpub { version } => account.to_xpub_string_under(version),
            AccountKeyFormat::TaprootDescriptor => {
                let master = self.with_bytes(|bytes| Bip32Node::from_seed_bytes(bytes))?;
                let origin = format!("[{}/{path}]", master.fingerprint());
                let descriptor = format!("tr({origin}{}/<0;1>/*)", account.to_xpub_string());
                format!("{descriptor}#{}", descriptor_checksum(&descriptor))
            }
        })
    }

    pub fn secp256k1_at(&self, path: &Bip32Path) -> Result<Secp256k1Key, KeyError> {
        self.bip32_at(path)?.to_secp256k1_key()
    }

    pub fn ed25519_at(&self, path: &Bip32Path) -> Result<Ed25519Key, KeyError> {
        Ok(self.slip10_at(path)?.to_ed25519_key())
    }

    /// Accepts any path the curve can walk, so keys another wallet made on an unusual path
    /// can be restored.
    pub fn key_material_at(
        &self,
        kind: KeyKind,
        path: &Bip32Path,
    ) -> Result<KeyMaterial, KeyError> {
        match kind {
            KeyKind::Secp256k1 => Ok(self.secp256k1_at(path)?.key_material()),
            KeyKind::Ed25519Seed => Ok(self.ed25519_at(path)?.key_material()),
            KeyKind::MoneroSpend => Ok(self.slip10_at(path)?.with_key_bytes(monero_spend_material)),
        }
    }
}

impl fmt::Debug for Seed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Seed(<redacted>)")
    }
}

/// From BIP-380. Bitcoin Core refuses to import a descriptor without it.
fn descriptor_checksum(descriptor: &str) -> String {
    const INPUT: &str = "0123456789()[],'/*abcdefgh@:$%{}IJKLMNOPQRSTUVWXYZ&+-.;<=>?!^_|~ijklmnopqrstuvwxyzABCDEFGH`#\"\\ ";
    const OUTPUT: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    const GENERATORS: [usize; 5] =
        [0xf5_dee5_1989, 0xa9_fdca_3312, 0x1b_ab10_e32d, 0x37_06b1_677a, 0x64_4d62_6ffd];

    let positions: Vec<usize> = descriptor
        .chars()
        .map(|character| INPUT.find(character).expect("a descriptor holds only these characters"))
        .collect();
    let symbols = positions.chunks(3).flat_map(|chunk| {
        let group = chunk.iter().fold(0, |group, position| group * 3 + position / 32);
        chunk.iter().map(|position| position % 32).chain([group])
    });
    let state = symbols.chain([0; 8]).fold(1, |state, symbol| {
        GENERATORS
            .iter()
            .enumerate()
            .filter(|(bit, _)| (state >> (35 + bit)) & 1 == 1)
            .fold(((state & 0x7_ffff_ffff) << 5) ^ symbol, |next, (_, generator)| next ^ generator)
    }) ^ 1;
    (0..8).rev().map(|index| char::from(OUTPUT[(state >> (5 * index)) & 31])).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_is_the_one_bip_380_publishes() {
        assert_eq!(descriptor_checksum("raw(deadbeef)"), "89f8spxm");
    }
}
