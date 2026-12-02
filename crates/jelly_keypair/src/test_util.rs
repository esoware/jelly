use jelly_core::{KeyKind, KeyMaterial};
use zeroize::Zeroizing;

use crate::path::parse_path;
use crate::seed::Seed;
use crate::wif;

pub const TEST_PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// BIP-84 publishes the WIF for `m/84'/0'/0'/0/0` of the all-abandon phrase.
pub const BIP84_WIF: &str = "KyZpNDKnfs94vbrwhJneDi77V6jF64PWPF8x5cdJb8ifgg2DUc9d";

/// The BIP-39 seed of the all-abandon phrase with no passphrase, the wallet BIP-84 and
/// BIP-86 publish keys and addresses for.
const TEST_SEED: [u8; Seed::LEN] = [
    0x5e, 0xb0, 0x0b, 0xbd, 0xdc, 0xf0, 0x69, 0x08, 0x48, 0x89, 0xa8, 0xab, 0x91, 0x55, 0x56, 0x81,
    0x65, 0xf5, 0xc4, 0x53, 0xcc, 0xb8, 0x5e, 0x70, 0x81, 0x1a, 0xae, 0xd6, 0xf6, 0xda, 0x5f, 0xc1,
    0x9a, 0x5a, 0xc4, 0x0b, 0x38, 0x9c, 0xd3, 0x70, 0xd0, 0x86, 0x20, 0x6d, 0xec, 0x8a, 0xa6, 0xc4,
    0x3d, 0xae, 0xa6, 0x69, 0x0f, 0x20, 0xad, 0x3d, 0x8d, 0x48, 0xb2, 0xd2, 0xce, 0x9e, 0x38, 0xe4,
];

/// The seed of the all-abandon phrase with no passphrase.
pub fn test_seed() -> Seed {
    Seed::from_boxed(Box::new(TEST_SEED))
}

/// The secp256k1 key of the all-abandon phrase at `path`.
pub fn key_at(path: &str) -> KeyMaterial {
    let path = parse_path(path).expect("a test path parses");
    test_seed().key_material_at(KeyKind::Secp256k1, &path).expect("a test key derives")
}

/// Base58check over `version || key` without the compression suffix, which a wallet
/// writes for a key whose funds sit at its uncompressed public key's address.
pub fn uncompressed_wif(key: &[u8; 32], version: u8) -> Zeroizing<String> {
    wif::encode(key, version, &[])
}
