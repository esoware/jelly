use std::borrow::Cow;
use std::collections::BTreeSet;

use percent_encoding::percent_decode_str;

use crate::address::AddressError;
use crate::amount::Amount;
use crate::chain::ChainId;

/// BIP-21, EIP-681, Solana Pay, ZIP-321, and the `tron:` and `monero:` forms all put the
/// address after the scheme and the parameters after a `?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentUri<'a> {
    pub target: &'a str,
    pub query: &'a str,
}

impl PaymentUri<'_> {
    /// Refuses a request that names a parameter twice, since nothing says which one counts, and one
    /// with a `req-` parameter, which voids it for whoever can't meet that. The case of a name
    /// doesn't matter, because a QR code often holds the whole request in upper case.
    pub fn check(&self, chain: ChainId) -> Result<(), AddressError> {
        let mut names = BTreeSet::new();
        for (name, _) in self.params() {
            let name = name.to_ascii_lowercase();
            if name.starts_with("req-") || !names.insert(name) {
                return Err(AddressError::UnsupportedRequest { chain });
            }
        }
        Ok(())
    }

    /// The amount in the parameter `name`, in whole coins of `chain`.
    pub fn coins(&self, name: &str, chain: ChainId) -> Result<Option<Amount>, AddressError> {
        let parse = |text| {
            let amount = Amount::parse(text, chain.native_decimals()).ok();
            amount.filter(|amount| !amount.is_zero()).ok_or(AddressError::RequestedAmount { chain })
        };
        self.param(name).map(parse).transpose()
    }

    /// Decodes names but not values. An encoded address or amount fails validation.
    pub fn params(&self) -> impl Iterator<Item = (Cow<'_, str>, &str)> {
        self.query.split('&').filter(|param| !param.is_empty()).map(|param| {
            let (name, value) = param.split_once('=').unwrap_or((param, ""));
            (percent_decode_str(name).decode_utf8_lossy(), value)
        })
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params().find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value))
    }
}

/// An amount that a request gives in base units.
pub fn requested_units(text: &str, chain: ChainId) -> Result<Amount, AddressError> {
    let is_digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    is_digits
        .then(|| text.parse::<u128>().ok())
        .flatten()
        .filter(|units| *units > 0)
        .map(Amount::from_base_units)
        .ok_or(AddressError::RequestedAmount { chain })
}

pub fn payment_uri<'a>(scheme: &str, value: &'a str) -> Option<PaymentUri<'a>> {
    let (found, rest) = value.trim().split_once(':')?;
    if !found.eq_ignore_ascii_case(scheme) {
        return None;
    }
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let (target, query) = rest.split_once('?').unwrap_or((rest, ""));
    Some(PaymentUri { target: target.trim(), query })
}

/// What a payment link may ask for.
pub fn check_requestable(
    chain: ChainId,
    amount: Amount,
    least: Amount,
    most: Amount,
) -> Result<(), AddressError> {
    // No link asks for nothing.
    let least = least.max(Amount::from_base_units(1));
    if (least..=most).contains(&amount) {
        return Ok(());
    }
    Err(AddressError::AmountOutOfRange { chain, least, most })
}
