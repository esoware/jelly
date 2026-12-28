//! Knows no chain. Errors carry positions and counts, never input fragments.

mod bip32;
mod descriptor;
mod ed25519;
#[cfg(test)]
mod fixtures;
mod generation;
mod keccak;
mod keystore;
mod monero_spend;
mod path;
mod secp256k1;
mod secret_hex;
mod seed;
mod slip10;
#[cfg(feature = "test-util")]
pub mod test_util;
mod web3_key;
mod wif;

pub use crate::ed25519::Ed25519Key;
pub use crate::generation::generate_key;
pub use crate::keccak::keccak256;
pub use crate::path::{
    Bip32Path, PathTemplate, account_prefix, child_index, parse_path, purpose_of, stored_path,
};
pub use crate::secp256k1::{Secp256k1Key, signing_context, verification_context};
pub use crate::secret_hex::{
    HEX_KEY_FORMAT, decode_keypair_hex, decode_secret_hex, encode_secret_hex, is_secret_hex,
};
pub use crate::seed::Seed;
pub use crate::web3_key::{export_web3_key, import_web3_key, recognize_web3_key};
pub use crate::wif::{Wif, wif_decode, wif_encode, wif_version};
