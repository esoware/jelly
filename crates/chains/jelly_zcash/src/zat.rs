use zcash_protocol::value::{MAX_MONEY, Zatoshis};

use crate::error::ZcashError;

pub(crate) fn add(left_zat: u64, right_zat: u64) -> Result<u64, ZcashError> {
    left_zat.checked_add(right_zat).filter(|total| *total <= MAX_MONEY).ok_or(ZcashError::Protocol)
}

pub(crate) fn zatoshis(value_zat: u64) -> Zatoshis {
    Zatoshis::from_u64(value_zat).expect("a validated Zcash amount is within the supply")
}
