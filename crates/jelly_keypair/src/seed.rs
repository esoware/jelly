use std::fmt;

use jelly_core::{AccountKeyFormat, KeyError, KeyKind, KeyMaterial};
use secrecy::{ExposeSecret as _, SecretBox};

use crate::bip32::Bip32Node;
use crate::descriptor::with_checksum;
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
                let fingerprint = master.fingerprint();
                let xpub = account.to_xpub_string();
                with_checksum(&format!("tr([{fingerprint}/{path}]{xpub}/<0;1>/*)"))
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
