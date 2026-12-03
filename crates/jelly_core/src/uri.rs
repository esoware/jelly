use std::borrow::Cow;

use percent_encoding::percent_decode_str;

/// BIP-21, EIP-681, Solana Pay, ZIP-321, and the `tron:` and `monero:` forms all put the
/// address after the scheme and the parameters after a `?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentUri<'a> {
    pub target: &'a str,
    pub query: &'a str,
}

impl PaymentUri<'_> {
    /// Decodes names but not values. The only values read are addresses, and an encoded one
    /// fails validation.
    pub fn params(&self) -> impl Iterator<Item = (Cow<'_, str>, &str)> {
        self.query.split('&').filter(|param| !param.is_empty()).map(|param| {
            let (name, value) = param.split_once('=').unwrap_or((param, ""));
            (percent_decode_str(name).decode_utf8_lossy(), value)
        })
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params().find_map(|(key, value)| (key == name).then_some(value))
    }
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
