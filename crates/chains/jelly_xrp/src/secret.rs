//! How XRP wallets write a secret, other than as bare hex.

use bitcoin::secp256k1::{Scalar, SecretKey};
use bs58::Alphabet;
use jelly_core::KeyError;
use jelly_keypair::{Secp256k1Key, decode_secret_hex, is_secret_hex};
use sha2::{Digest as _, Sha512};
use zeroize::Zeroizing;

use crate::config::CHAIN;

const SECRET_NUMBERS: usize = 8;
const DIGITS_PER_NUMBER: usize = 6;
const ED25519: KeyError = KeyError::Ed25519Unsupported { chain: CHAIN };

#[derive(Debug, Clone, Copy)]
pub(crate) enum Format {
    FamilySeed,
    /// Xaman's.
    SecretNumbers,
    /// `ripple-keypairs`', 33 bytes long.
    PrefixedHex,
    Ed25519Hex,
}

impl Format {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::FamilySeed => "XRP family seed",
            Self::SecretNumbers => "set of XRP secret numbers",
            Self::PrefixedHex => "XRP private key",
            Self::Ed25519Hex => "XRP Ed25519 private key",
        }
    }

    pub(crate) fn of(input: &str) -> Option<Self> {
        let input = input.trim();
        if let Some((prefix, secret)) = input.split_at_checked(2)
            && secret.len() == 64
            && is_secret_hex(secret)
        {
            return match prefix {
                "00" => Some(Self::PrefixedHex),
                "ED" | "ed" => Some(Self::Ed25519Hex),
                _ => None,
            };
        }
        let is_seed = input.starts_with('s')
            && (27..=31).contains(&input.len())
            && bs58::decode(input).with_alphabet(Alphabet::RIPPLE).into_vec().is_ok();
        let digits = input.bytes().filter(u8::is_ascii_digit).count();
        let has_numbers = digits == SECRET_NUMBERS * DIGITS_PER_NUMBER
            && input
                .chars()
                .all(|symbol| symbol.is_ascii_digit() || symbol.is_whitespace() || symbol == '-');
        if is_seed { Some(Self::FamilySeed) } else { has_numbers.then_some(Self::SecretNumbers) }
    }
}

/// A plain seed and secret numbers don't say which curve their account uses. This opens the
/// secp256k1 one, which the XRP Ledger's own servers derive.
pub(crate) fn decode(input: &str) -> Result<Secp256k1Key, KeyError> {
    let input = input.trim();
    match Format::of(input).ok_or(KeyError::UnknownFormat)? {
        Format::FamilySeed => {
            let bytes = bs58::decode(input)
                .with_alphabet(Alphabet::RIPPLE)
                .with_check(None)
                .into_vec()
                .map(Zeroizing::new)
                .map_err(|_| KeyError::SecretChecksum)?;
            match bytes.as_slice() {
                [0x21, seed @ ..] if seed.len() == 16 => account_key(seed),
                [0x01, 0xe1, 0x4b, seed @ ..] if seed.len() == 16 => Err(ED25519),
                _ => Err(KeyError::UnknownFormat),
            }
        }
        Format::SecretNumbers => account_key(entropy_of(input)?.as_slice()),
        Format::PrefixedHex => {
            let secret = decode_secret_hex(&input[2..]).ok_or(KeyError::UnknownFormat)?;
            Secp256k1Key::from_secret_bytes(&secret)
        }
        Format::Ed25519Hex => Err(ED25519),
    }
}

/// Each number is two bytes in five digits, and a check digit that depends on its place.
fn entropy_of(numbers: &str) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    let digits: Zeroizing<Vec<u8>> = Zeroizing::new(
        numbers.bytes().filter(u8::is_ascii_digit).map(|digit| digit - b'0').collect(),
    );
    let mut entropy = Zeroizing::new(Vec::with_capacity(SECRET_NUMBERS * 2));
    for (group, weight) in digits.chunks(DIGITS_PER_NUMBER).zip((1u32..).step_by(2)) {
        let (check, group) = group.split_last().ok_or(KeyError::SecretChecksum)?;
        let number = group.iter().fold(0, |number, digit| number * 10 + u32::from(*digit));
        let bytes = u16::try_from(number).map_err(|_| KeyError::SecretChecksum)?.to_be_bytes();
        if number * weight % 9 != u32::from(*check) {
            return Err(KeyError::SecretChecksum);
        }
        entropy.extend_from_slice(&bytes);
    }
    Ok(entropy)
}

/// The first account of a seed, from `ripple-keypairs`' `derivePrivateKey`: the root key plus one
/// derived from its public key.
fn account_key(seed: &[u8]) -> Result<Secp256k1Key, KeyError> {
    const FIRST_ACCOUNT: [u8; 4] = [0; 4];
    let root = first_key(&[seed])?;
    let account = first_key(&[&root.public_compressed(), &FIRST_ACCOUNT])?;
    let mut sum = root
        .with_secret_bytes(|root| SecretKey::from_slice(root))
        .map_err(|_| KeyError::Derivation)?;
    let tweak = account
        .with_secret_bytes(|account| Scalar::from_be_bytes(*account))
        .map_err(|_| KeyError::Derivation)?;
    sum = sum.add_tweak(&tweak).map_err(|_| KeyError::Derivation)?;
    let secret = Zeroizing::new(sum.secret_bytes());
    sum.non_secure_erase();
    Secp256k1Key::from_secret_bytes(&secret)
}

/// Counts up until half a SHA-512 is a key of the curve, which the first nearly always is.
fn first_key(parts: &[&[u8]]) -> Result<Secp256k1Key, KeyError> {
    (0u32..=u32::MAX)
        .find_map(|count| {
            let mut hasher = Sha512::new();
            for part in parts {
                hasher.update(part);
            }
            let digest: Zeroizing<[u8; 64]> =
                Zeroizing::new(hasher.chain_update(count.to_be_bytes()).finalize().into());
            let half = digest.first_chunk().expect("a SHA-512 digest is 64 bytes");
            Secp256k1Key::from_secret_bytes(half).ok()
        })
        .ok_or(KeyError::Derivation)
}
