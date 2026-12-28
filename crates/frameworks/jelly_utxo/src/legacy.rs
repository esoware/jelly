use bitcoin::hashes::Hash as _;
use bitcoin::{PubkeyHash, Script, ScriptBuf, ScriptHash, base58};
use jelly_core::{AddressError, ChainId};

/// The longest is a Bitcoin Cash script hash address over a 32-byte hash.
const MAX_LEGACY_CHARS: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct Base58Versions {
    pub p2pkh: u8,
    pub p2sh: u8,
    /// Read but never written, so one script never has two spellings.
    pub superseded_p2sh: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Legacy {
    PubkeyHash(PubkeyHash),
    ScriptHash(ScriptHash),
}

impl Legacy {
    pub fn script_pubkey(self) -> ScriptBuf {
        match self {
            Self::PubkeyHash(hash) => ScriptBuf::new_p2pkh(&hash),
            Self::ScriptHash(hash) => ScriptBuf::new_p2sh(&hash),
        }
    }

    pub fn of(script_pubkey: &Script) -> Option<Self> {
        let bytes = script_pubkey.as_bytes();
        if script_pubkey.is_p2pkh() {
            let hash = bytes[3..23].try_into().expect("a P2PKH script holds a 20-byte hash");
            Some(Self::PubkeyHash(PubkeyHash::from_byte_array(hash)))
        } else if script_pubkey.is_p2sh() {
            let hash = bytes[2..22].try_into().expect("a P2SH script holds a 20-byte hash");
            Some(Self::ScriptHash(ScriptHash::from_byte_array(hash)))
        } else {
            None
        }
    }
}

impl Base58Versions {
    /// `payload` comes from [`decode_base58`].
    pub fn read(self, chain: ChainId, payload: &[u8]) -> Result<Legacy, AddressError> {
        let (version, hash) = payload.split_first().ok_or(AddressError::WrongLength { chain })?;
        let hash: [u8; 20] = hash.try_into().map_err(|_| AddressError::WrongLength { chain })?;
        if *version == self.p2pkh {
            Ok(Legacy::PubkeyHash(PubkeyHash::from_byte_array(hash)))
        } else if *version == self.p2sh || Some(*version) == self.superseded_p2sh {
            Ok(Legacy::ScriptHash(ScriptHash::from_byte_array(hash)))
        } else {
            Err(AddressError::WrongNetwork { chain })
        }
    }

    pub(crate) fn encode(self, legacy: Legacy) -> String {
        let (version, hash) = match legacy {
            Legacy::PubkeyHash(hash) => (self.p2pkh, hash.to_byte_array()),
            Legacy::ScriptHash(hash) => (self.p2sh, hash.to_byte_array()),
        };
        let mut payload = [version; 21];
        payload[1..].copy_from_slice(&hash);
        base58::encode_check(&payload)
    }
}

/// Judged by checksum, since about one P2SH address in twenty uses only characters
/// base32 also has.
pub(crate) fn is_legacy(text: &str) -> bool {
    text.len() <= MAX_LEGACY_CHARS && base58::decode_check(text).is_ok()
}

/// Checks the length first, since base58 decoding is quadratic.
pub fn decode_base58(chain: ChainId, value: &str) -> Result<Vec<u8>, AddressError> {
    if value.len() > MAX_LEGACY_CHARS {
        return Err(AddressError::WrongLength { chain });
    }
    base58::decode_check(value).map_err(|error| match error {
        // The decoder stops at the first invalid byte, so that byte's first occurrence
        // is its position.
        base58::Error::Decode(invalid) => {
            let byte = invalid.invalid_base58_character();
            let position = value.bytes().position(|candidate| candidate == byte);
            AddressError::Malformed { chain, position: position.unwrap_or_default() }
        }
        base58::Error::TooShort(_) => AddressError::WrongLength { chain },
        base58::Error::IncorrectChecksum(_) | _ => AddressError::Checksum { chain },
    })
}
