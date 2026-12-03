use jelly_core::{ChainId, ImportedKey, KeyError, KeyKind, KeyMaterial, SecretText};
use zeroize::Zeroizing;

use crate::keystore::{decrypt_keystore_v3, is_keystore_v3};
use crate::secp256k1::Secp256k1Key;
use crate::secret_hex::{HEX_KEY_FORMAT, decode_secret_hex, encode_secret_hex, is_secret_hex};

const KEYSTORE_FORMAT: &str = "keystore file";

pub fn recognize_web3_key(input: &str) -> Option<&'static str> {
    if is_keystore_v3(input) {
        return Some(KEYSTORE_FORMAT);
    }
    is_secret_hex(input).then_some(HEX_KEY_FORMAT)
}

pub fn import_web3_key(
    input: &str,
    password: Option<&SecretText>,
) -> Result<ImportedKey, KeyError> {
    let trimmed = input.trim();
    let key = if is_keystore_v3(trimmed) {
        decrypt_keystore_v3(trimmed, password.ok_or(KeyError::PasswordRequired)?)?
    } else {
        let secret = decode_secret_hex(trimmed).ok_or(KeyError::UnknownFormat)?;
        Secp256k1Key::from_secret_bytes(&secret)?
    };
    Ok(ImportedKey { material: key.key_material(), named_script: None })
}

/// Lowercase hex without `0x`, which every Ethereum-family wallet imports.
pub fn export_web3_key(key: &KeyMaterial, chain: ChainId) -> Result<Zeroizing<String>, KeyError> {
    if key.kind() != KeyKind::Secp256k1 {
        return Err(KeyError::WrongKeyKind { chain });
    }
    Ok(Secp256k1Key::from_key_material(key)?.with_secret_bytes(encode_secret_hex))
}
