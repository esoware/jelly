use std::fmt;

use jelly_core::{Address, AddressCodec, AddressError, ChainId};
use jelly_keypair::Secp256k1Key;

use crate::config::CHAIN;
use crate::error::TronError;

pub(crate) const PREFIX: u8 = 0x41;

const BODY_BYTES: usize = 21;

/// The longest base58 text of a body and its four checksum bytes.
const MAX_BASE58_CHARS: usize = 35;

pub(crate) const TAIL_BYTES: usize = 20;

pub(crate) const CODEC: &dyn AddressCodec = &TronCodec;

#[derive(Debug)]
struct TronCodec;

impl AddressCodec for TronCodec {
    fn chain(&self) -> ChainId {
        CHAIN
    }

    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        let trimmed = value.trim();
        decode_base58(trimmed)?;
        Ok(Address::assume_canonical(CHAIN, trimmed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Body([u8; BODY_BYTES]);

impl Body {
    /// Refuses a bare 20-byte hex value, which is an Ethereum address.
    pub(crate) fn parse(field: &'static str, value: &str) -> Result<Self, TronError> {
        let trimmed = value.trim();
        let stripped = trimmed.strip_prefix("0x").unwrap_or(trimmed);
        if stripped.len() == 2 * BODY_BYTES
            && let Ok(raw) = hex::decode(stripped)
        {
            return Self::from_bytes(field, &raw);
        }
        decode_base58(trimmed)
            .map_err(|source| TronError::invalid_address(field, source.to_string()))
    }

    pub(crate) fn from_bytes(field: &'static str, raw: &[u8]) -> Result<Self, TronError> {
        let body: [u8; BODY_BYTES] = raw.try_into().map_err(|_| {
            TronError::invalid_address(field, format!("{} bytes, not 21", raw.len()))
        })?;
        if body[0] != PREFIX {
            return Err(TronError::invalid_address(
                field,
                "a prefix byte that is not tron mainnet",
            ));
        }
        Ok(Self(body))
    }

    pub(crate) fn from_tail(tail: &[u8; TAIL_BYTES]) -> Self {
        let mut body = [PREFIX; BODY_BYTES];
        body[1..].copy_from_slice(tail);
        Self(body)
    }

    pub(crate) fn from_key(key: &Secp256k1Key) -> Self {
        Self::from_tail(&key.keccak_address())
    }

    pub(crate) const fn tail(&self) -> [u8; TAIL_BYTES] {
        let [_, tail @ ..] = self.0;
        tail
    }

    pub(crate) const fn as_bytes(&self) -> &[u8; BODY_BYTES] {
        &self.0
    }
}

impl fmt::Display for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&bs58::encode(self.0).with_check().into_string())
    }
}

fn decode_base58(trimmed: &str) -> Result<Body, AddressError> {
    if trimmed.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    // Decoding takes time quadratic in the length, and a node's answer can be megabytes long.
    if trimmed.len() > MAX_BASE58_CHARS {
        return Err(AddressError::WrongLength { chain: CHAIN });
    }
    let raw = bs58::decode(trimmed)
        .with_check(None)
        .into_vec()
        .map_err(|_| AddressError::Checksum { chain: CHAIN })?;
    let body: [u8; BODY_BYTES] =
        raw.as_slice().try_into().map_err(|_| AddressError::WrongLength { chain: CHAIN })?;
    if body[0] != PREFIX {
        return Err(AddressError::WrongNetwork { chain: CHAIN });
    }
    Ok(Body(body))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use serde::Deserialize;

    use super::*;
    use crate::route::Route;
    use crate::test_util::{OWNER, OWNER_KEY, RECIPIENT};

    const RECIPIENT_HEX: &str = "41e28b3cfd4e0e909077821478e9fcb86b84be786e";

    const VECTORS_JSON: &str = include_str!("../tests/vectors/addresses.json");

    #[derive(Deserialize)]
    struct Vectors {
        body_hex: String,
        body_address: String,
    }

    #[test]
    fn every_spelling_of_one_address_reaches_the_same_body() {
        let expected = hex::decode(RECIPIENT_HEX).expect("the recorded body is hex");
        for spelling in
            [RECIPIENT, RECIPIENT_HEX, &format!("0x{RECIPIENT_HEX}"), &format!("  {RECIPIENT}  ")]
        {
            let decoded = Body::parse("recipient", spelling).expect("it decodes");
            assert_eq!(decoded.as_bytes().as_slice(), expected.as_slice(), "{spelling}");
            assert_eq!(decoded.to_string(), RECIPIENT);
        }
    }

    #[test]
    fn the_hex_body_and_the_base58_form_are_one_encoding() {
        let suite: Vectors = serde_json::from_str(VECTORS_JSON).expect("the vector file parses");
        let body = Body::from_bytes("vector", &hex::decode(&suite.body_hex).expect("hex"))
            .expect("a mainnet body");
        assert_eq!(body.to_string(), suite.body_address);
        assert_eq!(
            hex::encode(decode_base58(&suite.body_address).expect("body").as_bytes()),
            suite.body_hex
        );
    }

    #[test]
    fn a_bare_twenty_byte_address_is_never_read_as_a_tron_address() {
        let error = Body::parse("recipient", "0x9d8a62f656a8d1615c1294fd71e9cfb3e4855a4f")
            .expect_err("the bare tail is refused");
        assert!(matches!(error, TronError::InvalidAddress { field: "recipient", .. }), "{error:?}");
    }

    #[test]
    fn a_broken_checksum_and_a_foreign_prefix_are_both_refused() {
        let mut broken = String::from(RECIPIENT);
        broken.pop();
        broken.push(if RECIPIENT.ends_with('b') { 'c' } else { 'b' });
        assert!(matches!(Body::parse("recipient", &broken), Err(TronError::InvalidAddress { .. })));

        let mut foreign = hex::decode(RECIPIENT_HEX).expect("hex");
        foreign[0] = 0x42;
        assert!(matches!(
            Body::from_bytes("recipient", &foreign),
            Err(TronError::InvalidAddress { .. })
        ));
        assert!(matches!(
            Body::parse("recipient", &hex::encode(&foreign)),
            Err(TronError::InvalidAddress { .. })
        ));
        assert_eq!(
            decode_base58(&bs58::encode(&foreign).with_check().into_string()),
            Err(AddressError::WrongNetwork { chain: CHAIN })
        );
    }

    #[test]
    fn a_checked_string_of_another_length_is_refused_by_length() {
        let short = bs58::encode([PREFIX; 20]).with_check().into_string();
        assert_eq!(decode_base58(&short), Err(AddressError::WrongLength { chain: CHAIN }));
        assert_eq!(decode_base58("1"), Err(AddressError::Checksum { chain: CHAIN }));
        assert_eq!(decode_base58(""), Err(AddressError::Empty { chain: CHAIN }));
    }

    #[test]
    fn the_tail_is_the_body_without_its_prefix_and_round_trips() {
        let decoded = Body::parse("recipient", RECIPIENT).expect("it decodes");
        assert_eq!(hex::encode(decoded.tail()), "e28b3cfd4e0e909077821478e9fcb86b84be786e");
        assert_eq!(Body::from_tail(&decoded.tail()).to_string(), RECIPIENT);
    }

    #[test]
    fn the_eip155_example_key_holds_the_address_this_suite_signs_with() {
        let key = Secp256k1Key::from_secret_bytes(&OWNER_KEY).expect("the example key");
        assert_eq!(Body::from_key(&key).to_string(), OWNER);
        assert_eq!(
            Body::parse("address", "0x419d8a62f656a8d1615c1294fd71e9cfb3e4855a4f")
                .expect("a body")
                .to_string(),
            OWNER
        );
    }

    #[test]
    fn bug_text_far_longer_than_an_address_is_refused_without_decoding_it() {
        let longest = "2".repeat(Route::TransactionById.max_response_bytes());
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(Body::parse("history row", &longest).is_err()));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "text as long as a node's whole answer is refused by its length, since base58 decoding \
             takes time quadratic in it"
        );
    }
}
