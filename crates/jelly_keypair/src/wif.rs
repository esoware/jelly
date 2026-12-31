use bitcoin::base58;
use jelly_core::KeyError;
use zeroize::Zeroizing;

use crate::secp256k1::Secp256k1Key;

const COMPRESSED_SUFFIX: u8 = 0x01;

#[derive(Debug)]
pub struct Wif {
    pub version: u8,
    pub key: Secp256k1Key,
    pub is_compressed: bool,
}

pub fn wif_encode(key: &[u8; 32], version: u8) -> Zeroizing<String> {
    encode(key, version, &[COMPRESSED_SUFFIX])
}

pub(crate) fn encode(key: &[u8; 32], version: u8, suffix: &[u8]) -> Zeroizing<String> {
    let mut payload = Zeroizing::new(Vec::with_capacity(34));
    payload.push(version);
    payload.extend_from_slice(key);
    payload.extend_from_slice(suffix);
    Zeroizing::new(base58::encode_check(&payload))
}

pub fn wif_version(input: &str) -> Option<u8> {
    let raw = decode_payload(input)?;
    split(&raw).map(|parts| parts.version)
}

pub fn wif_decode(input: &str) -> Result<Wif, KeyError> {
    let raw = decode_payload(input).ok_or(KeyError::UnknownFormat)?;
    let Parts { version, key, is_compressed } = split(&raw).ok_or(KeyError::UnknownFormat)?;
    Ok(Wif { version, key: Secp256k1Key::from_secret_bytes(key)?, is_compressed })
}

/// Base58 decoding is quadratic, so text longer than any WIF is refused first.
fn decode_payload(input: &str) -> Option<Zeroizing<Vec<u8>>> {
    let text = Some(input.trim()).filter(|text| text.len() <= 52)?;
    base58::decode_check(text).ok().map(Zeroizing::new)
}

struct Parts<'a> {
    version: u8,
    key: &'a [u8; 32],
    is_compressed: bool,
}

fn split(raw: &[u8]) -> Option<Parts<'_>> {
    let (&version, rest) = raw.split_first()?;
    let (key, suffix) = rest.split_first_chunk::<32>()?;
    match suffix {
        [] => Some(Parts { version, key, is_compressed: false }),
        [COMPRESSED_SUFFIX] => Some(Parts { version, key, is_compressed: true }),
        _ => None,
    }
}
