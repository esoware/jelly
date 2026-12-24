use std::fmt;

use jelly_core::{Amount, wire_enum};
use serde::{Serialize, Serializer};

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Price(#[cfg_attr(feature = "ipc", specta(type = String))] u128);

const SCALE: u128 = 1_000_000_000_000;

const _: () = assert!(
    SCALE == 10u128.pow(12) && Price::DECIMALS == 12,
    "the scale is one currency unit at Price::DECIMALS"
);

impl Price {
    /// Enough for a token worth a billionth of a dollar to keep three digits.
    ///
    /// `PRICE_DECIMALS` in `apps/wallet/src/lib/fiat.ts` must match.
    pub const DECIMALS: u8 = 12;

    const CEILING: Self = Self(1_000_000_000 * SCALE);

    /// Truncates past [`Price::DECIMALS`], so a shown price never exceeds the quote.
    pub(crate) fn quote(raw: &str) -> Result<Self, QuoteRejection> {
        let text = truncated(raw).ok_or(QuoteRejection::NotADecimal)?;
        let amount =
            Amount::parse(text, Self::DECIMALS).map_err(|_| QuoteRejection::NotADecimal)?;
        let price = Self::nonzero(amount.base_units()).ok_or(QuoteRejection::Zero)?;
        if price > Self::CEILING {
            return Err(QuoteRejection::OutOfRange);
        }
        Ok(price)
    }

    pub(crate) fn convert(self, rate: Self) -> Option<Self> {
        Self::nonzero(self.0.checked_mul(rate.0)? / SCALE)
    }

    pub(crate) fn inverse(self) -> Option<Self> {
        Self::nonzero(SCALE * SCALE / self.0)
    }

    fn nonzero(base_units: u128) -> Option<Self> {
        (base_units != 0).then_some(Self(base_units))
    }
}

impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Serialize for Price {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

fn truncated(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let Some((_, fraction)) = trimmed.split_once('.') else {
        return Some(trimmed);
    };
    let Some((kept_bytes, _)) = fraction.char_indices().nth(usize::from(Price::DECIMALS)) else {
        return Some(trimmed);
    };
    let tail = &fraction[kept_bytes..];
    if !tail.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    trimmed.strip_suffix(tail)
}

wire_enum! {
    pub(crate) enum QuoteRejection {
        Absent => "absent",
        NotADecimal => "not_a_decimal",
        Zero => "zero",
        OutOfRange => "out_of_range",
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::DecimalError;

    use super::*;

    fn formatted(price: Price) -> String {
        Amount::from_base_units(price.0).format(Price::DECIMALS)
    }

    const QUOTES: [(&str, &str); 10] = [
        ("118432.55", "118432550000000000"),
        ("4218.07", "4218070000000000"),
        ("214", "214000000000000"),
        ("0.99987", "999870000000"),
        ("1", "1000000000000"),
        ("0.000000000001", "1"),
        ("0.24567899999999", "245678999999"),
        ("0.9999999999999", "999999999999"),
        ("  42.5  ", "42500000000000"),
        ("1000000000", "1000000000000000000000"),
    ];

    const REFUSALS: [(&str, QuoteRejection); 12] = [
        ("0", QuoteRejection::Zero),
        ("0.00", QuoteRejection::Zero),
        ("0.0000000000001", QuoteRejection::Zero),
        ("", QuoteRejection::NotADecimal),
        ("-1.5", QuoteRejection::NotADecimal),
        ("n/a", QuoteRejection::NotADecimal),
        ("1.2.3", QuoteRejection::NotADecimal),
        ("1e9", QuoteRejection::NotADecimal),
        ("1.", QuoteRejection::NotADecimal),
        (".5", QuoteRejection::NotADecimal),
        ("1 000", QuoteRejection::NotADecimal),
        ("1000000000.01", QuoteRejection::OutOfRange),
    ];

    #[test]
    fn every_recorded_quote_parses_to_its_base_units() {
        for (raw, expected) in QUOTES {
            let price = Price::quote(raw).unwrap_or_else(|reason| panic!("{raw}: {reason}"));
            assert_eq!(price.to_string(), expected, "{raw}");
        }
    }

    #[test]
    fn every_recorded_refusal_names_its_reason() {
        for (raw, expected) in REFUSALS {
            let reason = Price::quote(raw).err().unwrap_or_else(|| panic!("{raw} was accepted"));
            assert_eq!(reason, expected, "{raw}");
        }
    }

    #[test]
    fn the_ceiling_is_the_last_price_accepted() {
        assert_eq!(Price::quote("1000000000"), Ok(Price::CEILING));
        assert_eq!(Price::quote("1000000000.000000000001"), Err(QuoteRejection::OutOfRange));
        assert_eq!(formatted(Price::CEILING), "1000000000");
    }

    #[test]
    fn an_exact_parse_refuses_what_a_quote_truncates() {
        assert_eq!(
            Amount::parse("0.1234567890123", Price::DECIMALS),
            Err(DecimalError::TooPrecise { max: 12, got: 13 })
        );
        assert_eq!(
            Price::quote("0.1234567890123").map(|price| price.to_string()),
            Ok("123456789012".into())
        );
    }

    #[test]
    fn the_wire_form_is_base_units_as_a_string() {
        let price = Price(118_432_550_000_000_000);
        let json = serde_json::to_string(&price).expect("a price serializes");
        assert_eq!(json, "\"118432550000000000\"");
        assert_eq!(json, format!("\"{price}\""));
    }

    #[test]
    fn a_conversion_is_truncated_and_refuses_zero_and_overflow() {
        let btc = Price(84_856_800_000_000_000);
        let yen_per_dollar = Price(157_407_000_000_000);
        assert_eq!(btc.convert(yen_per_dollar).map(formatted), Some("13357054.3176".into()));

        let tron = Price(334_318_000_000);
        let euro_per_dollar = Price(889_568_914_903);
        // 0.334318 times 0.889568914903 is 0.297398900492541154.
        assert_eq!(tron.convert(euro_per_dollar), Some(Price(297_398_900_492)));

        assert_eq!(Price(1).convert(euro_per_dollar), None);
        assert_eq!(Price(u128::MAX).convert(yen_per_dollar), None);
    }

    #[test]
    fn an_inverse_is_truncated_and_refuses_zero() {
        assert_eq!(Price::quote("1.12414").map(Price::inverse), Ok(Some(Price(889_568_914_903))));
        assert_eq!(Price(SCALE).inverse(), Some(Price(SCALE)));
        assert_eq!(Price::CEILING.inverse(), Some(Price(1_000)));
        assert_eq!(Price(u128::MAX).inverse(), None);
    }

    #[test]
    fn a_quote_refuses_anything_but_digits_past_the_last_fraction_digit_it_keeps() {
        for raw in [
            "1.23456789012345e-05",
            "1.1234567890123e9",
            "1.0000000000001.5",
            "1.1234567890123 junk",
        ] {
            assert_eq!(Price::quote(raw), Err(QuoteRejection::NotADecimal), "{raw}");
        }
    }
}
