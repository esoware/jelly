use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bitcoin::consensus::Encodable as _;
use bitcoin::hashes::{Hash as _, sha256d};
use jelly_core::KeyError;
use jelly_keypair::Secp256k1Key;

use crate::script::UtxoScript;

/// BIP-137, whose first byte names the address type along with the recovery id. Electrum writes the
/// P2PKH one for segwit addresses too, and reads both.
pub(crate) fn sign(
    magic: &str,
    key: &Secp256k1Key,
    script: UtxoScript,
    text: &str,
) -> Result<String, KeyError> {
    let header = match script {
        UtxoScript::P2pkh => 31,
        UtxoScript::P2shP2wpkh => 35,
        UtxoScript::P2wpkh => 39,
        // It takes BIP-322.
        UtxoScript::P2tr => return Err(KeyError::TaprootMessage),
    };
    let [signature @ .., recovery_id] = key.sign_prehash_recoverable(&digest(magic, text));
    let mut headed = vec![header + recovery_id];
    headed.extend(signature);
    Ok(BASE64.encode(headed))
}

fn digest(magic: &str, text: &str) -> [u8; 32] {
    let mut engine = sha256d::Hash::engine();
    for part in [magic, text] {
        part.to_owned().consensus_encode(&mut engine).expect("a hash takes every write");
    }
    sha256d::Hash::from_engine(engine).to_byte_array()
}
