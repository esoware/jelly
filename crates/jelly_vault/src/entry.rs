use std::fmt;

use jelly_core::{KeyKind, KeyMaterial, random_bytes, wire_enum};
use zeroize::Zeroizing;

use crate::error::VaultError;

/// Not secret, so it's safe in `SQLite`, a log, or IPC. The address table stores its
/// `Display` form.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntryId([u8; Self::LEN]);

impl EntryId {
    pub(crate) const LEN: usize = 16;

    pub(crate) fn generate() -> Result<Self, VaultError> {
        Ok(Self(*random_bytes::<{ Self::LEN }>()?))
    }

    pub(crate) const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    pub(crate) const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    pub fn parse(text: &str) -> Result<Self, VaultError> {
        let mut bytes = [0u8; Self::LEN];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| VaultError::InvalidEntryId)?;
        Ok(Self(bytes))
    }
}

impl fmt::Display for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EntryId({self})")
    }
}

wire_enum! {
    pub enum BlobKind {
        SeedEntropy => "seed_entropy",
        /// Present only under `PassphrasePolicy::Stored`.
        SeedPassphrase => "seed_passphrase",
        /// Checks that an unlock supplied the creation passphrase.
        PassphraseVerifier => "passphrase_verifier",
        PrivateKey => "private_key",
        /// Of an account that came with the wallet, in place of the one its seed derives.
        AccountKey => "account_key",
        MoneroScanState => "monero_scan_state",
    }
}

impl BlobKind {
    /// What a chain can find again without it. It changes with every block, so it has a file of
    /// its own.
    pub(crate) const fn is_state(self) -> bool {
        match self {
            Self::MoneroScanState => true,
            Self::SeedEntropy
            | Self::SeedPassphrase
            | Self::PassphraseVerifier
            | Self::PrivateKey
            | Self::AccountKey => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobContent {
    SeedEntropy,
    SeedPassphrase,
    PassphraseVerifier,
    PrivateKey(KeyKind),
    AccountKey(KeyKind),
    MoneroScanState,
}

impl BlobContent {
    const fn kind(self) -> BlobKind {
        match self {
            Self::SeedEntropy => BlobKind::SeedEntropy,
            Self::SeedPassphrase => BlobKind::SeedPassphrase,
            Self::PassphraseVerifier => BlobKind::PassphraseVerifier,
            Self::PrivateKey(_) => BlobKind::PrivateKey,
            Self::AccountKey(_) => BlobKind::AccountKey,
            Self::MoneroScanState => BlobKind::MoneroScanState,
        }
    }

    const fn key_kind(self) -> Option<KeyKind> {
        match self {
            Self::PrivateKey(kind) | Self::AccountKey(kind) => Some(kind),
            Self::SeedEntropy
            | Self::SeedPassphrase
            | Self::PassphraseVerifier
            | Self::MoneroScanState => None,
        }
    }

    pub(crate) const fn from_parts(kind: BlobKind, key_kind: Option<KeyKind>) -> Option<Self> {
        match (kind, key_kind) {
            (BlobKind::SeedEntropy, None) => Some(Self::SeedEntropy),
            (BlobKind::SeedPassphrase, None) => Some(Self::SeedPassphrase),
            (BlobKind::PassphraseVerifier, None) => Some(Self::PassphraseVerifier),
            (BlobKind::MoneroScanState, None) => Some(Self::MoneroScanState),
            (BlobKind::PrivateKey, Some(key_kind)) => Some(Self::PrivateKey(key_kind)),
            (BlobKind::AccountKey, Some(key_kind)) => Some(Self::AccountKey(key_kind)),
            (
                BlobKind::SeedEntropy
                | BlobKind::SeedPassphrase
                | BlobKind::PassphraseVerifier
                | BlobKind::MoneroScanState,
                Some(_),
            )
            | (BlobKind::PrivateKey | BlobKind::AccountKey, None) => None,
        }
    }
}

/// Deliberately not `Clone`. Only [`crate::UnlockedVault`] methods that return an owned blob
/// copy one.
#[derive(PartialEq, Eq)]
pub struct SecretBlob {
    content: BlobContent,
    bytes: Zeroizing<Vec<u8>>,
}

impl SecretBlob {
    pub const fn new(content: BlobContent, bytes: Zeroizing<Vec<u8>>) -> Self {
        Self { content, bytes }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub const fn content(&self) -> BlobContent {
        self.content
    }

    pub(crate) const fn kind(&self) -> BlobKind {
        self.content.kind()
    }

    pub(crate) const fn key_kind(&self) -> Option<KeyKind> {
        self.content.key_kind()
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    /// The bytes must not leave the closure in anything that doesn't zeroize.
    pub fn with_bytes<R>(&self, read: impl FnOnce(&[u8]) -> R) -> R {
        read(&self.bytes)
    }

    pub(crate) fn key_material(&self) -> Option<KeyMaterial> {
        let kind = self.key_kind()?;
        Some(KeyMaterial::new(kind, Zeroizing::new(self.bytes.to_vec())))
    }

    pub(crate) fn duplicate(&self) -> Self {
        Self { content: self.content, bytes: Zeroizing::new(self.bytes.to_vec()) }
    }
}

impl fmt::Debug for SecretBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretBlob({:?}, <redacted {} bytes>)", self.content, self.bytes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_differ_and_round_trip_through_their_hex_form() {
        let id = EntryId::generate().unwrap();
        assert_ne!(id, EntryId::generate().unwrap());
        assert_eq!(id.to_string().len(), EntryId::LEN * 2);
        assert_eq!(EntryId::parse(&id.to_string()).unwrap(), id);
    }

    #[test]
    fn malformed_ids_are_refused() {
        let short = "aa".repeat(EntryId::LEN - 1);
        let long = "aa".repeat(EntryId::LEN + 1);
        for text in ["", "zz", &short, &long] {
            assert!(matches!(EntryId::parse(text), Err(VaultError::InvalidEntryId)));
        }
        assert_eq!(VaultError::InvalidEntryId.to_string(), "a vault entry id is 32 hex characters");
    }

    #[test]
    fn content_and_parts_are_inverses_and_mismatched_parts_are_refused() {
        let all = [
            BlobContent::SeedEntropy,
            BlobContent::SeedPassphrase,
            BlobContent::PassphraseVerifier,
            BlobContent::MoneroScanState,
        ]
        .into_iter()
        .chain(KeyKind::ALL.map(BlobContent::PrivateKey))
        .chain(KeyKind::ALL.map(BlobContent::AccountKey));
        for content in all {
            assert_eq!(BlobContent::from_parts(content.kind(), content.key_kind()), Some(content));
        }
        assert_eq!(BlobContent::from_parts(BlobKind::PrivateKey, None), None);
        assert_eq!(BlobContent::from_parts(BlobKind::AccountKey, None), None);
        assert_eq!(BlobContent::from_parts(BlobKind::SeedEntropy, Some(KeyKind::Secp256k1)), None);
    }

    #[test]
    fn a_duplicate_holds_the_same_secret_and_debug_redacts_it() {
        let blob = SecretBlob::new(BlobContent::MoneroScanState, Zeroizing::new(vec![0xab; 40]));
        let copy = blob.duplicate();
        assert_eq!(copy.content(), blob.content());
        copy.with_bytes(|bytes| assert_eq!(bytes, &[0xab; 40]));
        let rendered = format!("{blob:?}");
        assert!(!rendered.contains("abab"), "{rendered}");
        assert!(rendered.contains("<redacted 40 bytes>"), "{rendered}");
    }
}
