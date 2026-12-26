use bitcoin::bech32::Fe32;
use bitcoin::hashes::Hash as _;
use bitcoin::opcodes::all::{OP_EQUAL, OP_HASH256};
use bitcoin::{PubkeyHash, Script, ScriptBuf, ScriptHash, base58};
use jelly_core::{Address, AddressCodec, AddressError, ChainId, ScriptKind};
use jelly_utxo::{Base58Versions, Legacy, is_legacy};

use crate::bitcoin_cash::SPEC;
use crate::cashaddr::{self, CashAddr};

const CHAIN: ChainId = SPEC.chain;

const PREFIX: &str = SPEC.uri_scheme;

const LEGACY: Base58Versions = Base58Versions { p2pkh: 0x00, p2sh: 0x05, superseded_p2sh: None };

/// A token-aware type pays the same script as its plain twin. It only tells a token
/// wallet that the recipient accepts `CashTokens`.
const P2PKH: u8 = 0;
const P2SH: u8 = 1;
const TOKEN_AWARE_P2PKH: u8 = 2;
const TOKEN_AWARE_P2SH: u8 = 3;

#[derive(Debug)]
pub(crate) struct CashAddrCodec;

impl AddressCodec for CashAddrCodec {
    fn chain(&self) -> ChainId {
        CHAIN
    }

    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        Ok(Address::assume_canonical(CHAIN, parse(value)?.canonical))
    }

    fn script_pubkey(&self, value: &str) -> Result<Vec<u8>, AddressError> {
        Ok(parse(value)?.script.into_bytes())
    }

    fn script_kind(&self, value: &str) -> Option<ScriptKind> {
        parse(value).ok()?.kind
    }

    fn address_of(&self, script_pubkey: &[u8]) -> Option<String> {
        let address = match Legacy::of(Script::from_bytes(script_pubkey)) {
            Some(Legacy::PubkeyHash(hash)) => CashAddr::new(PREFIX, P2PKH, hash.as_byte_array()),
            Some(Legacy::ScriptHash(hash)) => CashAddr::new(PREFIX, P2SH, hash.as_byte_array()),
            None => CashAddr::new(PREFIX, P2SH, &p2sh32_hash(script_pubkey)?),
        };
        Some(address?.encode())
    }
}

struct Parsed {
    canonical: String,
    script: ScriptBuf,
    kind: Option<ScriptKind>,
}

fn parse(value: &str) -> Result<Parsed, AddressError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    if !is_legacy(trimmed) && (trimmed.contains(':') || is_bare_cashaddr(trimmed)) {
        parse_cashaddr(trimmed)
    } else {
        parse_legacy(trimmed)
    }
}

/// The first character encodes the reserved bit and the type, so the four known types start
/// with `q`, `p`, `z`, or `r`, and `3`, which starts a legacy script hash, sets the reserved bit.
fn is_bare_cashaddr(text: &str) -> bool {
    match text.chars().next().map(|first| first.to_ascii_lowercase()) {
        Some('q' | 'p' | 'z' | 'r') => true,
        Some('3') | None => false,
        Some(_) => text.chars().all(|character| Fe32::from_char(character).is_ok()),
    }
}

fn parse_cashaddr(value: &str) -> Result<Parsed, AddressError> {
    let decoded = CashAddr::decode(value, PREFIX).map_err(|error| match error {
        cashaddr::Error::InvalidCharacter { position }
        | cashaddr::Error::MixedCase { position } => {
            AddressError::Malformed { chain: CHAIN, position }
        }
        cashaddr::Error::Checksum => AddressError::Checksum { chain: CHAIN },
        cashaddr::Error::Length => AddressError::WrongLength { chain: CHAIN },
        cashaddr::Error::ReservedBit => AddressError::Invalid { chain: CHAIN },
    })?;
    if decoded.prefix != PREFIX {
        return Err(AddressError::WrongNetwork { chain: CHAIN });
    }
    let hash = decoded.hash.as_slice();
    let (script, kind) = match decoded.address_type() {
        P2PKH | TOKEN_AWARE_P2PKH => {
            let pubkey_hash = PubkeyHash::from_slice(hash)
                .map_err(|_| AddressError::WrongLength { chain: CHAIN })?;
            (ScriptBuf::new_p2pkh(&pubkey_hash), Some(ScriptKind::P2pkh))
        }
        P2SH | TOKEN_AWARE_P2SH => {
            let script = if let Ok(long_hash) = <[u8; 32]>::try_from(hash) {
                p2sh32_script(long_hash)
            } else {
                let script_hash = ScriptHash::from_slice(hash)
                    .map_err(|_| AddressError::WrongLength { chain: CHAIN })?;
                ScriptBuf::new_p2sh(&script_hash)
            };
            (script, None)
        }
        _ => return Err(AddressError::Invalid { chain: CHAIN }),
    };
    Ok(Parsed { canonical: decoded.encode(), script, kind })
}

fn parse_legacy(value: &str) -> Result<Parsed, AddressError> {
    if let Some(hash) = legacy_p2sh32_hash(value) {
        return Ok(Parsed { canonical: value.to_owned(), script: p2sh32_script(hash), kind: None });
    }
    let legacy = LEGACY.decode(CHAIN, value)?;
    let kind = match legacy {
        Legacy::PubkeyHash(_) => Some(ScriptKind::P2pkh),
        Legacy::ScriptHash(_) => None,
    };
    Ok(Parsed { canonical: value.to_owned(), script: legacy.script_pubkey(), kind })
}

/// Bitcoin Cash Node's `DecodeLegacyAddr` takes 32 bytes under the script hash version too.
fn legacy_p2sh32_hash(value: &str) -> Option<[u8; 32]> {
    let decoded = base58::decode_check(value).ok()?;
    let (&version, hash) = decoded.split_first()?;
    if version != LEGACY.p2sh {
        return None;
    }
    hash.try_into().ok()
}

/// P2SH32, which Bitcoin Cash added in May 2023.
fn p2sh32_script(hash: [u8; 32]) -> ScriptBuf {
    ScriptBuf::builder()
        .push_opcode(OP_HASH256)
        .push_slice(hash)
        .push_opcode(OP_EQUAL)
        .into_script()
}

fn p2sh32_hash(script_pubkey: &[u8]) -> Option<[u8; 32]> {
    let [op_hash, push, hash @ .., op_equal] = script_pubkey else {
        return None;
    };
    if *op_hash != OP_HASH256.to_u8() || *push != 32 || *op_equal != OP_EQUAL.to_u8() {
        return None;
    }
    hash.try_into().ok()
}
