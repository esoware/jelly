use jelly_core::{Amount, DecimalError, FeeRate};
use proptest::{prelude::*, test_runner::RngSeed};

const U64_MAX: u128 = u64::MAX as u128;
const U64_MAX_PLUS_ONE: u128 = U64_MAX + 1;

const PROPERTY_SEED: u64 = 20_261_021;

const FORMAT: [(u128, u8, &str); 25] = [
    (0, 0, "0"),
    (0, 8, "0"),
    (0, 18, "0"),
    (1, 0, "1"),
    (1, 6, "0.000001"),
    (1, 8, "0.00000001"),
    (1, 9, "0.000000001"),
    (1, 12, "0.000000000001"),
    (1, 18, "0.000000000000000001"),
    (100_000_000, 8, "1"),
    (120_000_000, 8, "1.2"),
    (1_200_000_000, 8, "12"),
    (1_050_000, 6, "1.05"),
    (1_000_000, 6, "1"),
    (1_500_000, 6, "1.5"),
    (1_000_000_000, 9, "1"),
    (1_000_000_000_000, 12, "1"),
    (1_000_000_000_000_000_000, 18, "1"),
    (1_230_000_000_000_000_000, 18, "1.23"),
    (U64_MAX, 0, "18446744073709551615"),
    (U64_MAX, 8, "184467440737.09551615"),
    (U64_MAX_PLUS_ONE, 8, "184467440737.09551616"),
    (u128::MAX, 0, "340282366920938463463374607431768211455"),
    (u128::MAX, 18, "340282366920938463463.374607431768211455"),
    (u128::MAX, 38, "3.40282366920938463463374607431768211455"),
];

const PARSE_OK: [(&str, u8, u128); 15] = [
    ("0", 0, 0),
    ("0", 8, 0),
    ("1", 0, 1),
    ("1", 8, 100_000_000),
    ("1.2", 8, 120_000_000),
    ("0.00000001", 8, 1),
    ("0.000001", 6, 1),
    ("0.000000001", 9, 1),
    ("0.000000000001", 12, 1),
    ("1.230", 18, 1_230_000_000_000_000_000),
    ("000001", 0, 1),
    ("184467440737.09551615", 8, U64_MAX),
    ("184467440737.09551616", 8, U64_MAX_PLUS_ONE),
    ("340282366920938463463374607431768211455", 0, u128::MAX),
    ("3.40282366920938463463374607431768211455", 38, u128::MAX),
];

const PARSE_ERR: [(&str, u8, DecimalError); 19] = [
    ("", 8, DecimalError::Empty),
    ("+1", 8, DecimalError::InvalidDigit { position: 0 }),
    ("-1", 8, DecimalError::InvalidDigit { position: 0 }),
    (" 1", 8, DecimalError::InvalidDigit { position: 0 }),
    ("1 ", 8, DecimalError::InvalidDigit { position: 1 }),
    ("1a", 8, DecimalError::InvalidDigit { position: 1 }),
    ("1_000", 8, DecimalError::InvalidDigit { position: 1 }),
    ("1e8", 8, DecimalError::InvalidDigit { position: 1 }),
    ("1,5", 8, DecimalError::InvalidDigit { position: 1 }),
    ("1\u{660}", 8, DecimalError::InvalidDigit { position: 1 }),
    ("1.2.3", 8, DecimalError::MultipleDecimalPoints),
    (".", 8, DecimalError::MissingDigits),
    ("1.", 8, DecimalError::MissingDigits),
    (".5", 8, DecimalError::MissingDigits),
    ("0.000000001", 8, DecimalError::TooPrecise { max: 8, got: 9 }),
    ("1.0000001", 6, DecimalError::TooPrecise { max: 6, got: 7 }),
    ("0.1", 0, DecimalError::TooPrecise { max: 0, got: 1 }),
    ("340282366920938463463374607431768211456", 0, DecimalError::Overflow),
    ("3.40282366920938463463374607431768211456", 38, DecimalError::Overflow),
];

mod vectors {
    use super::{Amount, FORMAT, PARSE_ERR, PARSE_OK};

    #[test]
    fn format_matches_every_vector() {
        for (base_units, decimals, text) in FORMAT {
            assert_eq!(
                Amount::from_base_units(base_units).format(decimals),
                text,
                "format {base_units} at {decimals} decimals"
            );
        }
    }

    #[test]
    fn parse_matches_every_accepted_vector() {
        for (text, decimals, base_units) in PARSE_OK {
            assert_eq!(
                Amount::parse(text, decimals),
                Ok(Amount::from_base_units(base_units)),
                "parse {text} at {decimals} decimals"
            );
        }
    }

    #[test]
    fn parse_rejects_every_rejected_vector_for_the_stated_reason() {
        for (text, decimals, error) in PARSE_ERR {
            assert_eq!(
                Amount::parse(text, decimals),
                Err(error),
                "parse {text} at {decimals} decimals"
            );
        }
    }
}

mod serde_shape {
    use super::{Amount, U64_MAX, U64_MAX_PLUS_ONE};
    use crate::common::json;

    #[test]
    fn every_amount_is_a_quoted_decimal_string() {
        for units in [0u128, 1, U64_MAX, U64_MAX_PLUS_ONE, u128::MAX] {
            let text = json(&Amount::from_base_units(units));
            assert_eq!(text, format!("\"{units}\""));
            let back: Amount = serde_json::from_str(&text).expect("deserialize");
            assert_eq!(back, Amount::from_base_units(units));
        }
    }

    #[test]
    fn a_bare_number_is_not_an_amount() {
        serde_json::from_str::<Amount>("1").unwrap_err();
        serde_json::from_str::<Amount>("1.5").unwrap_err();
        serde_json::from_str::<Amount>("null").unwrap_err();
    }

    #[test]
    fn a_string_that_is_not_whole_base_units_is_not_an_amount() {
        serde_json::from_str::<Amount>("\"1.5\"").unwrap_err();
        serde_json::from_str::<Amount>("\"-1\"").unwrap_err();
        serde_json::from_str::<Amount>("\"\"").unwrap_err();
    }

    #[test]
    fn display_is_base_units_which_is_the_wire_form() {
        assert_eq!(Amount::from(100_000_000u64).to_string(), "100000000");
        assert_eq!(Amount::from(u64::MAX).base_units(), U64_MAX);
        assert_eq!(Amount::MAX.to_string(), u128::MAX.to_string());
    }
}

mod arithmetic {
    use std::iter;

    use super::Amount;

    #[test]
    fn checked_add_reports_overflow_instead_of_wrapping() {
        assert_eq!(Amount::MAX.checked_add(Amount::from_base_units(1)), None);
        assert_eq!(
            Amount::from_base_units(2).checked_add(Amount::from_base_units(3)),
            Some(Amount::from_base_units(5))
        );
    }

    #[test]
    fn checked_sub_reports_underflow_and_saturating_sub_does_not() {
        let two = Amount::from_base_units(2);
        let three = Amount::from_base_units(3);
        assert_eq!(two.checked_sub(three), None);
        assert_eq!(two.saturating_sub(three), Amount::ZERO);
        assert_eq!(three.checked_sub(two), Some(Amount::from_base_units(1)));
    }

    #[test]
    fn checked_sum_starts_at_zero_and_reports_overflow() {
        let total = Amount::checked_sum([
            Amount::from_base_units(1),
            Amount::from_base_units(2),
            Amount::from_base_units(3),
        ]);
        assert_eq!(total, Some(Amount::from_base_units(6)));
        assert_eq!(Amount::checked_sum(iter::empty()), Some(Amount::ZERO));
        assert_eq!(Amount::checked_sum([Amount::MAX, Amount::from_base_units(1)]), None);
    }
}

mod fee_rate {
    use super::{DecimalError, FeeRate};

    #[test]
    fn one_sat_per_vb_is_exactly_250_sat_per_kwu() {
        assert_eq!(FeeRate::parse_sat_per_vb("1"), Ok(FeeRate::from_sat_per_kwu(250)));
        assert_eq!(FeeRate::parse_sat_per_vb("0"), Ok(FeeRate::ZERO));
        assert_eq!(FeeRate::from_sat_per_kwu(250).format_sat_per_vb(), "1");
    }

    #[test]
    fn the_smallest_exact_step_is_four_thousandths() {
        let cases = [
            (1u64, "0.004"),
            (2, "0.008"),
            (10, "0.04"),
            (125, "0.5"),
            (250, "1"),
            (251, "1.004"),
            (2500, "10"),
        ];
        for (kwu, text) in cases {
            assert_eq!(FeeRate::from_sat_per_kwu(kwu).format_sat_per_vb(), text);
            assert_eq!(FeeRate::parse_sat_per_vb(text), Ok(FeeRate::from_sat_per_kwu(kwu)));
        }
    }

    #[test]
    fn a_rate_between_two_steps_rounds_up_so_it_never_underpays() {
        assert_eq!(FeeRate::parse_sat_per_vb("0.001"), Ok(FeeRate::from_sat_per_kwu(1)));
        assert_eq!(FeeRate::parse_sat_per_vb("0.003"), Ok(FeeRate::from_sat_per_kwu(1)));
        assert_eq!(FeeRate::parse_sat_per_vb("0.005"), Ok(FeeRate::from_sat_per_kwu(2)));
    }

    #[test]
    fn a_fourth_fraction_digit_is_not_exact_and_is_refused() {
        assert_eq!(
            FeeRate::parse_sat_per_vb("1.0004"),
            Err(DecimalError::TooPrecise { max: 3, got: 4 })
        );
    }

    #[test]
    fn the_same_shape_rules_apply_as_to_amount() {
        assert_eq!(FeeRate::parse_sat_per_vb(""), Err(DecimalError::Empty));
        assert_eq!(FeeRate::parse_sat_per_vb("1.2.3"), Err(DecimalError::MultipleDecimalPoints));
        assert_eq!(FeeRate::parse_sat_per_vb("1."), Err(DecimalError::MissingDigits));
        assert_eq!(
            FeeRate::parse_sat_per_vb("1e3"),
            Err(DecimalError::InvalidDigit { position: 1 })
        );
        assert_eq!(FeeRate::parse_sat_per_vb("100000000000000000000"), Err(DecimalError::Overflow));
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(PROPERTY_SEED),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_amount_survives_a_decimal_round_trip(units: u128, decimals in 0u8..=38) {
        let amount = Amount::from_base_units(units);
        let text = amount.format(decimals);
        prop_assert_eq!(Amount::parse(&text, decimals), Ok(amount));
    }

    #[test]
    fn parsing_arbitrary_text_never_panics(text: String, decimals in 0u8..=38) {
        let _ = Amount::parse(&text, decimals);
        let _ = FeeRate::parse_sat_per_vb(&text);
    }

    #[test]
    fn every_fee_rate_survives_a_sat_per_vb_round_trip(kwu: u64) {
        let rate = FeeRate::from_sat_per_kwu(kwu);
        let text = rate.format_sat_per_vb();
        prop_assert_eq!(FeeRate::parse_sat_per_vb(&text), Ok(rate));
    }
}
