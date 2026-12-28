use bs58::decode::Error as Base58Error;
use jelly_core::{Address, AddressError, Amount, payment_uri};
use solana_pubkey::Pubkey;
use url::form_urlencoded;

use crate::config::CHAIN;
use crate::entry::SPEC;
use crate::error::SolanaError;

/// What thirty-two bytes take in Base58 at most.
const MAX_ADDRESS_CHARS: usize = 44;

pub(crate) fn validate(value: &str) -> Result<Address, AddressError> {
    address_bytes(value)?;
    Ok(Address::assume_canonical(CHAIN, value.trim()))
}

/// What a bare address or a Solana Pay link asks to pay.
#[derive(Debug)]
pub(crate) struct Payment {
    pub(crate) recipient: Pubkey,
    pub(crate) amount: Option<Amount>,
    pub(crate) memo: Option<String>,
}

impl Payment {
    pub(crate) fn parse(value: &str) -> Result<Self, AddressError> {
        let Some(uri) = payment_uri(SPEC.uri_scheme, value) else {
            return Ok(Self { recipient: address_bytes(value)?.into(), amount: None, memo: None });
        };
        uri.check(CHAIN)?;
        // A link to a server that builds the transaction, percent-encoded when it has a query.
        let target = uri.target.to_ascii_lowercase();
        if target.starts_with("https:") || target.starts_with("https%3a") {
            return Err(AddressError::UnsupportedRequest { chain: CHAIN });
        }
        let mut memo = None;
        for (name, value) in form_urlencoded::parse(uri.query.as_bytes()) {
            match name.as_ref() {
                // Bytes that aren't UTF-8 arrive as the replacement character.
                "memo" if memo.is_none() && !value.contains(char::REPLACEMENT_CHARACTER) => {
                    memo = Some(value.into_owned());
                }
                "memo" | "reference" | "spl-token" => {
                    return Err(AddressError::UnsupportedRequest { chain: CHAIN });
                }
                _ => {}
            }
        }
        let recipient = address_bytes(uri.target)?.into();
        let amount = uri.coins("amount", CHAIN)?;
        Ok(Self { recipient, amount, memo: memo.filter(|memo| !memo.is_empty()) })
    }
}

/// Program-derived addresses are off the curve by design, so this doesn't check the curve. The
/// length comes first because decoding is quadratic, and a node can name an owner of any length.
fn address_bytes(value: &str) -> Result<[u8; 32], AddressError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    if trimmed.len() > MAX_ADDRESS_CHARS {
        return Err(AddressError::WrongLength { chain: CHAIN });
    }
    let raw = bs58::decode(trimmed).into_vec().map_err(|error| {
        let position = if let Base58Error::InvalidCharacter { index, .. }
        | Base58Error::NonAsciiCharacter { index } = error
        {
            index
        } else {
            0
        };
        AddressError::Malformed { chain: CHAIN, position }
    })?;
    raw.as_slice().try_into().map_err(|_| AddressError::WrongLength { chain: CHAIN })
}

pub(crate) fn parse(field: &'static str, value: &str) -> Result<Pubkey, SolanaError> {
    address_bytes(value)
        .map(Pubkey::from)
        .map_err(|reason| SolanaError::InvalidAddress { field, reason })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::fixtures::OWNER;

    #[test]
    fn a_pasted_address_is_trimmed_and_read_back_canonically() {
        let key = parse("recipient", &format!("  {OWNER}\n")).expect("it parses");
        assert_eq!(key, OWNER);
    }

    #[test]
    fn anything_that_is_not_thirty_two_bytes_of_base58_is_refused() {
        for bad in ["", "not an address", "0xdAC17F958D2ee523a2206206994597C13D831ec7", "111"] {
            let error = parse("recipient", bad).expect_err(bad);
            assert!(matches!(error, SolanaError::InvalidAddress { .. }), "{error:?}");
            assert!(!error.to_string().contains(bad) || bad.is_empty(), "{error}");
        }
    }

    #[test]
    fn bug_an_address_far_too_long_is_refused_without_decoding_all_of_it() {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(address_bytes(&"z".repeat(4_000_000)).is_err()));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "an address is at most 44 characters, and decoding 4 MB of them takes hours"
        );
    }

    #[test]
    fn an_invalid_character_is_reported_at_its_own_position() {
        for (value, position) in
            [("HAgk14JpMQLgt6rVgv7cBQFJWFto5Dqxi472uT3DKpq0", 43), ("ab\u{e9}c", 2)]
        {
            assert_eq!(
                address_bytes(value),
                Err(AddressError::Malformed { chain: CHAIN, position }),
                "{value}"
            );
        }
    }
}
