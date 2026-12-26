use zcash_primitives::transaction::fees::{
    FeeRule as _,
    transparent::{InputSize, OutputView},
    zip317::FeeRule,
};
use zcash_protocol::{
    consensus::{BlockHeight, MAIN_NETWORK},
    value::Zatoshis,
};
use zcash_transparent::{address::Script, bundle::TxOut};

use crate::address::is_key_address;
use crate::error::ZcashError;
use crate::payload::{INVALID_PAYMENT, Utxo};

/// Where ZIP 317 Revision 2 applies from, as ZIP 2009 sets it for mainnet.
const FEE_REDUCTION_HEIGHT: u32 = 3_590_000;

/// ZIP 317's `weight_ratio_cap`. A block template credits a fee only up to this multiple of the
/// conventional fee, so more confirms no sooner.
pub(crate) const fn max_fee_multiple(target_height: u32) -> u64 {
    if target_height < FEE_REDUCTION_HEIGHT { 4 } else { 10 }
}

pub(crate) const fn paid_fee(
    target_height: u32,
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
    let maximum_zat = conventional_zat * max_fee_multiple(target_height);
    if chosen_zat > maximum_zat {
        return Err(ZcashError::FeeAboveMaximum { maximum_zat });
    }
    Ok(chosen_zat)
}

/// Refuses a script-hash coin, which ZIP 317 can't size without its redeem script.
pub(crate) fn conventional_fee(
    target_height: u32,
    inputs: &[Utxo],
    outputs: &[&Script],
) -> Result<u64, ZcashError> {
    let spent = inputs.iter().map(|coin| {
        if is_key_address(&coin.address) {
            InputSize::STANDARD_P2PKH
        } else {
            InputSize::Unknown(coin.outpoint())
        }
    });
    let sized: Vec<TxOut<Zatoshis>> =
        outputs.iter().map(|script| TxOut::new(Zatoshis::ZERO, (*script).clone())).collect();
    FeeRule::standard()
        .fee_required(
            &MAIN_NETWORK,
            BlockHeight::from_u32(target_height),
            spent,
            sized.iter().map(OutputView::serialized_size),
            0,
            0,
            0,
            0,
        )
        .map(u64::from)
        .map_err(|_| INVALID_PAYMENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::script;
    use crate::fixtures::{OWNER, RECIPIENT, SCRIPT_HASH};

    const HEIGHT: u32 = 3_514_159;

    fn coins(address: &str, count: u8) -> Vec<Utxo> {
        (1..=count)
            .map(|seed| Utxo {
                txid: format!("{seed:02x}").repeat(32),
                index: 0,
                value_zat: 10_000,
                address: address.to_owned(),
            })
            .collect()
    }

    /// ZIP 317 charges 5,000 zatoshis per logical action, at least two. Transparent actions
    /// are the larger of inputs in 150-byte units and outputs in 34-byte units.
    #[test]
    fn the_fee_is_zip_317s_for_the_inputs_and_outputs_it_is_given() {
        let recipient = script(RECIPIENT);
        let change = script(OWNER);
        for (count, fee_zat) in [(1, 10_000), (2, 10_000), (3, 15_000), (7, 35_000)] {
            let inputs = coins(OWNER, count);
            assert_eq!(
                conventional_fee(HEIGHT, &inputs, &[&recipient, &change]).unwrap(),
                fee_zat,
                "{count} inputs"
            );
        }
        assert_eq!(conventional_fee(HEIGHT, &coins(OWNER, 1), &[&recipient; 3]).unwrap(), 15_000);
        let p2sh = script(SCRIPT_HASH);
        assert_eq!(conventional_fee(HEIGHT, &coins(OWNER, 1), &[&p2sh]).unwrap(), 10_000);
    }

    #[test]
    fn a_custom_fee_has_to_clear_the_zip_317_fee_and_stay_within_four_times_it() {
        assert_eq!(paid_fee(HEIGHT, 10_000, None).unwrap(), 10_000);
        assert_eq!(paid_fee(HEIGHT, 10_000, Some(10_000)).unwrap(), 10_000);
        assert_eq!(paid_fee(HEIGHT, 10_000, Some(40_000)).unwrap(), 40_000);
        assert!(matches!(
            paid_fee(HEIGHT, 10_000, Some(9_999)),
            Err(ZcashError::FeeBelowMinimum { fee_zat: 9_999, minimum_zat: 10_000 })
        ));
        assert!(matches!(
            paid_fee(HEIGHT, 10_000, Some(40_001)),
            Err(ZcashError::FeeAboveMaximum { maximum_zat: 40_000 })
        ));
        assert_eq!(
            paid_fee(HEIGHT, 10_000, Some(9_999)).unwrap_err().to_string(),
            "The fee of 0.00009999 ZEC is below the ZIP 317 fee of 0.0001 ZEC for this payment."
        );
    }

    #[test]
    fn a_coin_zip_317_cannot_size_is_refused_rather_than_priced_as_a_key_hash() {
        let recipient = script(RECIPIENT);
        let error = conventional_fee(HEIGHT, &coins(SCRIPT_HASH, 1), &[&recipient]).unwrap_err();
        assert!(matches!(error, ZcashError::Invalid(_)), "{error:?}");
    }
}
