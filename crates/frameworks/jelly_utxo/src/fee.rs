use bitcoin::Weight;
use jelly_core::{Amount, FeeRate};
use jelly_electrum::HistogramBucket;

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::script::SpendableScript;
use crate::utxo::sum;
use crate::weight;

const KILO: u128 = 1000;
const BLOCK_VSIZE: u64 = 1_000_000;
const ONE_SAT_PER_VB: u64 = 250;

/// A node charges over the integer vsize, so the weight rounds up to a whole virtual
/// byte and the fee rounds up too. Charging the raw weight can land one base unit short
/// of the relay check.
pub(crate) fn fee_for(rate: FeeRate, weight: Weight) -> Amount {
    // Four times a `u64` times a quarter of one fits in a `u128`.
    let per_kvb = u128::from(rate.sat_per_kwu()) * u128::from(Weight::WITNESS_SCALE_FACTOR);
    Amount::from_base_units((per_kvb * u128::from(weight.to_vbytes_ceil())).div_ceil(KILO))
}

/// Rounds down so a preview never claims more than was paid.
pub(crate) fn rate_for(fee: Amount, weight: Weight) -> FeeRate {
    let vsize = u128::from(weight.to_vbytes_ceil());
    if vsize == 0 {
        return FeeRate::ZERO;
    }
    let per_kvb = fee.base_units() * KILO / vsize;
    let per_kwu = per_kvb / u128::from(Weight::WITNESS_SCALE_FACTOR);
    FeeRate::from_sat_per_kwu(u64::try_from(per_kwu).unwrap_or(u64::MAX))
}

/// The lowest rate whose [`fee_for`] over `weight` reaches `floor`. Since [`fee_for`]
/// rounds up, that's one more than a floored division of `floor - 1`.
pub(crate) fn rate_that_pays(floor: Amount, weight: Weight) -> Result<FeeRate, UtxoError> {
    let charged_wu = u128::from(weight.to_vbytes_ceil()) * u128::from(Weight::WITNESS_SCALE_FACTOR);
    if charged_wu == 0 || floor.is_zero() {
        return Ok(FeeRate::ZERO);
    }
    let per_kwu = (floor.base_units() - 1) * KILO / charged_wu + 1;
    u64::try_from(per_kwu)
        .map(FeeRate::from_sat_per_kwu)
        .map_err(|_| UtxoError::overflow("a replacement fee rate"))
}

pub(crate) fn rate_from_histogram(
    target_blocks: u16,
    buckets: &[HistogramBucket],
) -> Option<FeeRate> {
    rate_ahead_of(u64::from(target_blocks) * BLOCK_VSIZE, buckets)
}

fn rate_ahead_of(target_vsize: u64, buckets: &[HistogramBucket]) -> Option<FeeRate> {
    if !buckets.is_sorted_by(|higher, lower| higher.fee_rate >= lower.fee_rate) {
        return None;
    }
    let lowest = buckets.last()?.fee_rate;
    let mut cumulative = 0u64;
    for bucket in buckets {
        cumulative = cumulative.saturating_add(bucket.vsize);
        if cumulative > target_vsize {
            // A bucket's rate is the lowest in its band. Fulcrum rounds down to whole satoshis,
            // so the band can reach one more.
            let ahead = bucket.fee_rate.sat_per_kwu().saturating_add(ONE_SAT_PER_VB);
            return Some(FeeRate::from_sat_per_kwu(ahead));
        }
    }
    Some(lowest)
}

pub(crate) fn cost_of_change(
    rate: FeeRate,
    long_term_rate: FeeRate,
    change: &SpendableScript,
) -> Amount {
    let make = fee_for(rate, weight::output_weight(change.script_pubkey()));
    let spend = fee_for(long_term_rate, weight::input_weight(change.kind()));
    sum([make, spend])
}

/// A change value is already net of its creation fee, so only the later spend counts,
/// as in Bitcoin Core's `min_viable_change`.
pub(crate) fn change_floor(
    params: &UtxoParams,
    long_term_rate: FeeRate,
    change: &SpendableScript,
) -> Amount {
    let dust = params.dust_threshold(change.script_pubkey());
    let spend = fee_for(long_term_rate, weight::input_weight(change.kind()));
    sum([spend, Amount::from_base_units(1)]).max(dust)
}

/// The absolute fee floor under BIP-125 rules 3 and 4.
pub(crate) fn replacement_floor(
    incremental_relay_fee: FeeRate,
    evicted_fee: Amount,
    replacement_weight: Weight,
) -> Amount {
    sum([evicted_fee, fee_for(incremental_relay_fee, replacement_weight)])
}

pub(crate) fn check_fee_ceiling(params: &UtxoParams, fee: Amount) -> Result<(), UtxoError> {
    if fee > params.fee_ceiling {
        return Err(UtxoError::FeeCeiling {
            fee,
            ceiling: params.fee_ceiling,
            chain: params.chain,
        });
    }
    Ok(())
}

pub(crate) fn check_relay_floor(
    params: &UtxoParams,
    rate: FeeRate,
    floor: FeeRate,
) -> Result<(), UtxoError> {
    if rate < floor {
        return Err(UtxoError::BelowRelayFloor { rate, floor, unit: params.fee_rate_unit });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{
        BITCOIN, LITECOIN, ONE_PER_VB, TEN_PER_VB, bitcoin_scene, litecoin_scene,
    };
    use crate::script::UtxoScript;
    use crate::test_util::{auction, kwu, units};
    use crate::weight::predict_weight;

    fn normal_rate(params: &UtxoParams, buckets: &[HistogramBucket]) -> Option<FeeRate> {
        let [_, normal, _] = auction(params).target_blocks;
        rate_from_histogram(normal, buckets)
    }

    const fn bucket(sat_per_vb: u64, vsize: u64) -> HistogramBucket {
        HistogramBucket { fee_rate: kwu(sat_per_vb * 250), vsize }
    }

    #[test]
    fn a_fee_rounds_up_so_any_nonzero_rate_pays_something() {
        assert_eq!(fee_for(ONE_PER_VB, Weight::from_wu(561)), units(141));
        assert_eq!(fee_for(ONE_PER_VB, Weight::from_wu(564)), units(141));
        assert_eq!(
            fee_for(kwu(1), Weight::from_wu(4)),
            units(1),
            "any nonzero rate pays something"
        );
        assert_eq!(fee_for(FeeRate::ZERO, Weight::from_wu(4_000)), Amount::ZERO);
    }

    #[test]
    fn an_achieved_rate_rounds_down_so_a_preview_never_overstates_it() {
        assert_eq!(rate_for(units(141), Weight::from_wu(564)), ONE_PER_VB);
        assert_eq!(rate_for(units(281), Weight::from_wu(564)).format_sat_per_vb(), "1.992");
        assert_eq!(rate_for(Amount::ZERO, Weight::ZERO), FeeRate::ZERO);
    }

    #[test]
    fn the_rate_that_pays_a_floor_actually_pays_it() {
        for wu in [230, 561, 564, 1_000, 40_000] {
            for floor in [1, 141, 500, 12_345] {
                let weight = Weight::from_wu(wu);
                let rate = rate_that_pays(units(floor), weight).unwrap();
                assert!(
                    fee_for(rate, weight) >= units(floor),
                    "{wu} wu at a floor of {floor} produced {rate:?}"
                );
                if rate.sat_per_kwu() > 0 {
                    let lower = kwu(rate.sat_per_kwu() - 1);
                    assert!(
                        fee_for(lower, weight) < units(floor),
                        "{wu} wu at a floor of {floor}: {lower:?} would also have done"
                    );
                }
            }
        }
    }

    #[test]
    fn the_histogram_reads_the_rate_that_clears_the_chains_target() {
        let buckets = [
            bucket(50, 1_000_000),
            bucket(20, 1_000_000),
            bucket(10, 1_000_000),
            bucket(5, 1_000_000),
            bucket(2, 1_000_000),
            bucket(1, 1_000_000),
        ];
        assert_eq!(normal_rate(&BITCOIN, &buckets), Some(kwu(6 * 250)));
        assert_eq!(normal_rate(&LITECOIN, &buckets), Some(kwu(250)));

        let [slow, _, fast] = auction(&BITCOIN).target_blocks;
        assert_eq!(rate_from_histogram(slow, &buckets), Some(kwu(250)));
        assert_eq!(rate_from_histogram(fast, &buckets), Some(kwu(21 * 250)));
    }

    /// The buckets and the rates are from `test_depth_target_to_fee` in Electrum's
    /// `tests/test_fee_policy.py`.
    #[test]
    fn a_histogram_rate_gets_ahead_of_the_band_that_crosses_the_target() {
        let buckets = [
            bucket(49, 100_110),
            bucket(10, 121_301),
            bucket(6, 153_731),
            bucket(5, 125_872),
            bucket(1, 36_488_810),
        ];
        for (target_vsize, sat_per_vb) in
            [(1_000_000, 2), (500_000, 6), (250_000, 7), (200_000, 11), (100_000, 50)]
        {
            assert_eq!(
                rate_ahead_of(target_vsize, &buckets),
                Some(kwu(sat_per_vb * 250)),
                "{target_vsize}"
            );
        }
        assert_eq!(rate_from_histogram(1, &buckets), Some(kwu(2 * 250)));
    }

    #[test]
    fn a_histogram_out_of_order_has_no_rate_to_offer() {
        let ascending = [bucket(1, 36_488_810), bucket(5, 125_872), bucket(49, 100_110)];
        assert_eq!(normal_rate(&BITCOIN, &ascending), None);
    }

    #[test]
    fn a_mempool_that_fits_inside_the_target_costs_its_cheapest_rate() {
        let buckets = [bucket(9, 10), bucket(3, 10)];
        assert_eq!(normal_rate(&BITCOIN, &buckets), Some(kwu(3 * 250)));
    }

    #[test]
    fn an_empty_histogram_has_no_rate_to_offer() {
        assert_eq!(normal_rate(&BITCOIN, &[]), None);
    }

    #[test]
    fn a_rate_at_the_floor_passes_and_one_below_it_is_refused() {
        check_relay_floor(&BITCOIN, kwu(250), kwu(250)).unwrap();
        assert!(matches!(
            check_relay_floor(&BITCOIN, kwu(249), kwu(250)),
            Err(UtxoError::BelowRelayFloor { .. })
        ));
    }

    #[test]
    fn the_change_floor_is_the_dust_threshold_or_what_spending_change_costs() {
        let scene = bitcoin_scene();
        let change = scene.ours.script();
        let dust = scene.params.dust_threshold(change.script_pubkey());
        assert_eq!(dust, units(294));

        let low = change_floor(&scene.params, ONE_PER_VB, change);
        assert_eq!(low, dust);

        let high = change_floor(&scene.params, TEN_PER_VB, change);
        assert_eq!(high, units(681));

        assert_eq!(cost_of_change(TEN_PER_VB, ONE_PER_VB, change), units(378));
    }

    #[test]
    fn litecoin_holds_change_to_a_ten_times_higher_floor() {
        let btc = bitcoin_scene();
        let ltc = litecoin_scene();
        let btc_floor = change_floor(&btc.params, ONE_PER_VB, btc.ours.script());
        let ltc_floor = change_floor(&ltc.params, ONE_PER_VB, ltc.ours.script());
        assert_eq!(btc_floor, units(294));
        assert_eq!(ltc_floor, units(2_940));
    }

    #[test]
    fn the_replacement_floor_follows_rule_four() {
        let weight = Weight::from_wu(564);
        let floor = replacement_floor(BITCOIN.incremental_relay_fee, units(1_000), weight);
        assert_eq!(floor, units(1_000 + 15));

        assert_eq!(replacement_floor(kwu(2_500), units(1_000), weight), units(1_000 + 1_410));
    }

    #[test]
    fn the_absolute_fee_ceiling_is_the_tables_own() {
        check_fee_ceiling(&BITCOIN, units(10_000_000)).unwrap();
        assert!(matches!(
            check_fee_ceiling(&BITCOIN, units(10_000_001)),
            Err(UtxoError::FeeCeiling { .. })
        ));
        let raised = UtxoParams { fee_ceiling: units(11_000_000), ..*BITCOIN };
        check_fee_ceiling(&raised, units(10_000_001)).unwrap();
    }

    #[test]
    fn a_fee_and_a_rate_round_trip_through_a_weight() {
        let weight =
            predict_weight([UtxoScript::P2wpkh], [bitcoin_scene().theirs.script().script_pubkey()]);
        for rate in [ONE_PER_VB, TEN_PER_VB, kwu(1), kwu(37_500)] {
            let fee = fee_for(rate, weight);
            let back = rate_for(fee, weight);
            assert!(back >= rate, "{back:?} must not fall below {rate:?}");
            let charged = fee_for(back, weight);
            assert!(charged <= fee, "{charged} must not exceed {fee}");
        }
    }

    mod fee_rate {
        use serde::Deserialize;

        use super::*;

        const FEE_RATE: &str = include_str!("../tests/vectors/fee_rate.json");

        #[derive(Deserialize)]
        struct File {
            fee: Vec<Fee>,
            rate: Vec<Rate>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fee {
            sat_per_kwu: u64,
            weight_wu: u64,
            vsize: u64,
            #[serde(rename = "fee")]
            expected: u64,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Rate {
            fee: u64,
            weight_wu: u64,
            sat_per_kwu: u64,
            sat_per_vb: String,
        }

        #[test]
        fn the_fee_and_the_achieved_rate_match_every_recorded_case() {
            let file: File = serde_json::from_str(FEE_RATE).unwrap();
            for case in &file.fee {
                let weight = Weight::from_wu(case.weight_wu);
                assert_eq!(weight.to_vbytes_ceil(), case.vsize, "{}", case.weight_wu);
                let fee = fee_for(FeeRate::from_sat_per_kwu(case.sat_per_kwu), weight);
                assert_eq!(fee.base_units(), u128::from(case.expected), "{}", case.sat_per_kwu);
            }
            for case in &file.rate {
                let rate = rate_for(Amount::from(case.fee), Weight::from_wu(case.weight_wu));
                assert_eq!(rate.sat_per_kwu(), case.sat_per_kwu, "{}", case.fee);
                assert_eq!(rate.format_sat_per_vb(), case.sat_per_vb, "{}", case.fee);
            }
        }
    }
}
