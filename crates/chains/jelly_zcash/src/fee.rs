use std::iter::repeat_n;

use zcash_primitives::transaction::fees::{
    FeeRule as _,
    transparent::InputSize,
    zip317::{self, FeeRule, P2PKH_STANDARD_OUTPUT_SIZE},
};
use zcash_protocol::consensus::{BlockHeight, MAIN_NETWORK};

use crate::error::ZcashError;

/// ZIP 317's `weight_ratio_cap`. A block template credits a fee only up to this multiple of the
/// conventional fee, so more confirms no sooner.
const MAX_FEE_MULTIPLE: u64 = 10;

pub(crate) const fn paid_fee(
    conventional_zat: u64,
    chosen_zat: Option<u64>,
) -> Result<u64, ZcashError> {
    let Some(chosen_zat) = chosen_zat else {
        return Ok(conventional_zat);
    };
    if chosen_zat < conventional_zat {
        return Err(ZcashError::FeeBelowMinimum {
            fee_zat: chosen_zat,
            minimum_zat: conventional_zat,
        });
    }
    let maximum_zat = conventional_zat * MAX_FEE_MULTIPLE;
    if chosen_zat > maximum_zat {
        return Err(ZcashError::FeeAboveMaximum { maximum_zat });
    }
    Ok(chosen_zat)
}

/// What each input past the grace actions costs, so a coin worth no more adds nothing.
pub(crate) fn marginal_fee(target_height: u32) -> u64 {
    zip317::marginal_fee(&MAIN_NETWORK, BlockHeight::from_u32(target_height)).into()
}

/// The same with one output as with two, since ZIP 317 charges for two actions at least.
pub(crate) fn conventional_fee(target_height: u32, input_count: usize) -> u64 {
    FeeRule::standard()
        .fee_required(
            &MAIN_NETWORK,
            BlockHeight::from_u32(target_height),
            repeat_n(InputSize::STANDARD_P2PKH, input_count),
            [P2PKH_STANDARD_OUTPUT_SIZE; 2],
            0,
            0,
            0,
            0,
        )
        .map(u64::from)
        .expect("a payment of at most 600 inputs has a fee")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fee_is_zip_317s_for_the_inputs_and_the_height_it_is_given() {
        // NU8, at 3685000, has an action cover 160 bytes instead of 150.
        for (height, input_count, fee_zat) in [
            (3_514_159, 1, 10_000),
            (3_514_159, 2, 10_000),
            (3_514_159, 3, 15_000),
            (3_514_159, 7, 35_000),
            (3_700_000, 7, 7_000),
            (3_700_000, 16, 15_000),
        ] {
            assert_eq!(conventional_fee(height, input_count), fee_zat, "{height}: {input_count}");
        }
    }

    #[test]
    fn a_custom_fee_of_exactly_the_zip_317_fee_or_ten_times_it_is_accepted() {
        assert_eq!(paid_fee(10_000, None).unwrap(), 10_000);
        assert_eq!(paid_fee(10_000, Some(10_000)).unwrap(), 10_000);
        assert_eq!(paid_fee(10_000, Some(100_000)).unwrap(), 100_000);
    }
}
