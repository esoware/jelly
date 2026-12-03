use std::fmt;
use std::iter::repeat_n;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

/// No `Add` or `Sub`, so every arithmetic method names its overflow behavior.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Amount(#[cfg_attr(feature = "ipc", specta(type = String))] u128);

impl Amount {
    pub const ZERO: Self = Self(0);
    pub const MAX: Self = Self(u128::MAX);

    pub const fn from_base_units(units: u128) -> Self {
        Self(units)
    }

    pub const fn base_units(self) -> u128 {
        self.0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn checked_add(self, other: Self) -> Option<Self> {
        match self.0.checked_add(other.0) {
            Some(sum) => Some(Self(sum)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_sub(self, other: Self) -> Option<Self> {
        match self.0.checked_sub(other.0) {
            Some(difference) => Some(Self(difference)),
            None => None,
        }
    }

    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }

    #[must_use]
    pub fn checked_sum<I: IntoIterator<Item = Self>>(amounts: I) -> Option<Self> {
        amounts.into_iter().try_fold(Self::ZERO, Self::checked_add)
    }

    /// Drops trailing fraction zeros.
    pub fn format(self, decimals: u8) -> String {
        decimal_text(self.0, usize::from(decimals))
    }

    /// The caller trims whitespace.
    pub fn parse(text: &str, decimals: u8) -> Result<Self, DecimalError> {
        scaled_units(text, usize::from(decimals)).map(Self)
    }
}

impl From<u64> for Amount {
    fn from(units: u64) -> Self {
        Self(u128::from(units))
    }
}

/// Base units, as on the wire. User-facing text uses [`Amount::format`].
impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<u128>().map(Self).map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum DecimalError {
    #[error("Enter a value.")]
    Empty,
    #[error("Enter a digit at position {}.", position + 1)]
    InvalidDigit { position: usize },
    #[error("Use only one decimal point.")]
    MultipleDecimalPoints,
    #[error("Enter digits on both sides of the decimal point.")]
    MissingDigits,
    #[error("This has {got} decimal places. Use at most {max}.")]
    TooPrecise { max: usize, got: usize },
    #[error("Enter a smaller value.")]
    Overflow,
}

/// Base units per 1000 weight units. "sat" in method names means the chain's base unit.
///
/// No `Display`, because the unit's name belongs to the chain. Pair
/// [`FeeRate::format_sat_per_vb`] with `ChainSpec::fee_rate_unit`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeeRate(u64);

impl FeeRate {
    pub const ZERO: Self = Self(0);

    const VBYTE_SCALE: usize = 3;

    const MILLI_VB_PER_KWU: u128 = 4;

    pub const fn from_sat_per_kwu(rate: u64) -> Self {
        Self(rate)
    }

    pub const fn sat_per_kwu(self) -> u64 {
        self.0
    }

    pub fn format_sat_per_vb(self) -> String {
        let milli_vb = u128::from(self.0) * Self::MILLI_VB_PER_KWU;
        decimal_text(milli_vb, Self::VBYTE_SCALE)
    }

    pub fn parse_sat_per_vb(text: &str) -> Result<Self, DecimalError> {
        let milli_vb = scaled_units(text, Self::VBYTE_SCALE)?;
        let kwu = milli_vb.div_ceil(Self::MILLI_VB_PER_KWU);
        u64::try_from(kwu).map(Self).map_err(|_| DecimalError::Overflow)
    }
}

fn decimal_text(units: u128, scale: usize) -> String {
    let width = scale + 1;
    let digits = format!("{units:0>width$}");
    let (integer_part, fraction_part) = digits.split_at(digits.len() - scale);
    let fraction_part = fraction_part.trim_end_matches('0');
    if fraction_part.is_empty() {
        integer_part.to_owned()
    } else {
        format!("{integer_part}.{fraction_part}")
    }
}

fn scaled_units(text: &str, scale: usize) -> Result<u128, DecimalError> {
    if text.is_empty() {
        return Err(DecimalError::Empty);
    }
    // Everything before the first invalid character is ASCII, so the byte offset is the position.
    if let Some((position, _)) = text.char_indices().find(|&(_, c)| !c.is_ascii_digit() && c != '.')
    {
        return Err(DecimalError::InvalidDigit { position });
    }
    let (integer_part, fraction_part) = match text.split_once('.') {
        None => (text, ""),
        Some((integer_part, fraction_part)) => {
            if fraction_part.contains('.') {
                return Err(DecimalError::MultipleDecimalPoints);
            }
            if integer_part.is_empty() || fraction_part.is_empty() {
                return Err(DecimalError::MissingDigits);
            }
            (integer_part, fraction_part)
        }
    };
    if fraction_part.len() > scale {
        return Err(DecimalError::TooPrecise { max: scale, got: fraction_part.len() });
    }
    let mut digits = String::with_capacity(integer_part.len() + scale);
    digits.push_str(integer_part);
    digits.push_str(fraction_part);
    digits.extend(repeat_n('0', scale - fraction_part.len()));
    digits.parse::<u128>().map_err(|_| DecimalError::Overflow)
}
