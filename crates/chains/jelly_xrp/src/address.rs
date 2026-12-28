use bitcoin::hashes::{Hash as _, hash160};
use bs58::Alphabet;
use jelly_core::{Address, AddressError, Amount, PaymentRequest, PaymentUri, payment_uri};

use crate::config::CHAIN;

const INVALID: AddressError = AddressError::Invalid { chain: CHAIN };

pub(crate) fn validate(value: &str) -> Result<Address, AddressError> {
    let XrpDestination { account, tag } = XrpDestination::parse(value)?;
    let canonical = match tag {
        Some(tag) => x_address(&account, tag),
        None => classic_address(&account),
    };
    Ok(Address::assume_canonical(CHAIN, canonical))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct XrpDestination {
    pub(crate) account: [u8; 20],
    pub(crate) tag: Option<u32>,
}

impl XrpDestination {
    pub(crate) fn parse(value: &str) -> Result<Self, AddressError> {
        read(value).map(|(destination, _)| destination)
    }
}

pub(crate) fn request(value: &str) -> Result<PaymentRequest, AddressError> {
    let (XrpDestination { account, tag }, amount) = read(value)?;
    let request = PaymentRequest::to(classic_address(&account)).of_coin(amount);
    Ok(PaymentRequest { destination_tag: tag, ..request })
}

/// Also `r...?dt=123` and `r...:123`, which some exchanges print.
fn read(value: &str) -> Result<(XrpDestination, Option<Amount>), AddressError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    let (target, uri_tag, amount) = match value.split_once(':') {
        Some((scheme, _)) if is_scheme(scheme) => {
            let uri = payment_uri(scheme, value).expect("it has that scheme");
            requested(uri)?
        }
        Some((address, tag)) if decode_address(address).is_ok() => {
            (address, Some(tag_of(tag)?), None)
        }
        Some(_) => return Err(AddressError::WrongNetwork { chain: CHAIN }),
        None => {
            let (target, query) = value.split_once('?').unwrap_or((value, ""));
            requested(PaymentUri { target, query })?
        }
    };
    let XrpDestination { account, tag: embedded_tag } = decode_address(target)?;
    if let (Some(embedded), Some(explicit)) = (embedded_tag, uri_tag)
        && embedded != explicit
    {
        return Err(INVALID);
    }
    Ok((XrpDestination { account, tag: embedded_tag.or(uri_tag) }, amount))
}

pub(crate) fn classic_address(account: &[u8; 20]) -> String {
    let mut bytes = [0; 21];
    bytes[1..].copy_from_slice(account);
    bs58::encode(bytes).with_alphabet(Alphabet::RIPPLE).with_check().into_string()
}

pub(crate) fn classic_account(text: &str) -> Option<[u8; 20]> {
    let account = XrpDestination::parse(text).ok()?.account;
    (classic_address(&account) == text).then_some(account)
}

pub(crate) fn x_address(account: &[u8; 20], tag: u32) -> String {
    let mut bytes = Vec::with_capacity(31);
    bytes.extend_from_slice(&[0x05, 0x44]);
    bytes.extend_from_slice(account);
    bytes.push(1);
    bytes.extend_from_slice(&tag.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bs58::encode(bytes).with_alphabet(Alphabet::RIPPLE).with_check().into_string()
}

pub(crate) fn pubkey_address(pubkey: &[u8; 33]) -> String {
    classic_address(&hash160::Hash::hash(pubkey).to_byte_array())
}

pub(crate) fn is_scheme(scheme: &str) -> bool {
    // Wallets wrote `ripple:` before `xrpl:`.
    ["xrpl", "ripple"].iter().any(|own| scheme.eq_ignore_ascii_case(own))
}

fn tag_of(text: &str) -> Result<u32, AddressError> {
    let is_digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    is_digits.then(|| text.parse().ok()).flatten().ok_or(INVALID)
}

fn requested(uri: PaymentUri<'_>) -> Result<(&str, Option<u32>, Option<Amount>), AddressError> {
    let unsupported = AddressError::UnsupportedRequest { chain: CHAIN };
    uri.check(CHAIN)?;
    let is_known = |name: &str| {
        ["dt", "destination_tag", "amount", "label", "message"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
    };
    if uri.params().any(|(name, _)| !is_known(&name)) {
        return Err(unsupported);
    }
    let tag = match (uri.param("dt"), uri.param("destination_tag")) {
        (Some(_), Some(_)) => return Err(unsupported),
        (tag, None) | (None, tag) => tag.map(tag_of).transpose()?,
    };
    Ok((uri.target, tag, uri.coins("amount", CHAIN)?))
}

fn decode_address(target: &str) -> Result<XrpDestination, AddressError> {
    if target.len() > 60 {
        return Err(AddressError::WrongLength { chain: CHAIN });
    }
    let bytes = bs58::decode(target)
        .with_alphabet(Alphabet::RIPPLE)
        .with_check(None)
        .into_vec()
        .map_err(|_| AddressError::Checksum { chain: CHAIN })?;
    if let Ok([0, account @ ..]) = <[u8; 21]>::try_from(bytes.as_slice()) {
        return Ok(XrpDestination { account, tag: None });
    }
    if let Ok([0x05, 0x44, account @ .., flag, a, b, c, d, 0, 0, 0, 0]) =
        <[u8; 31]>::try_from(bytes.as_slice())
    {
        let tag = match (flag, u32::from_le_bytes([a, b, c, d])) {
            (0, 0) => None,
            (1, tag) => Some(tag),
            _ => return Err(INVALID),
        };
        return Ok(XrpDestination { account, tag });
    }
    if bytes.starts_with(&[0x04, 0x93]) {
        return Err(AddressError::WrongNetwork { chain: CHAIN });
    }
    Err(INVALID)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASSIC: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";

    #[test]
    fn classic_and_tagged_requests_round_trip_without_losing_zero() {
        let destination = XrpDestination::parse(CLASSIC).unwrap();
        assert_eq!(destination.tag, None);
        assert_eq!(classic_address(&destination.account), CLASSIC);
        for tag in [0, 1, u32::MAX] {
            let request = format!("xrpl:{CLASSIC}?dt={tag}");
            let canonical = validate(&request).unwrap();
            assert!(canonical.value().starts_with('X'));
            assert_eq!(
                XrpDestination::parse(canonical.value()).unwrap(),
                XrpDestination { account: destination.account, tag: Some(tag) }
            );
        }
    }

    #[test]
    fn only_the_exact_classic_spelling_names_a_classic_account() {
        let account = XrpDestination::parse(CLASSIC).unwrap().account;
        assert_eq!(classic_account(CLASSIC), Some(account));
        let tagged = validate(&format!("xrpl:{CLASSIC}?dt=0")).unwrap().into_value();
        for spelling in [&format!(" {CLASSIC} "), &format!("xrpl:{CLASSIC}"), &tagged] {
            assert_eq!(classic_account(spelling), None, "{spelling}");
        }
    }

    #[test]
    fn malformed_tags_and_unsupported_requests_are_refused() {
        let invalid = AddressError::Invalid { chain: CHAIN };
        let unsupported = AddressError::UnsupportedRequest { chain: CHAIN };
        for (query, refusal) in [
            ("dt=-1", invalid),
            ("dt=4294967296", invalid),
            ("dt=", invalid),
            ("dt=+1", invalid),
            ("dt=1&dt=2", unsupported),
            ("memo=deposit", unsupported),
            ("dt=1&destination_tag=2", unsupported),
        ] {
            assert_eq!(
                XrpDestination::parse(&format!("xrpl:{CLASSIC}?{query}")),
                Err(refusal),
                "{query}"
            );
        }
    }

    #[test]
    fn a_tag_is_read_from_every_form_that_carries_one() {
        let drops = |drops| Some(Amount::from_base_units(drops));
        let tagged =
            |tag| PaymentRequest { destination_tag: Some(tag), ..PaymentRequest::to(CLASSIC) };
        let embedded = validate(&format!("{CLASSIC}:7")).unwrap().into_value();
        for (value, wanted) in [
            (CLASSIC.to_owned(), PaymentRequest::to(CLASSIC)),
            (format!("{CLASSIC}?dt=123"), tagged(123)),
            (format!("{CLASSIC}:123"), tagged(123)),
            (embedded.clone(), tagged(7)),
            (format!("{embedded}?dt=7"), tagged(7)),
            (format!("ripple:{CLASSIC}?amount=1.5&DT=0"), tagged(0).of_coin(drops(1_500_000))),
        ] {
            assert_eq!(request(&value), Ok(wanted), "{value}");
        }
        let account = classic_account(CLASSIC).unwrap();
        assert_eq!(x_address(&account, 7), embedded);
        for value in [
            format!("{CLASSIC}:"),
            format!("{CLASSIC}:abc"),
            format!("{CLASSIC}:4294967296"),
            format!("{embedded}?dt=8"),
            format!("{embedded}:8"),
        ] {
            assert_eq!(request(&value), Err(AddressError::Invalid { chain: CHAIN }), "{value}");
        }
        assert_eq!(
            request(&format!("{CLASSIC}?amount=0")),
            Err(AddressError::RequestedAmount { chain: CHAIN })
        );
    }

    #[test]
    fn a_mistyped_classic_address_fails_its_checksum() {
        assert_eq!(
            XrpDestination::parse("rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDX"),
            Err(AddressError::Checksum { chain: CHAIN })
        );
    }

    #[test]
    fn reserved_x_address_bytes_and_hidden_tags_are_refused() {
        let account = XrpDestination::parse(CLASSIC).unwrap().account;
        for (flag, tag, reserved) in [(0, 1u32, 0), (1, 0, 1), (2, 0, 0)] {
            let mut bytes = vec![0x05, 0x44];
            bytes.extend_from_slice(&account);
            bytes.push(flag);
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&[reserved, 0, 0, 0]);
            let encoded =
                bs58::encode(bytes).with_alphabet(Alphabet::RIPPLE).with_check().into_string();
            assert_eq!(
                XrpDestination::parse(&encoded),
                Err(AddressError::Invalid { chain: CHAIN }),
                "({flag}, {tag}, {reserved})"
            );
        }
    }

    #[test]
    fn a_testnet_x_address_and_another_scheme_are_on_the_wrong_network() {
        let mut bytes = vec![0x04, 0x93];
        bytes.extend_from_slice(&XrpDestination::parse(CLASSIC).unwrap().account);
        bytes.extend_from_slice(&[0; 9]);
        let testnet =
            bs58::encode(bytes).with_alphabet(Alphabet::RIPPLE).with_check().into_string();
        let wrong_network = AddressError::WrongNetwork { chain: CHAIN };
        assert_eq!(XrpDestination::parse(&testnet), Err(wrong_network));
        assert_eq!(XrpDestination::parse(&format!("bitcoin:{CLASSIC}")), Err(wrong_network));
    }
}
