use std::sync::Arc;
use std::time::Duration;

use jelly_core::{Amount, ChainAdapter as _, FeeLevel, FeeSelection, TxRequest};
use jelly_monero::test_util::estimated_fee;
use monero_interface::FeeRate;
use monero_wallet::transaction::Transaction;
use serde::Deserialize;

use crate::common::{Harness, RATES, row};

fn at(mut request: TxRequest, level: FeeLevel) -> TxRequest {
    request.fee = FeeSelection::Level { level };
    request
}

/// The fake's ladder never runs `with_normal`, so each level pays the tier at its own
/// position.
fn rate(level: FeeLevel) -> FeeRate {
    let index =
        FeeLevel::ALL.iter().position(|each| *each == level).expect("every level is listed");
    FeeRate::new(RATES[index], 1).expect("the fake's rates are not zero")
}

#[tokio::test]
async fn each_level_is_priced_on_its_own_and_faster_ones_cost_more() {
    let harness = Harness::new().await;
    let mut fees = Vec::new();
    for level in FeeLevel::ALL {
        let quote =
            harness.adapter.quote_fee(&at(harness.request(Some(1_000)), level)).await.unwrap();
        assert_eq!(
            quote.levels.iter().find(|row| row.level == level).map(|row| row.fee),
            Some(quote.fee),
            "{level}"
        );
        fees.push(quote.fee);
    }
    assert!(fees.windows(2).all(|pair| pair[0] < pair[1]), "{fees:?}");
}

#[tokio::test]
async fn every_level_comes_from_one_round_trip_until_the_window_closes() {
    let harness = Harness::new().await;
    let before = harness.node.fee_calls();
    for level in FeeLevel::ALL {
        harness.adapter.quote_fee(&at(harness.request(Some(1_000)), level)).await.unwrap();
    }
    harness.adapter.quote_fee(&harness.request(Some(2_000))).await.unwrap();
    assert_eq!(
        harness.node.fee_calls() - before,
        1,
        "every level comes from one answer, reused inside its window"
    );

    harness.clock.advance(Duration::from_secs(121));
    harness.adapter.quote_fee(&harness.request(Some(1_000))).await.unwrap();
    assert_eq!(harness.node.fee_calls() - before, 2, "the window closed");
}

#[tokio::test]
async fn a_quote_counts_the_inputs_the_build_will_actually_spend() {
    let harness = Harness::new().await;
    let request = harness.request(Some(1_000));
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    let preview = harness.adapter.build_tx(&request).await.unwrap().preview;

    assert_eq!(harness.outputs.len(), 2, "the wallet holds more than this payment needs");
    assert_eq!(row(&preview.details, "Inputs"), Some("1"));
    assert_eq!(quote.fee, estimated_fee(rate(FeeLevel::Normal), 1));
    assert_eq!(quote.custom, Some(FeeSelection::Rate { rate: String::from("4") }));
}

#[tokio::test]
async fn a_sweep_is_quoted_against_every_unlocked_output() {
    let harness = Harness::new().await;
    let request = harness.request(None);
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    let preview = harness.adapter.build_tx(&request).await.unwrap().preview;

    assert_eq!(row(&preview.details, "Inputs"), Some("2"));
    assert_eq!(quote.fee, estimated_fee(rate(FeeLevel::Normal), 2));
}

#[tokio::test]
async fn a_sweep_quote_names_what_is_left_after_its_fee() {
    let harness = Harness::new().await;
    let quote = harness.adapter.quote_fee(&harness.request(None)).await.unwrap();
    let held = Amount::from_base_units(
        harness.outputs.iter().map(|output| u128::from(output.commitment().amount)).sum(),
    );
    assert_eq!(quote.max_amount, held.checked_sub(quote.fee));

    let fixed = harness.adapter.quote_fee(&harness.request(Some(1_000))).await.unwrap();
    assert_eq!(fixed.max_amount, None);
}

#[tokio::test]
async fn a_custom_rate_is_quoted_and_built_as_given_and_refused_below_the_slow_rate() {
    let harness = Harness::new().await;
    let mut request = harness.request(Some(1_000));
    request.fee = FeeSelection::Rate { rate: String::from("3") };
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.custom, Some(request.fee.clone()));
    assert_eq!(quote.fee, estimated_fee(FeeRate::new(3, 1).unwrap(), 1));
    assert_eq!(quote.levels.len(), FeeLevel::ALL.len(), "the levels are priced beside it");

    let preview = harness.adapter.build_tx(&request).await.unwrap().preview;
    assert_eq!(row(&preview.details, "Fee rate"), Some("3 piconero/B"));
    assert_eq!(row(&preview.details, "Priority"), None, "a custom rate pays no priority");

    request.fee = FeeSelection::Rate { rate: String::from("0") };
    let error = harness.adapter.quote_fee(&request).await.expect_err("below the slow rate");
    assert_eq!(
        error.to_string(),
        "The fee rate of 0 piconero/B is below the network minimum of 1 piconero/B."
    );
}

#[tokio::test]
async fn a_level_too_dear_for_one_coin_is_quoted_with_two() {
    let harness = Harness::new().await;
    // A coin of 10,000 covers 5,000 and the 1,536 of the slow level, but not the 6,144 of the
    // normal one.
    let quote = harness.adapter.quote_fee(&harness.request(Some(5_000))).await.unwrap();
    let fee_at = |level: FeeLevel| {
        quote.levels.iter().find(|row| row.level == level).map(|row| row.fee).unwrap()
    };
    assert_eq!(fee_at(FeeLevel::Slow), estimated_fee(rate(FeeLevel::Slow), 1));
    assert_eq!(fee_at(FeeLevel::Normal), estimated_fee(rate(FeeLevel::Normal), 2));
    assert_eq!(quote.fee, fee_at(FeeLevel::Normal));
}

#[derive(Deserialize)]
struct Mainnet {
    transaction: String,
}

/// The estimate, the weight, and the fee of a transaction with `inputs` inputs.
fn priced(raw: &[u8], inputs: usize) -> (u128, u64, u128) {
    let transaction = Transaction::read(&mut &*raw).expect("the transaction decodes");
    assert_eq!(transaction.prefix().inputs.len(), inputs, "its inputs");
    let Transaction::V2 { proofs: Some(ref proofs), .. } = transaction else {
        panic!("it carries RingCT proofs");
    };
    let estimate = estimated_fee(FeeRate::new(1, 1).expect("a rate"), inputs).base_units();
    (estimate, transaction.weight() as u64, u128::from(proofs.base.fee))
}

#[tokio::test]
async fn the_fee_paid_is_the_signed_weight_times_the_rate() {
    let mainnet: Mainnet =
        serde_json::from_str(include_str!("../fixtures/mainnet_transaction.json")).unwrap();
    let raw = hex::decode(mainnet.transaction).unwrap();
    assert_eq!(priced(&raw, 1), (1_536, 1_539, 1_539 * 4_000_000));

    let harness = Harness::new().await;
    let normal = rate(FeeLevel::Normal);
    for (amount, inputs) in [(Some(1_000), 1), (None, 2)] {
        let unsigned = harness.adapter.build_tx(&harness.request(amount)).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
        let (estimate, weight, fee) = priced(signed.raw.as_bytes(), inputs);
        assert_eq!(fee, normal.calculate_fee_from_weight(weight), "{inputs} inputs");
        // The low positions of a short chain take fewer bytes than mainnet's.
        let off_by = estimate.abs_diff(u128::from(weight));
        assert!(off_by * 50 <= u128::from(weight), "estimated {estimate} for {weight}");
    }
}

#[tokio::test]
async fn bug_a_slow_fee_read_still_serves_the_quotes_after_it() {
    let harness = Harness::new().await;
    let clock = Arc::clone(&harness.clock);
    harness.node.hook_fees(move || clock.advance(Duration::from_secs(130)));
    for _ in 0..3 {
        harness.adapter.quote_fee(&harness.request(Some(1_000))).await.unwrap();
    }
    assert_eq!(
        harness.node.fee_calls(),
        1,
        "expected a ladder that took 130 seconds to arrive to serve the next two quotes"
    );
}
