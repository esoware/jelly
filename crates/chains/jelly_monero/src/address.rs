use jelly_core::{AddressError, Amount, PaymentRequest, payment_uri};
use monero_address::{MoneroAddress, Network};
use monero_wallet::ed25519::Point;

use crate::entry::SPEC;
use crate::error::MoneroError;
use crate::params::CHAIN;

fn parse(value: &str) -> Result<MoneroAddress, AddressError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AddressError::Empty { chain: CHAIN });
    }
    MoneroAddress::from_str(Network::Mainnet, trimmed).map_err(|error| match error {
        monero_address::AddressError::DifferentNetwork { .. }
        | monero_address::AddressError::InvalidTypeByte(_) => {
            AddressError::WrongNetwork { chain: CHAIN }
        }
        monero_address::AddressError::InvalidLength => AddressError::WrongLength { chain: CHAIN },
        monero_address::AddressError::InvalidEncoding => AddressError::Checksum { chain: CHAIN },
        monero_address::AddressError::InvalidKey
        | monero_address::AddressError::UnknownFeatures(_)
        | monero_address::AddressError::PaymentIDsUnsupported => {
            AddressError::Invalid { chain: CHAIN }
        }
    })
}

/// Refuses an address whose payments nobody could spend or anybody could read. The library checks
/// neither.
fn parse_payable(value: &str) -> Result<MoneroAddress, AddressError> {
    let address = parse(value)?;
    let is_payable = has_prime_order(address.spend()) && has_prime_order(address.view());
    is_payable.then_some(address).ok_or(AddressError::Invalid { chain: CHAIN })
}

/// Whether a point is neither the identity nor one with torsion, as wallet2 wants of an address's
/// keys and of a ring's members.
pub(crate) fn has_prime_order(point: Point) -> bool {
    point.key_image().is_some()
}

/// The recipient needs a URI's `tx_payment_id` to match the payment, and Jelly can't
/// send one.
fn request_target(value: &str) -> Result<(&str, Option<Amount>), AddressError> {
    let Some(uri) = payment_uri(SPEC.uri_scheme, value) else {
        return Ok((value, None));
    };
    uri.check(CHAIN)?;
    if uri.target.is_empty() || uri.param("tx_payment_id").is_some() {
        return Err(AddressError::UnsupportedRequest { chain: CHAIN });
    }
    Ok((uri.target, uri.coins("tx_amount", CHAIN)?))
}

pub(crate) fn request(value: &str) -> Result<PaymentRequest, AddressError> {
    let (target, amount) = request_target(value)?;
    Ok(PaymentRequest::to(parse_payable(target)?.to_string()).of_coin(amount))
}

pub(crate) fn parse_recipient(value: &str) -> Result<MoneroAddress, MoneroError> {
    request_target(value)
        .and_then(|(target, _)| parse_payable(target))
        .map_err(MoneroError::Address)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::account;

    #[derive(Deserialize)]
    struct AddressVectors {
        accounts: Vec<Account>,
    }

    #[derive(Deserialize)]
    struct Account {
        integrated: Integrated,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Integrated {
        payment_id: String,
        address: String,
    }

    #[test]
    fn an_integrated_address_is_recognized_with_its_payment_id() {
        let vectors: AddressVectors =
            serde_json::from_str(include_str!("../tests/vectors/subaddresses.json"))
                .expect("the vector file parses");
        for Account { integrated } in &vectors.accounts {
            let payment_id: [u8; 8] = hex::decode(&integrated.payment_id)
                .expect("hex")
                .try_into()
                .expect("an eight-byte payment id");
            let recipient = parse_recipient(&integrated.address).expect("an integrated address");
            assert_eq!(recipient.payment_id(), Some(payment_id));
            assert_eq!(recipient.to_string(), integrated.address);
        }
    }

    #[test]
    fn whitespace_is_trimmed_and_the_canonical_form_is_what_travels() {
        let account = account();
        let wanted = account.address(0, 7);
        let parsed = parse_recipient(&format!("  {wanted}\n")).expect("a subaddress");
        assert_eq!(parsed.to_string(), wanted);
    }

    #[test]
    fn a_refused_address_never_reaches_the_message() {
        let garbage = "4not_a_real_address_at_all_but_quite_long_indeed";
        let error = parse_recipient(garbage).expect_err("garbage");
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("not_a_real_address"), "{rendered}");
        assert!(matches!(error, MoneroError::Address(_)), "{error}");
    }
}
