use jelly_core::{KeyError, KeyKind, KeyMaterial};
use jelly_keypair::{Ed25519Key, HEX_KEY_FORMAT, decode_secret_hex};
use zeroize::Zeroizing;

const SEED_BYTES: usize = 32;
const KEYPAIR_BYTES: usize = 64;
const KEYPAIR_FORMAT: &str = "Solana keypair";

struct Decoded {
    format: &'static str,
    raw: Zeroizing<[u8; KEYPAIR_BYTES]>,
    count: usize,
}

impl Decoded {
    fn bytes(&self) -> &[u8] {
        &self.raw[..self.count]
    }

    const fn has_key_length(&self) -> bool {
        matches!(self.count, SEED_BYTES | KEYPAIR_BYTES)
    }
}

pub(crate) fn recognize(input: &str) -> Option<&'static str> {
    decode(input).ok().filter(Decoded::has_key_length).map(|decoded| decoded.format)
}

pub(crate) fn import(input: &str) -> Result<KeyMaterial, KeyError> {
    let decoded = decode(input)?;
    let seed = keypair_seed(decoded.bytes())?;
    Ok(KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(seed.to_vec())))
}

/// Phantom's export format.
pub(crate) fn export(key: &KeyMaterial) -> Result<Zeroizing<String>, KeyError> {
    let keypair = keypair_bytes(&Ed25519Key::try_from(key)?);
    Ok(Zeroizing::new(bs58::encode(keypair.as_slice()).into_string()))
}

/// A keypair file's `secret || public` layout.
fn keypair_bytes(key: &Ed25519Key) -> Zeroizing<[u8; KEYPAIR_BYTES]> {
    let mut keypair = Zeroizing::new([0u8; KEYPAIR_BYTES]);
    let (secret, public) = keypair.split_at_mut(SEED_BYTES);
    key.with_secret_bytes(|seed| secret.copy_from_slice(seed));
    public.copy_from_slice(&key.public_bytes());
    keypair
}

/// Tries hex before base58, because their alphabets overlap.
fn decode(input: &str) -> Result<Decoded, KeyError> {
    let trimmed = input.trim();
    if trimmed.starts_with('[') {
        return json(trimmed).ok_or(KeyError::UnknownFormat);
    }
    if let Some(seed) = decode_secret_hex(trimmed) {
        let mut raw = Zeroizing::new([0u8; KEYPAIR_BYTES]);
        raw[..SEED_BYTES].copy_from_slice(seed.as_slice());
        return Ok(Decoded { format: HEX_KEY_FORMAT, raw, count: SEED_BYTES });
    }
    let body = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed);
    if body.len() == KEYPAIR_BYTES * 2 && body.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let mut raw = Zeroizing::new([0u8; KEYPAIR_BYTES]);
        hex::decode_to_slice(body, raw.as_mut_slice()).map_err(|_| KeyError::UnknownFormat)?;
        return Ok(Decoded { format: KEYPAIR_FORMAT, raw, count: KEYPAIR_BYTES });
    }
    let mut raw = Zeroizing::new([0u8; KEYPAIR_BYTES]);
    let count =
        bs58::decode(trimmed).onto(raw.as_mut_slice()).map_err(|_| KeyError::UnknownFormat)?;
    // Every Solana address is 32 bytes of base58, so a seed spelled that way can't be told apart.
    if count == SEED_BYTES {
        return Err(KeyError::LooksLikeAddress);
    }
    Ok(Decoded { format: KEYPAIR_FORMAT, raw, count })
}

/// Parsed by hand, because `serde_json` would leave the key in a `Vec<u8>` that's never
/// wiped.
fn json(input: &str) -> Option<Decoded> {
    let inner = input.strip_prefix('[')?.strip_suffix(']')?;
    let mut raw = Zeroizing::new([0u8; KEYPAIR_BYTES]);
    let mut count = 0;
    for part in inner.split(',') {
        let number = part.trim();
        if number.is_empty() {
            continue;
        }
        *raw.get_mut(count)? = number.parse::<u8>().ok()?;
        count += 1;
    }
    Some(Decoded { format: "Solana keypair file", raw, count })
}

/// A mismatched public half is an oracle that leaks the private scalar across two
/// signatures, so it must match the secret.
fn keypair_seed(raw: &[u8]) -> Result<Zeroizing<[u8; SEED_BYTES]>, KeyError> {
    let (secret, public) = raw.split_first_chunk::<SEED_BYTES>().ok_or(KeyError::UnknownFormat)?;
    let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
    seed.copy_from_slice(secret);
    match public.len() {
        0 => Ok(seed),
        SEED_BYTES if Ed25519Key::from_seed_bytes(&seed).public_bytes() == public => Ok(seed),
        SEED_BYTES => Err(KeyError::InvalidSecretKey),
        _ => Err(KeyError::UnknownFormat),
    }
}

#[cfg(test)]
mod tests {
    use jelly_keypair::test_util::BIP84_WIF;

    use super::*;

    const SEED: [u8; SEED_BYTES] = [7; SEED_BYTES];

    fn keypair_json(bytes: &[u8]) -> String {
        format!("[{}]", bytes.iter().map(u8::to_string).collect::<Vec<_>>().join(","))
    }

    fn imported_seed(input: &str) -> Vec<u8> {
        import(input).expect("import").with_bytes(<[u8]>::to_vec)
    }

    #[test]
    fn a_keypair_file_with_spaces_and_a_trailing_comma_imports() {
        let keypair = keypair_bytes(&Ed25519Key::from_seed_bytes(&SEED));
        let spaced =
            format!("[ {} ,]", keypair.iter().map(u8::to_string).collect::<Vec<_>>().join(" , "));
        assert_eq!(imported_seed(&spaced), SEED);
    }

    #[test]
    fn a_keypair_file_with_too_many_bytes_is_refused() {
        for count in [65, 128, 4096] {
            let input = format!("[{}]", vec!["7"; count].join(","));
            assert!(matches!(import(&input), Err(KeyError::UnknownFormat)), "{count}");
            assert_eq!(recognize(&input), None, "{count}");
        }
    }

    #[test]
    fn a_keypair_with_the_wrong_public_half_is_rejected() {
        let mut bytes = keypair_bytes(&Ed25519Key::from_seed_bytes(&SEED));
        bytes[KEYPAIR_BYTES - 1] ^= 0xff;
        let json = keypair_json(bytes.as_slice());
        assert_eq!(recognize(&json), Some("Solana keypair file"), "the shape alone is named");
        assert!(matches!(import(&json), Err(KeyError::InvalidSecretKey)));
        let base58 = bs58::encode(bytes.as_slice()).into_string();
        assert!(matches!(import(&base58), Err(KeyError::InvalidSecretKey)));
    }

    #[test]
    fn text_in_no_solana_encoding_is_not_a_key() {
        for input in [
            "",
            "   ",
            "0x1234",
            "[1,2,3]",
            "[1,2,x]",
            "1,2,3]",
            "not base58 !!!",
            "hello world there",
            BIP84_WIF,
            r#"{"crypto":{}}"#,
        ] {
            assert_eq!(recognize(input), None, "{input:?}");
            assert!(matches!(import(input), Err(KeyError::UnknownFormat)), "{input:?}");
        }
    }
}
