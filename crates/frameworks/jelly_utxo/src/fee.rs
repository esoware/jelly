use bitcoin::Weight;
use jelly_core::{Amount, FeeRate};
use jelly_electrum::HistogramBucket;

use crate::error::UtxoError;
use crate::params::{Auction, UtxoParams};
use crate::script::SpendableScript;
use crate::utxo::sum;
use crate::weight;

const KILO: u128 = 1000;

/// A node charges over the integer vsize, so the weight rounds up to a whole virtual
/// byte and the fee rounds up too. Charging the raw weight can land one base unit short
/// of the relay check.
pub(crate) fn fee_for(rate: FeeRate, weight: Weight) -> Amount {
    // Four times a `u64` times a quarter of one fits in a `u128`.
    let per_kvb = u128::from(rate.sat_per_kwu()) * u128::from(Weight::WITNESS_SCALE_FACTOR);
    Amount::from_base_units((per_kvb * u128::from(weight::vsize(weight))).div_ceil(KILO))
}

/// Rounds down so a preview never claims more than was paid.
pub(crate) fn rate_for(fee: Amount, weight: Weight) -> FeeRate {
    let vsize = u128::from(weight::vsize(weight));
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
    let charged_wu = u128::from(weight::vsize(weight)) * u128::from(Weight::WITNESS_SCALE_FACTOR);
    if charged_wu == 0 || floor.is_zero() {
        return Ok(FeeRate::ZERO);
    }
    let per_kwu = (floor.base_units() - 1) * KILO / charged_wu + 1;
    u64::try_from(per_kwu)
        .map(FeeRate::from_sat_per_kwu)
        .map_err(|_| UtxoError::overflow("a replacement fee rate"))
}

/// Expects buckets in descending rate order, as Electrum serves them.
pub(crate) fn rate_from_histogram(
    auction: &Auction,
    target_blocks: u16,
    buckets: &[HistogramBucket],
) -> Option<FeeRate> {
    let lowest = buckets.last()?.fee_rate;
    let target = u64::from(target_blocks) * auction.block_vsize;
    let mut cumulative = 0u64;
    for bucket in buckets {
        cumulative = cumulative.saturating_add(bucket.vsize);
        if cumulative >= target {
            return Some(bucket.fee_rate);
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
    params: &UtxoParams,
    evicted_fee: Amount,
    replacement_weight: Weight,
) -> Amount {
    sum([evicted_fee, fee_for(params.incremental_relay_fee, replacement_weight)])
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
    use serde_json::Value;

    use super::*;
    use crate::fixtures::{ONE_PER_VB, TEN_PER_VB, bitcoin_scene, kwu, litecoin_scene};
    use crate::params::FeeMarket;
    use crate::script::UtxoScript;
    use crate::test_util::{BITCOIN, LITECOIN};
    use crate::utxo::units;
    use crate::weight::{input_weight, output_weight, predict_weight, vsize};

    const LITECOIN_FEE_RATES: &str = include_str!("../tests/vectors/litecoin/fee_rates.json");

    fn auction(params: &UtxoParams) -> Auction {
        match params.fee_market {
            FeeMarket::Auction(auction) => auction,
            FeeMarket::Flat => panic!("{} has a flat fee market", params.chain),
        }
    }

    fn normal_rate(params: &UtxoParams, buckets: &[HistogramBucket]) -> Option<FeeRate> {
        let market = auction(params);
        let [_, normal, _] = market.target_blocks;
        rate_from_histogram(&market, normal, buckets)
    }

    fn number(value: &Value, key: &str) -> u64 {
        value[key].as_u64().unwrap()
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
        assert_eq!(normal_rate(&BITCOIN, &buckets), Some(kwu(10 * 250)));
        assert_eq!(normal_rate(&LITECOIN, &buckets), Some(kwu(250)));

        let market = auction(&BITCOIN);
        let [slow, _, fast] = market.target_blocks;
        assert_eq!(rate_from_histogram(&market, slow, &buckets), Some(kwu(250)));
        assert_eq!(rate_from_histogram(&market, fast, &buckets), Some(kwu(50 * 250)));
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
    fn a_rate_below_the_floor_is_refused_in_the_chains_own_unit() {
        let refused =
            |params| check_relay_floor(params, kwu(125), kwu(250)).unwrap_err().to_string();
        assert_eq!(
            refused(&BITCOIN),
            "The fee rate of 0.5 sat/vB is below the network minimum of 1 sat/vB."
        );
        assert_eq!(
            refused(&LITECOIN),
            "The fee rate of 0.5 lit/vB is below the network minimum of 1 lit/vB."
        );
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
        assert!(high > dust, "{high} must exceed {dust}");
        assert_eq!(
            Some(high),
            fee_for(TEN_PER_VB, input_weight(change.kind())).checked_add(units(1)),
            "the creation fee is already paid out of the change, so it is not counted again"
        );

        let cost = cost_of_change(TEN_PER_VB, TEN_PER_VB, change);
        let expected = fee_for(TEN_PER_VB, output_weight(change.script_pubkey()))
            .checked_add(fee_for(TEN_PER_VB, input_weight(change.kind())));
        assert_eq!(Some(cost), expected);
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
        let floor = replacement_floor(&BITCOIN, units(1_000), weight);
        assert_eq!(floor, units(1_000 + 15));
        assert!(floor > units(1_000), "rule 4 needs a strictly higher fee");

        let raised = BITCOIN.with_incremental_relay_fee(Some(kwu(2_500)));
        assert_eq!(replacement_floor(&raised, units(1_000), weight), units(1_000 + 1_410));
    }

    #[test]
    fn the_absolute_fee_ceiling_is_the_tables_own() {
        assert_eq!(BITCOIN.fee_ceiling, units(2_000_000));
        check_fee_ceiling(&BITCOIN, units(2_000_000)).unwrap();
        assert!(matches!(
            check_fee_ceiling(&BITCOIN, units(2_000_001)),
            Err(UtxoError::FeeCeiling { .. })
        ));
        let raised = UtxoParams { fee_ceiling: units(3_000_000), ..BITCOIN };
        check_fee_ceiling(&raised, units(2_000_001)).unwrap();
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
        assert!(vsize(weight) > 0);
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
                assert_eq!(vsize(weight), case.vsize, "{}", case.weight_wu);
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

    #[test]
    fn a_weight_rounds_up_to_whole_virtual_bytes_before_it_is_charged() {
        assert_eq!(
            fee_for(FeeRate::from_sat_per_kwu(750), Weight::from_wu(250)),
            Amount::from_base_units(189)
        );
    }

    #[test]
    fn the_litecoin_histogram_clears_at_its_target_and_differs_under_bitcoins() {
        let file: Value = serde_json::from_str(LITECOIN_FEE_RATES).unwrap();
        let histogram = &file["histogram"];
        let buckets: Vec<HistogramBucket> =
            serde_json::from_value(histogram["buckets"].clone()).unwrap();
        assert_eq!(normal_rate(&LITECOIN, &buckets), Some(kwu(number(histogram, "rawKwu"))));
        assert_eq!(
            normal_rate(&BITCOIN, &buckets),
            Some(kwu(number(histogram, "bitcoinRawKwu"))),
            "the same buckets against Bitcoin's three-block target"
        );
    }
}
