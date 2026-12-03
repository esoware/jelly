use jelly_core::KeyError;
use secp256k1::PublicKey;
use sha3::{Digest as _, Keccak256};

/// Keccak-256 with the original padding, not SHA3-256.
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    Keccak256::digest(data).into()
}

pub fn keccak_address_bytes(pubkey: &[u8]) -> Result<[u8; 20], KeyError> {
    let digest = keccak256(&uncompressed_xy(pubkey)?);
    let mut tail = [0u8; 20];
    tail.copy_from_slice(&digest[12..]);
    Ok(tail)
}

fn uncompressed_xy(pubkey: &[u8]) -> Result<[u8; 64], KeyError> {
    match pubkey.len() {
        64 => Ok(pubkey.try_into().expect("the length is 64")),
        // Checked here because `PublicKey::from_slice` also accepts the hybrid `0x06` and
        // `0x07` encodings.
        65 if pubkey[0] == 0x04 => Ok(pubkey[1..].try_into().expect("64 bytes follow the prefix")),
        33 => {
            let [_, xy @ ..] = PublicKey::from_slice(pubkey)
                .map_err(|_| KeyError::InvalidPublicKey)?
                .serialize_uncompressed();
            Ok(xy)
        }
        _ => Err(KeyError::InvalidPublicKey),
    }
}
