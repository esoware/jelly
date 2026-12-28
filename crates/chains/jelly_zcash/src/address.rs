use bitcoin::CompressedPublicKey;
use bitcoin::hashes::Hash as _;
use jelly_core::{Address, AddressCodec, AddressError, KeyError};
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

pub(crate) const CODEC: &dyn AddressCodec = &ZcashCodec;

/// The longest is a unified address, about 210 characters with every receiver defined so far.
const MAX_ADDRESS_LENGTH: usize = 1_024;

#[derive(Debug)]
struct ZcashCodec;

impl AddressCodec for ZcashCodec {
    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        Ok(Address::assume_canonical(CHAIN, parse(value)?.spelling()))
    }

    fn script_pubkey(&self, value: &str) -> Option<Vec<u8>> {
        Some(parse(value).ok()?.payee().script().to_bytes())
    }

    fn address_of(&self, script_pubkey: &[u8]) -> Option<String> {
        let script = script::PubKey::parse(&Code(script_pubkey.to_vec())).ok()?;
        TransparentAddress::from_script_pubkey(&script).map(encode)
    }
}

/// Each kind keeps its spelling, or the review would name an address the user never entered.
enum Destination {
    Transparent(TransparentAddress),
    /// ZIP 320's key hash, payable only from transparent inputs, which are all this adapter spends.
    Tex([u8; 20]),
    /// ZIP 316 has a sender use the most preferred receiver it supports, and Jelly supports only
    /// transparent ones.
    Unified(TransparentAddress, unified::Address),
}

impl Destination {
    const fn payee(&self) -> TransparentAddress {
        match *self {
            Self::Transparent(address) | Self::Unified(address, _) => address,
            Self::Tex(hash) => TransparentAddress::PublicKeyHash(hash),
        }
    }

    fn spelling(self) -> String {
        match self {
            Self::Transparent(address) => encode(address),
            Self::Tex(hash) => ZcashAddress::from_tex(NetworkType::Main, hash).encode(),
            Self::Unified(_, address) => {
                ZcashAddress::from_unified(NetworkType::Main, address).encode()
            }
        }
    }
}

impl TryFromAddress for Destination {
    type Error = AddressError;

    fn try_from_unified(
        _net: NetworkType,
        data: unified::Address,
    ) -> Result<Self, ConversionError<Self::Error>> {
        let receiver = data.items().into_iter().find_map(|receiver| match receiver {
            Receiver::P2pkh(hash) => Some(TransparentAddress::PublicKeyHash(hash)),
            Receiver::P2sh(hash) => Some(TransparentAddress::ScriptHash(hash)),
            Receiver::Orchard(_)
            | Receiver::Sapling(_)
            | Receiver::PqP2sh(_)
            | Receiver::Unknown { .. } => None,
        });
        // Metadata sets terms, such as an expiry, that this adapter can't keep.
        receiver
            .filter(|_| data.metadata_items().is_empty())
            .map(|receiver| Self::Unified(receiver, data))
            .ok_or(ConversionError::User(AddressError::Shielded))
    }

    fn try_from_transparent_p2pkh(
        _net: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, ConversionError<Self::Error>> {
        Ok(Self::Transparent(TransparentAddress::PublicKeyHash(data)))
    }

    fn try_from_transparent_p2sh(
        _net: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, ConversionError<Self::Error>> {
        Ok(Self::Transparent(TransparentAddress::ScriptHash(data)))
    }

    fn try_from_tex(
        _net: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, ConversionError<Self::Error>> {
        Ok(Self::Tex(data))
    }
}

/// Reads an uncompressed key as its compressed form, so a pay-to-pubkey output to either
/// encoding belongs to the same address.
pub(crate) fn pubkey_address(pubkey: &[u8]) -> Result<String, KeyError> {
    let key = CompressedPublicKey::from_slice(pubkey).map_err(|_| KeyError::InvalidPublicKey)?;
    Ok(encode(TransparentAddress::PublicKeyHash(key.pubkey_hash().to_byte_array())))
}

pub(crate) fn script(address: &str) -> Script {
    let destination = parse(address).expect("a validated Zcash address parses");
    Script(Code(destination.payee().script().to_bytes()))
}

/// The transparent address a unified one is paid at, or `None` for any other address.
pub(crate) fn unified_receiver(address: &str) -> Option<String> {
    match parse(address) {
        Ok(Destination::Unified(receiver, _)) => Some(encode(receiver)),
        Ok(Destination::Transparent(_) | Destination::Tex(_)) | Err(_) => None,
    }
}

pub(crate) fn is_key_address(address: &str) -> bool {
    matches!(parse(address), Ok(Destination::Transparent(TransparentAddress::PublicKeyHash(_))))
}

/// Blockbook lists a bare pay-to-pubkey output under its key's address, beside the
/// key-hash outputs.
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

fn parse(value: &str) -> Result<Destination, AddressError> {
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
    parsed.convert_if_network::<Destination>(NetworkType::Main).map_err(|error| match error {
        ConversionError::IncorrectNetwork { .. } => AddressError::WrongNetwork { chain: CHAIN },
        ConversionError::Unsupported(_) => AddressError::Shielded,
        ConversionError::User(error) => error,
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
        thread::spawn(move || sender.send(CODEC.validate(&"z".repeat(4_000_000)).is_err()));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "expected 4 MB of text to be refused by its length, since the time to decode it grows \
             with the square of that"
        );
    }
}
