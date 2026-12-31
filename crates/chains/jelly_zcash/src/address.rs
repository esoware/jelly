use bitcoin::CompressedPublicKey;
use bitcoin::hashes::Hash as _;
use jelly_core::{Address, AddressError, KeyError};
use zcash_address::unified::{self, Container as _, Receiver};
use zcash_address::{ConversionError, ParseError, ToAddress as _, TryFromAddress, ZcashAddress};
use zcash_protocol::{consensus::NetworkType, value::Zatoshis};
use zcash_script::{
    script::{self, Code, Evaluable as _},
    solver,
};
use zcash_transparent::{
    address::{Script, TransparentAddress},
    bundle::TxOut,
};

use crate::config::CHAIN;

/// The longest is a unified address, about 210 characters with every receiver defined so far.
const MAX_ADDRESS_LENGTH: usize = 1_024;

/// Keeps the kind of address the user entered, which the review has to show.
pub(crate) fn validate(value: &str) -> Result<Address, AddressError> {
    Ok(Address::assume_canonical(CHAIN, parse(value)?.1.encode()))
}

pub(crate) fn script_pubkey(value: &str) -> Option<Vec<u8>> {
    Some(parse(value).ok()?.0.script().to_bytes())
}

pub(crate) fn address_of(script_pubkey: &[u8]) -> Option<String> {
    let script = script::PubKey::parse(&Code(script_pubkey.to_vec())).ok()?;
    TransparentAddress::from_script_pubkey(&script).map(encode)
}

/// A ZIP 320 TEX address is a key hash payable only from transparent inputs, which are all
/// this adapter spends, so it pays as that key hash.
struct Destination(TransparentAddress);

impl TryFromAddress for Destination {
    type Error = ();

    fn try_from_unified(
        _net: NetworkType,
        data: unified::Address,
    ) -> Result<Self, ConversionError<Self::Error>> {
        // Metadata sets terms, such as an expiry, that this adapter can't keep.
        let has_terms = !data.metadata_items().is_empty();
        let receiver = data.items().into_iter().find_map(|receiver| match receiver {
            Receiver::P2pkh(hash) => Some(TransparentAddress::PublicKeyHash(hash)),
            Receiver::P2sh(hash) => Some(TransparentAddress::ScriptHash(hash)),
            Receiver::Orchard(_)
            | Receiver::Sapling(_)
            | Receiver::PqP2sh(_)
            | Receiver::Unknown { .. } => None,
        });
        receiver.filter(|_| !has_terms).map(Self).ok_or(ConversionError::User(()))
    }

    fn try_from_transparent_p2pkh(
        _net: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, ConversionError<Self::Error>> {
        Ok(Self(TransparentAddress::PublicKeyHash(data)))
    }

    fn try_from_transparent_p2sh(
        _net: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, ConversionError<Self::Error>> {
        Ok(Self(TransparentAddress::ScriptHash(data)))
    }

    fn try_from_tex(
        _net: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, ConversionError<Self::Error>> {
        Ok(Self(TransparentAddress::PublicKeyHash(data)))
    }
}

/// Reads an uncompressed key as its compressed form, so a pay-to-pubkey output to either
/// encoding belongs to the same address.
pub(crate) fn pubkey_address(pubkey: &[u8]) -> Result<String, KeyError> {
    let key = CompressedPublicKey::from_slice(pubkey).map_err(|_| KeyError::InvalidPublicKey)?;
    Ok(encode(TransparentAddress::PublicKeyHash(key.pubkey_hash().to_byte_array())))
}

pub(crate) fn script(address: &str) -> Script {
    let (transparent, _) = parse(address).expect("a validated Zcash address parses");
    Script(Code(transparent.script().to_bytes()))
}

pub(crate) fn is_key_address(address: &str) -> bool {
    matches!(parse(address), Ok((TransparentAddress::PublicKeyHash(_), _)))
}

/// Blockbook lists a bare pay-to-pubkey output under its key's address, beside the
/// key-hash outputs.
pub(crate) fn listed_address(output: &TxOut<Zatoshis>) -> Option<String> {
    let kind = output.script_kind()?;
    if let solver::ScriptKind::PubKey { data } = &kind {
        return pubkey_address(data.as_slice()).ok();
    }
    TransparentAddress::from_script_kind(&kind).map(encode)
}

pub(crate) fn is_pay_to_pubkey(output: &TxOut<Zatoshis>, address: &str) -> bool {
    matches!(
        output.script_kind(),
        Some(solver::ScriptKind::PubKey { data })
            if pubkey_address(data.as_slice()).is_ok_and(|owner| owner == address)
    )
}

fn encode(transparent: TransparentAddress) -> String {
    match transparent {
        TransparentAddress::PublicKeyHash(hash) => {
            ZcashAddress::from_transparent_p2pkh(NetworkType::Main, hash)
        }
        TransparentAddress::ScriptHash(hash) => {
            ZcashAddress::from_transparent_p2sh(NetworkType::Main, hash)
        }
    }
    .encode()
}

fn parse(value: &str) -> Result<(TransparentAddress, ZcashAddress), AddressError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    // Base58 decoding is quadratic, and a server can name an input's address with any text.
    if value.len() > MAX_ADDRESS_LENGTH {
        return Err(AddressError::WrongLength { chain: CHAIN });
    }
    let parsed = ZcashAddress::try_from_encoded(value).map_err(|error| match error {
        ParseError::InvalidEncoding => AddressError::WrongLength { chain: CHAIN },
        ParseError::NotZcash | ParseError::Unified(_) => AddressError::Invalid { chain: CHAIN },
    })?;
    parsed
        .clone()
        .convert_if_network::<Destination>(NetworkType::Main)
        .map(|destination| (destination.0, parsed))
        .map_err(|error| match error {
            ConversionError::IncorrectNetwork { .. } => AddressError::WrongNetwork { chain: CHAIN },
            ConversionError::Unsupported(_) | ConversionError::User(()) => AddressError::Shielded,
        })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::fixtures::{key, key_address};

    fn pay_to_pubkey(pubkey: &[u8]) -> TxOut<Zatoshis> {
        let mut code = vec![u8::try_from(pubkey.len()).unwrap()];
        code.extend_from_slice(pubkey);
        code.push(0xac);
        TxOut::new(Zatoshis::from_u64(10_000).unwrap(), Script(Code(code)))
    }

    #[test]
    fn a_pay_to_pubkey_output_belongs_only_to_the_address_of_its_key() {
        let owner = key(7);
        let address = key_address(7);
        assert!(is_pay_to_pubkey(&pay_to_pubkey(&owner.public_compressed()), &address));
        assert!(is_pay_to_pubkey(&pay_to_pubkey(&owner.public_uncompressed()), &address));
        assert!(!is_pay_to_pubkey(&pay_to_pubkey(&key(9).public_compressed()), &address));
        let key_hash = TxOut::new(Zatoshis::from_u64(10_000).unwrap(), script(&address));
        assert!(!is_pay_to_pubkey(&key_hash, &address));
    }

    #[test]
    fn bug_text_far_longer_than_an_address_is_refused_without_decoding_it() {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(validate(&"z".repeat(4_000_000)).is_err()));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "expected 4 MB of text to be refused by its length, since the time to decode it grows \
             with the square of that"
        );
    }
}
