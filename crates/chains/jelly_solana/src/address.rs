use jelly_core::{Address, AddressError, PaymentRequest, payment_uri};
use solana_pubkey::{ParsePubkeyError, Pubkey};
use url::form_urlencoded;

use crate::config::CHAIN;
use crate::entry::SPEC;
use crate::error::SolanaError;

pub(crate) fn validate(value: &str) -> Result<Address, AddressError> {
    pubkey(value)?;
    Ok(Address::assume_canonical(CHAIN, value.trim()))
}

/// Reads a bare address or a Solana Pay link.
pub(crate) fn payment_request(value: &str) -> Result<PaymentRequest, AddressError> {
    let Some(uri) = payment_uri(SPEC.uri_scheme, value) else {
        return Ok(PaymentRequest::to(validate(value)?.into_value()));
    };
    uri.check(CHAIN)?;
    // A Solana Pay transaction request has a server's URL there.
    if uri.target.contains([':', '%'])
        || ["reference", "spl-token"].iter().any(|name| uri.param(name).is_some())
    {
        return Err(AddressError::UnsupportedRequest { chain: CHAIN });
    }
    let address = validate(uri.target)?.into_value();
    let memo = form_urlencoded::parse(uri.query.as_bytes()).find(|(name, _)| name == "memo");
    let comment = memo.map(|(_, memo)| memo.into_owned()).filter(|memo| !memo.is_empty());
    let request = PaymentRequest::to(address).of_coin(uri.coins("amount", CHAIN)?);
    Ok(PaymentRequest { comment, ..request })
}

/// Program-derived addresses are off the curve by design, so this doesn't check the curve.
fn pubkey(value: &str) -> Result<Pubkey, AddressError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    trimmed.parse().map_err(|error| match error {
        ParsePubkeyError::WrongSize => AddressError::WrongLength { chain: CHAIN },
        ParsePubkeyError::Invalid => AddressError::Malformed { chain: CHAIN },
    })
}

pub(crate) fn parse(field: &'static str, value: &str) -> Result<Pubkey, SolanaError> {
    pubkey(value).map_err(|reason| SolanaError::InvalidAddress { field, reason })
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
        thread::spawn(move || sender.send(pubkey(&"z".repeat(4_000_000)).is_err()));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "an address is at most 44 characters, and decoding 4 MB of them takes hours"
        );
    }

    #[test]
    fn a_character_outside_the_alphabet_is_called_invalid() {
        for value in ["HAgk14JpMQLgt6rVgv7cBQFJWFto5Dqxi472uT3DKpq0", "ab\u{e9}c"] {
            let refused = pubkey(value);
            assert_eq!(refused, Err(AddressError::Malformed { chain: CHAIN }), "{value}");
        }
    }
}
