use std::cmp::Reverse;
use std::slice::from_ref;

use bitcoin::{Script, Weight};
use jelly_core::{Amount, FeeRate, SendAmount, wire_enum};

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::script::SpendableScript;
use crate::utxo::{Utxo, milli, sum};
use crate::{fee, weight};

const MAX_BNB_ROUNDS: usize = 100_000;

wire_enum! {
    pub(crate) enum Strategy {
        Changeless => "changeless",
        LowestWaste => "lowest_waste",
        Drain => "drain",
        Replacement => "replacement",
        ChildPaysForParent => "child_pays_for_parent",
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SelectionRequest<'a> {
    pub(crate) amount: SendAmount,
    pub(crate) fee_rate: FeeRate,
    pub(crate) long_term_fee_rate: FeeRate,
    pub(crate) recipient_script_pubkey: &'a Script,
    /// The first source, since Jelly has no change keychain.
    pub(crate) change_script: &'a SpendableScript,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) inputs: Vec<Utxo>,
    pub(crate) recipient_value: Amount,
    pub(crate) change: Option<Amount>,
    /// Leftover paid to the miner. Included in `fee`.
    pub(crate) donated: Amount,
    pub(crate) fee: Amount,
    pub(crate) weight: Weight,
    pub(crate) strategy: Strategy,
    pub(crate) left_out: LeftOut,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub(crate) unconfirmed: Amount,
    pub(crate) overflow_count: usize,
    pub(crate) overflow: Amount,
}

impl Selection {
    #[cfg(test)]
    fn input_total(&self) -> Amount {
        Utxo::total(&self.inputs)
    }

    #[cfg(test)]
    fn output_total(&self) -> Amount {
        sum([self.recipient_value, self.change.unwrap_or(Amount::ZERO)])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Eligible {
    Confirmed,
    Trusted,
}

/// Confirmation doesn't affect the order. [`select_coins`] tries confirmed coins alone
/// first, and sorting a large mempool coin behind many small confirmed ones could make
/// every set that reaches it too heavy.
pub(crate) fn ordered_candidates(coins: &[Utxo], rate: FeeRate, eligible: Eligible) -> Vec<Utxo> {
    let mut candidates: Vec<Utxo> = coins
        .iter()
        .filter(|coin| match eligible {
            Eligible::Confirmed => coin.is_confirmed(),
            Eligible::Trusted => coin.is_trusted(),
        })
        .filter(|coin| coin.effective_milli(rate) > 0)
        .cloned()
        .collect();
    candidates.sort_by_key(|coin| (Reverse(coin.effective_milli(rate)), coin.outpoint()));
    candidates
}

/// Unconfirmed change joins only when confirmed coins can't pay, because it carries
/// reorg risk and a BIP-125 replacement can't add it later.
pub(crate) fn select_coins(
    params: &UtxoParams,
    request: &SelectionRequest<'_>,
    coins: &[Utxo],
) -> Result<Selection, UtxoError> {
    if let SendAmount::Exact { value } = request.amount
        && value > params.max_money
    {
        return Err(UtxoError::AboveMaxMoney {
            value,
            maximum: params.max_money,
            chain: params.chain,
        });
    }
    let unconfirmed = Utxo::total(coins.iter().filter(|coin| !coin.is_trusted()));
    let selected = match request.amount {
        SendAmount::Max => {
            let candidates = ordered_candidates(coins, request.fee_rate, Eligible::Trusted);
            drain(params, request, &candidates, unconfirmed)
        }
        SendAmount::Exact { value: target } => {
            let confirmed = ordered_candidates(coins, request.fee_rate, Eligible::Confirmed);
            from_candidates(params, request, target, &confirmed).or_else(|first| {
                let all = ordered_candidates(coins, request.fee_rate, Eligible::Trusted);
                if all.len() == confirmed.len() {
                    Err(first)
                } else {
                    from_candidates(params, request, target, &all)
                }
            })
        }
    };
    match selected {
        Err(UtxoError::InsufficientFunds { needed, available })
            if !unconfirmed.is_zero() && sum([available, unconfirmed]) >= needed =>
        {
            Err(UtxoError::Unconfirmed { amount: unconfirmed, chain: params.chain })
        }
        other => other,
    }
}

fn from_candidates(
    params: &UtxoParams,
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
) -> Result<Selection, UtxoError> {
    let change_floor = fee::change_floor(params, request.long_term_fee_rate, request.change_script);
    let (count, priced) = fewest(params, request, target, candidates, change_floor)?;
    let cap = weight_cap(params, request, priced.weight);
    if let Some(found) = changeless(request, target, candidates, cap, change_floor) {
        return Ok(found);
    }
    Ok(accumulate(request, target, candidates, count, priced, cap, change_floor))
}

/// The candidates are sorted by effective value, so no smaller set pays.
///
/// With one script kind no lighter set pays either, and mixed kinds only move that bound by the
/// difference between their input weights.
fn fewest(
    params: &UtxoParams,
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
    change_floor: Amount,
) -> Result<(usize, Priced), UtxoError> {
    if price(request, target, candidates, change_floor).is_none() {
        return Err(insufficient(request, target, candidates));
    }
    let mut input_wu = 0;
    let mut too_few = 0;
    for (count, coin) in (1..).zip(candidates) {
        input_wu += coin.input_weight().to_wu();
        if input_wu > params.max_standard_weight.to_wu() {
            break;
        }
        if let Some(found) = price(request, target, &candidates[..count], change_floor) {
            weight::check_standard_weight(params, found.weight, count)?;
            return Ok((count, found));
        }
        too_few = count;
    }
    // Every candidate adds more than its input costs, so apart from rounding a longer
    // run pays whenever a shorter one does.
    let mut count = candidates.len();
    while count - too_few > 1 {
        let middle = too_few.midpoint(count);
        if price(request, target, &candidates[..middle], change_floor).is_some() {
            count = middle;
        } else {
            too_few = middle;
        }
    }
    Err(UtxoError::TooManyInputs { inputs: count })
}

/// Below the long-term rate the waste metric rewards every extra input, so without
/// this cap a low rate could quote many times the fee of a higher one.
fn weight_cap(params: &UtxoParams, request: &SelectionRequest<'_>, lightest: Weight) -> Weight {
    let now_per_kwu = request.fee_rate.sat_per_kwu();
    let later_per_kwu = request.long_term_fee_rate.sat_per_kwu();
    if now_per_kwu >= later_per_kwu {
        return params.max_standard_weight;
    }
    let affordable_wu =
        (lightest.to_wu() * later_per_kwu).checked_div(now_per_kwu).unwrap_or(u64::MAX);
    Weight::from_wu(affordable_wu).min(params.max_standard_weight)
}

fn changeless(
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
    cap: Weight,
    change_floor: Amount,
) -> Option<Selection> {
    let first = candidates.first()?;
    if target.is_zero() {
        return None;
    }
    let rate_per_kwu = i128::from(request.fee_rate.sat_per_kwu());
    let later_per_kwu = i128::from(request.long_term_fee_rate.sat_per_kwu());
    // The first coin's overhead stands in for every selection. That's a few wu off for
    // mixed legacy and segwit inputs, odd P2TR counts, and 253+ inputs, which is fine
    // since `price` re-checks every set the search keeps.
    let overhead_wu = plain_weight(request, from_ref(first)).to_wu() - first.input_weight().to_wu();
    let charged_overhead_wu =
        weight::vsize(Weight::from_wu(overhead_wu)) * Weight::WITNESS_SCALE_FACTOR;

    let target_milli = milli(target) + rate_per_kwu * i128::from(charged_overhead_wu);
    // `price` makes change only from what's left after the change output's own fee,
    // so the window extends past the change floor by that fee.
    let change_output_wu =
        i128::from(weight::output_weight(request.change_script.script_pubkey()).to_wu());
    let limit_milli = milli(change_floor) + rate_per_kwu * change_output_wu;

    let coins: Vec<Modeled> = candidates
        .iter()
        .map(|coin| {
            let input_wu = coin.input_weight().to_wu();
            Modeled {
                effective_milli: coin.effective_milli(request.fee_rate),
                input_wu,
                timing_milli: i128::from(input_wu) * (rate_per_kwu - later_per_kwu),
            }
        })
        .collect();
    let bounds = Bounds {
        target_milli,
        limit_milli,
        max_input_wu: cap.to_wu() - overhead_wu,
        is_rate_high: rate_per_kwu > later_per_kwu,
    };
    search(&coins, &bounds, |picked| {
        let inputs: Vec<Utxo> = picked.iter().map(|&index| candidates[index].clone()).collect();
        let priced = price(request, target, &inputs, change_floor)?;
        if priced.change.is_some() || priced.weight > cap {
            return None;
        }
        Some(Selection {
            inputs,
            recipient_value: target,
            change: None,
            donated: priced.donated,
            fee: priced.fee,
            weight: priced.weight,
            strategy: Strategy::Changeless,
            left_out: LeftOut::default(),
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Modeled {
    effective_milli: i128,
    input_wu: u64,
    timing_milli: i128,
}

#[derive(Debug)]
struct Bounds {
    target_milli: i128,
    limit_milli: i128,
    max_input_wu: u64,
    /// Above the long-term rate every input adds waste, so a partial selection already
    /// worse than the best can be abandoned.
    is_rate_high: bool,
}

/// After Bitcoin Core's `SelectCoinsBnB`. The model only sums effective values, so
/// `settle` checks each set against [`price`].
fn search(
    coins: &[Modeled],
    bounds: &Bounds,
    mut settle: impl FnMut(&[usize]) -> Option<Selection>,
) -> Option<Selection> {
    let mut available_milli: i128 = coins.iter().map(|coin| coin.effective_milli).sum();
    let mut selected: Vec<usize> = Vec::new();
    let mut value_milli = 0;
    let mut input_wu = 0;
    let mut timing_milli = 0;
    let mut best: Option<(i128, Selection)> = None;
    let mut index = 0;
    for _ in 0..MAX_BNB_ROUNDS {
        let excess_milli = value_milli - bounds.target_milli;
        let is_wasteful =
            bounds.is_rate_high && best.as_ref().is_some_and(|(least, _)| timing_milli > *least);
        let should_backtrack = if excess_milli + available_milli < 0
            || excess_milli >= bounds.limit_milli
            || input_wu > bounds.max_input_wu
            || is_wasteful
        {
            true
        } else if excess_milli >= 0 {
            let waste_milli = timing_milli + excess_milli;
            if best.as_ref().is_none_or(|(least, _)| waste_milli < *least)
                && let Some(settled) = settle(&selected)
            {
                best = Some((waste_milli, settled));
            }
            true
        } else {
            false
        };

        if should_backtrack {
            let Some(last) = selected.pop() else { break };
            let coin = &coins[last];
            let next = last + 1;
            // The coins considered after `last` are candidates again once it's excluded.
            available_milli +=
                coins[next..index].iter().map(|passed| passed.effective_milli).sum::<i128>();
            value_milli -= coin.effective_milli;
            input_wu -= coin.input_wu;
            timing_milli -= coin.timing_milli;
            index = next;
        } else {
            let Some(coin) = coins.get(index) else { break };
            available_milli -= coin.effective_milli;
            let is_twin_of_excluded =
                index > 0 && selected.last() != Some(&(index - 1)) && coins[index - 1] == *coin;
            if !is_twin_of_excluded {
                selected.push(index);
                value_milli += coin.effective_milli;
                input_wu += coin.input_wu;
                timing_milli += coin.timing_milli;
            }
            index += 1;
        }
    }
    best.map(|(_, selection)| selection)
}

/// An unconfirmed coin is never added just to consolidate, since each one lengthens a
/// mempool chain that relay policy limits.
fn accumulate(
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
    count: usize,
    priced: Priced,
    cap: Weight,
    change_floor: Amount,
) -> Selection {
    let (needed, rest) = candidates.split_at(count);
    let mut inputs = needed.to_vec();
    let mut best = (waste(request, &inputs, &priced), inputs.len(), priced);
    for coin in rest.iter().filter(|coin| coin.is_confirmed()) {
        inputs.push(coin.clone());
        let Some(priced) = price(request, target, &inputs, change_floor) else { continue };
        if priced.weight > cap {
            break;
        }
        let score = waste(request, &inputs, &priced);
        let has_change = priced.change.is_some();
        if score < best.0 {
            best = (score, inputs.len(), priced);
        }
        // From here at this rate every input only adds waste.
        if has_change && request.fee_rate >= request.long_term_fee_rate {
            break;
        }
    }
    let (_, count, priced) = best;
    inputs.truncate(count);
    Selection {
        inputs,
        recipient_value: target,
        change: priced.change,
        donated: priced.donated,
        fee: priced.fee,
        weight: priced.weight,
        strategy: Strategy::LowestWaste,
        left_out: LeftOut::default(),
    }
}

fn insufficient(request: &SelectionRequest<'_>, target: Amount, candidates: &[Utxo]) -> UtxoError {
    let fee = fee::fee_for(request.fee_rate, plain_weight(request, candidates));
    UtxoError::InsufficientFunds { needed: sum([target, fee]), available: Utxo::total(candidates) }
}

fn waste(request: &SelectionRequest<'_>, inputs: &[Utxo], priced: &Priced) -> i128 {
    let input_wu: i128 = inputs.iter().map(|coin| i128::from(coin.input_weight().to_wu())).sum();
    let now_per_kwu = i128::from(request.fee_rate.sat_per_kwu());
    let later_per_kwu = i128::from(request.long_term_fee_rate.sat_per_kwu());
    let timing_milli = input_wu * (now_per_kwu - later_per_kwu);

    let change_term = if priced.change.is_some() {
        fee::cost_of_change(request.fee_rate, request.long_term_fee_rate, request.change_script)
    } else {
        priced.donated
    };
    timing_milli + milli(change_term)
}

struct Priced {
    change: Option<Amount>,
    donated: Amount,
    fee: Amount,
    weight: Weight,
}

fn price(
    request: &SelectionRequest<'_>,
    target: Amount,
    inputs: &[Utxo],
    change_floor: Amount,
) -> Option<Priced> {
    let total = Utxo::total(inputs);

    let with_change = weight::predict_weight(
        inputs.iter().map(Utxo::kind),
        [request.recipient_script_pubkey, request.change_script.script_pubkey()],
    );
    let fee_with_change = fee::fee_for(request.fee_rate, with_change);
    if let Some(change) =
        total.checked_sub(target).and_then(|left| left.checked_sub(fee_with_change))
        && change >= change_floor
    {
        return Some(Priced {
            change: Some(change),
            donated: Amount::ZERO,
            fee: fee_with_change,
            weight: with_change,
        });
    }

    let plain = plain_weight(request, inputs);
    let fee_plain = fee::fee_for(request.fee_rate, plain);
    let donated = total.checked_sub(target)?.checked_sub(fee_plain)?;
    Some(Priced { change: None, donated, fee: sum([fee_plain, donated]), weight: plain })
}

/// Nothing to spend fails the same arithmetic as too little to cover the fee, so
/// there's no separate empty case.
fn drain(
    params: &UtxoParams,
    request: &SelectionRequest<'_>,
    candidates: &[Utxo],
    unconfirmed: Amount,
) -> Result<Selection, UtxoError> {
    let (spent, overflow) = candidates.split_at(fitting(params, request, candidates));
    let total = Utxo::total(spent);
    let weight = plain_weight(request, spent);
    let fee = fee::fee_for(request.fee_rate, weight);
    let paid = total.checked_sub(fee).ok_or_else(|| UtxoError::InsufficientFunds {
        needed: sum([fee, Amount::from_base_units(1)]),
        available: total,
    })?;
    let dust = params.dust_threshold(request.recipient_script_pubkey);
    if paid < dust {
        return Err(UtxoError::Dust { value: paid, threshold: dust, chain: params.chain });
    }
    Ok(Selection {
        inputs: spent.to_vec(),
        recipient_value: paid,
        change: None,
        donated: Amount::ZERO,
        fee,
        weight,
        strategy: Strategy::Drain,
        left_out: LeftOut {
            unconfirmed,
            overflow_count: overflow.len(),
            overflow: Utxo::total(overflow),
        },
    })
}

fn fitting(params: &UtxoParams, request: &SelectionRequest<'_>, candidates: &[Utxo]) -> usize {
    let fits =
        |count: usize| plain_weight(request, &candidates[..count]) <= params.max_standard_weight;
    if fits(candidates.len()) {
        return candidates.len();
    }
    let (mut fitting, mut too_many) = (0, candidates.len());
    while too_many - fitting > 1 {
        let middle = fitting.midpoint(too_many);
        if fits(middle) {
            fitting = middle;
        } else {
            too_many = middle;
        }
    }
    fitting
}

fn plain_weight(request: &SelectionRequest<'_>, inputs: &[Utxo]) -> Weight {
    weight::predict_weight(inputs.iter().map(Utxo::kind), [request.recipient_script_pubkey])
}

#[cfg(test)]
mod tests {
    use jelly_core::ScriptKind;
    use proptest::{prelude::*, test_runner::RngSeed};

    use super::*;
    use crate::fee::{change_floor, fee_for};
    use crate::fixtures::{
        ONE_PER_VB, TEN_PER_VB, bitcoin_scene, confirmed, incoming, litecoin_scene, scene,
        unconfirmed,
    };
    use crate::script::UtxoScript;
    use crate::select::Strategy;
    use crate::test_util::{BITCOIN, units};
    use crate::weight::{input_weight, predict_weight};

    const PROPERTY_SEED: u64 = 20_261_021;

    const FIFTY_PER_VB: FeeRate = FeeRate::from_sat_per_kwu(12_500);

    #[test]
    fn selection_is_deterministic_whatever_order_the_server_listed_the_coins_in() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[40_000, 90_000, 10_000, 60_000]);
        let mut shuffled = coins.clone();
        shuffled.reverse();

        let request = scene.selection(50_000, ONE_PER_VB);
        let first = scene.select(&request, &coins).unwrap();
        let second = scene.select(&request, &shuffled).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn candidates_are_ordered_by_descending_effective_value_then_outpoint() {
        let scene = bitcoin_scene();
        let coins = vec![
            confirmed(&scene.ours, 1, 10_000),
            unconfirmed(&scene.ours, 2, 500_000),
            confirmed(&scene.ours, 3, 90_000),
        ];
        let ordered = ordered_candidates(&coins, ONE_PER_VB, Eligible::Trusted);
        let values: Vec<Amount> = ordered.iter().map(Utxo::value).collect();
        assert_eq!(values, vec![units(500_000), units(90_000), units(10_000)]);

        let confirmed_only = ordered_candidates(&coins, ONE_PER_VB, Eligible::Confirmed);
        assert_eq!(confirmed_only.len(), 2);
        assert!(confirmed_only.iter().all(Utxo::is_confirmed));

        let tied = [confirmed(&scene.ours, 9, 10_000), confirmed(&scene.ours, 8, 10_000)];
        let ordered = ordered_candidates(&tied, ONE_PER_VB, Eligible::Confirmed);
        assert_eq!(
            ordered.iter().map(Utxo::outpoint).collect::<Vec<_>>(),
            [tied[1].outpoint(), tied[0].outpoint()]
        );
    }

    #[test]
    fn a_coin_with_no_positive_effective_value_is_not_a_candidate() {
        let scene = bitcoin_scene();
        let coins = vec![confirmed(&scene.ours, 1, 500)];
        assert!(ordered_candidates(&coins, TEN_PER_VB, Eligible::Trusted).is_empty());
        assert_eq!(ordered_candidates(&coins, ONE_PER_VB, Eligible::Trusted).len(), 1);
    }

    #[test]
    fn confirmed_coins_alone_are_tried_before_any_mempool_coin_is_admitted() {
        let scene = bitcoin_scene();
        let coins = vec![unconfirmed(&scene.ours, 1, 1_000_000), confirmed(&scene.ours, 2, 80_000)];
        let selection = scene.select(&scene.selection(50_000, ONE_PER_VB), &coins).unwrap();
        assert_eq!(selection.inputs.len(), 1);
        assert!(selection.inputs.iter().all(Utxo::is_confirmed), "{:?}", selection.inputs);

        let selection = scene.select(&scene.selection(500_000, ONE_PER_VB), &coins).unwrap();
        assert!(selection.inputs.iter().any(|coin| !coin.is_confirmed()));
    }

    #[test]
    fn a_large_mempool_coin_is_not_stuck_behind_many_small_confirmed_ones() {
        let scene = scene(&BITCOIN, ScriptKind::P2pkh);
        let mut coins = scene.many_coins(700, |_| 1_000);
        coins.push(unconfirmed(&scene.ours, 1, 100_000_000));
        let selection = scene.select(&scene.selection(50_000_000, ONE_PER_VB), &coins).unwrap();
        assert_eq!(selection.inputs.len(), 1, "{:?}", selection.inputs);
        assert!(selection.inputs.iter().all(|coin| !coin.is_confirmed()));
    }

    #[test]
    fn someone_elses_unconfirmed_payment_is_never_spent_and_our_own_change_is() {
        let scene = bitcoin_scene();
        let request = scene.selection(500_000, ONE_PER_VB);
        let theirs = vec![incoming(&scene.ours, 1, 1_000_000)];
        assert!(matches!(scene.select(&request, &theirs), Err(UtxoError::Unconfirmed { .. })));
        let ours = vec![unconfirmed(&scene.ours, 1, 1_000_000)];
        scene.select(&request, &ours).unwrap();
    }

    #[test]
    fn a_refusal_reports_only_what_the_wallet_could_spend() {
        let scene = bitcoin_scene();
        let coins = vec![incoming(&scene.ours, 1, 100_000), confirmed(&scene.ours, 2, 40_000)];
        match scene.select(&scene.selection(500_000, ONE_PER_VB), &coins) {
            Err(UtxoError::InsufficientFunds { available, .. }) => {
                assert_eq!(available, units(40_000));
            }
            other => panic!("expected a refusal naming the confirmed total, got {other:?}"),
        }
    }

    #[test]
    fn a_refusal_is_short_by_exactly_what_a_send_max_could_not_cover() {
        let scene = bitcoin_scene();
        let mut coins = scene.coins(&[100_000]);
        coins.extend((20..23).map(|seed| confirmed(&scene.ours, seed, 600)));

        let target = 200_000u64;
        let refused = scene.select(&scene.selection(target, TEN_PER_VB), &coins);
        let Err(UtxoError::InsufficientFunds { needed, available }) = refused else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert_eq!(available, units(100_000), "the uneconomic coins can pay nothing");
        assert!(needed > available, "{needed} must exceed {available}");

        let drain = scene.send_max(TEN_PER_VB);
        let sendable = scene.select(&drain, &coins).unwrap().recipient_value;
        assert_eq!(
            needed.checked_sub(available),
            units(target).checked_sub(sendable),
            "needed {needed} against available {available}, send-max {sendable}"
        );
    }

    #[test]
    fn a_refusal_from_an_address_with_nothing_spendable_still_adds_up() {
        let scene = bitcoin_scene();
        let refused = scene.select(&scene.selection(50_000, ONE_PER_VB), &[]);
        let Err(UtxoError::InsufficientFunds { needed, available }) = refused else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert_eq!(available, Amount::ZERO);
        assert!(needed > units(50_000), "{needed} must cover the payment and a fee");
    }

    #[test]
    fn an_exact_match_produces_no_change_output() {
        let scene = bitcoin_scene();
        let target = 50_000u64;
        let coins = scene.coins(&[target + 110]);
        let selection = scene.select(&scene.selection(target, ONE_PER_VB), &coins).unwrap();
        assert_eq!(selection.strategy, Strategy::Changeless);
        assert_eq!(selection.change, None);
        assert_eq!(selection.recipient_value, units(target));
        assert_eq!(selection.fee, units(110));
        assert_eq!(selection.donated, Amount::ZERO);
    }

    #[test]
    fn a_leftover_below_the_change_floor_is_handed_to_the_miner() {
        let scene = bitcoin_scene();
        let floor = change_floor(&scene.params, ONE_PER_VB, scene.ours.script());
        let target = 50_000u64;
        let leftover = u64::try_from(floor.base_units()).unwrap() - 1;
        let coins = scene.coins(&[target + 110 + leftover]);
        let selection = scene.select(&scene.selection(target, ONE_PER_VB), &coins).unwrap();
        assert_eq!(selection.change, None);
        assert_eq!(selection.donated, units(leftover));
        assert_eq!(selection.fee, units(110 + leftover));
    }

    #[test]
    fn a_leftover_at_the_change_floor_comes_back_as_change() {
        let scene = bitcoin_scene();
        let floor = change_floor(&scene.params, ONE_PER_VB, scene.ours.script());
        let target = 50_000u64;
        let coins = scene.coins(&[target + 141 + u64::try_from(floor.base_units()).unwrap()]);
        let selection = scene.select(&scene.selection(target, ONE_PER_VB), &coins).unwrap();
        assert_eq!(selection.change, Some(floor));
        assert_eq!(selection.donated, Amount::ZERO);
        assert_eq!(selection.fee, units(141));
    }

    #[test]
    fn litecoin_needs_ten_times_as_much_left_over_before_it_makes_change() {
        let btc = bitcoin_scene();
        let ltc = litecoin_scene();
        let target = 50_000u64;
        let leftover = 1_000u64;

        let coins = btc.coins(&[target + 141 + leftover]);
        assert_eq!(
            btc.select(&btc.selection(target, ONE_PER_VB), &coins).unwrap().change,
            Some(units(leftover))
        );

        let coins = ltc.coins(&[target + 141 + leftover]);
        let selection = ltc.select(&ltc.selection(target, ONE_PER_VB), &coins).unwrap();
        assert_eq!(selection.change, None);
        assert!(!selection.donated.is_zero());
    }

    #[test]
    fn the_waste_metric_consolidates_only_when_fees_are_low() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[60_000, 40_000, 30_000, 20_000]);

        let mut cheap = scene.selection(50_000, ONE_PER_VB);
        cheap.long_term_fee_rate = FIFTY_PER_VB;
        let consolidating = scene.select(&cheap, &coins).unwrap();

        let mut dear = scene.selection(50_000, FIFTY_PER_VB);
        dear.long_term_fee_rate = ONE_PER_VB;
        let sparing = scene.select(&dear, &coins).unwrap();

        assert!(
            consolidating.inputs.len() > sparing.inputs.len(),
            "{} against {}",
            consolidating.inputs.len(),
            sparing.inputs.len()
        );
    }

    #[test]
    fn a_high_rate_spends_one_large_coin_rather_than_many_small_ones() {
        let scene = bitcoin_scene();
        let mut coins = scene.coins(&[200_000]);
        coins.extend((20..28).map(|seed| confirmed(&scene.ours, seed, 30_000)));
        let mut request = scene.selection(100_000, FIFTY_PER_VB);
        request.long_term_fee_rate = ONE_PER_VB;
        let selection = scene.select(&request, &coins).unwrap();
        assert_eq!(selection.inputs.len(), 1);
        assert_eq!(selection.inputs[0].value(), units(200_000));
    }

    #[test]
    fn a_cheap_rate_never_pays_more_to_consolidate_than_the_long_term_rate_would() {
        let scene = bitcoin_scene();
        let mut coins = scene.coins(&[1_000_000]);
        coins.extend(scene.many_coins(1_500, |_| 10_000));
        let mut cheap = scene.selection(50_000, ONE_PER_VB);
        cheap.long_term_fee_rate = TEN_PER_VB;
        let consolidating = scene.select(&cheap, &coins).unwrap();

        let dear = SelectionRequest { fee_rate: TEN_PER_VB, ..cheap };
        let sparing = scene.select(&dear, &coins).unwrap();
        assert_eq!(sparing.inputs.len(), 1);
        assert!(consolidating.inputs.len() > 1, "a cheap rate still consolidates");
        assert!(
            consolidating.fee <= sparing.fee,
            "{} at one per vB against {} at ten",
            consolidating.fee,
            sparing.fee
        );
    }

    #[test]
    fn a_cheap_rate_never_consolidates_mempool_coins() {
        let scene = bitcoin_scene();
        let mut coins = scene.coins(&[10_000, 10_000, 10_000]);
        coins.push(unconfirmed(&scene.ours, 10, 1_000_000));
        coins.extend((20..60u8).map(|seed| unconfirmed(&scene.ours, seed, 10_000)));
        let mut request = scene.selection(100_000, ONE_PER_VB);
        request.long_term_fee_rate = TEN_PER_VB;

        let selection = scene.select(&request, &coins).unwrap();
        let pending = selection.inputs.iter().filter(|coin| !coin.is_confirmed()).count();
        assert_eq!(pending, 1, "{:?}", selection.inputs);
        assert_eq!(selection.inputs.len(), 4, "every confirmed coin is swept in");
    }

    /// With an odd number of P2TR inputs the search's fee model runs 2 wu over what a
    /// node charges, so these three coins look changeless to it but leave exactly the
    /// change floor once priced.
    #[test]
    fn a_set_the_model_misjudges_is_passed_over_for_one_that_needs_no_change() {
        let scene = scene(&BITCOIN, ScriptKind::P2tr);
        let mut request = scene.selection(10_000, FeeRate::from_sat_per_kwu(1_000));
        request.long_term_fee_rate = TEN_PER_VB;
        let mut coins = scene.coins(&[3_943, 3_943, 3_942]);
        let priced = scene.select(&request, &coins).unwrap();
        assert_eq!(priced.inputs.len(), 3);
        assert!(priced.change.is_some(), "{priced:?}");

        coins.push(confirmed(&scene.ours, 9, 10_946));
        let selection = scene.select(&request, &coins).unwrap();
        assert_eq!(selection.strategy, Strategy::Changeless);
        assert_eq!(
            selection.inputs.iter().map(Utxo::value).collect::<Vec<_>>(),
            vec![units(10_946)]
        );
    }

    #[test]
    fn a_payment_only_an_oversized_set_could_fund_is_refused_by_its_coin_count() {
        let scene = scene(&BITCOIN, ScriptKind::P2pkh);
        let coins = scene.many_coins(700, |_| 1_000);
        let refused = scene.select(&scene.selection(580_000, ONE_PER_VB), &coins);
        assert!(
            matches!(refused, Err(UtxoError::TooManyInputs { inputs: 681 })),
            "expected a refusal for the coin count, got {refused:?}"
        );
    }

    /// A P2TR input weighs 57.5 vB and a node rounds the total up, so a coin worth a little more
    /// than its own weight can still cost more than it holds.
    #[test]
    fn bug_a_payment_one_coin_covers_is_not_refused_for_a_dust_coin_beside_it() {
        let scene = scene(&BITCOIN, ScriptKind::P2tr);
        let request = scene.selection(100_000, TEN_PER_VB);
        let coins = scene.coins(&[101_110, 576]);
        scene.select(&request, &coins[..1]).expect("the large coin pays with nothing left over");
        scene.select(&request, &coins).expect("a second coin can't make the payment unaffordable");
    }

    #[test]
    fn a_send_max_over_more_coins_than_one_transaction_can_spend_moves_the_most_it_can() {
        let scene = bitcoin_scene();
        let coins = scene.many_coins(1_600, |vout| 10_000 + u64::from(vout));
        let request = scene.send_max(ONE_PER_VB);

        let selection = scene.select(&request, &coins).unwrap();

        let spent = selection.inputs.len();
        let recipient = scene.theirs.script().script_pubkey();
        let one_more = predict_weight(vec![UtxoScript::P2wpkh; spent + 1], [recipient]);
        assert!(selection.weight <= BITCOIN.max_standard_weight, "{:?}", selection.weight);
        assert!(one_more > BITCOIN.max_standard_weight, "{spent} coins left room for another");
        assert!(selection.inputs.iter().all(|coin| coin.value() >= units(10_000 + 131)));
        let left_out = selection.left_out;
        assert_eq!(left_out.overflow_count, 1_600 - spent);
        let expected: u64 = (0..(1_600 - spent) as u64).map(|vout| 10_000 + vout).sum();
        assert_eq!(left_out.overflow, units(expected));
        assert_eq!(left_out.unconfirmed, Amount::ZERO);
    }

    #[test]
    fn a_payment_only_unconfirmed_coins_could_fund_says_they_are_unconfirmed() {
        let scene = bitcoin_scene();
        let coins = vec![confirmed(&scene.ours, 1, 100_000), incoming(&scene.ours, 2, 500_000)];

        let waiting = scene.select(&scene.selection(300_000, ONE_PER_VB), &coins);
        assert!(
            matches!(waiting, Err(UtxoError::Unconfirmed { amount, .. }) if amount == units(500_000)),
            "{waiting:?}"
        );
        let short = scene.select(&scene.selection(1_000_000, ONE_PER_VB), &coins);
        assert!(
            matches!(short, Err(UtxoError::InsufficientFunds { .. })),
            "even the unconfirmed coins can't pay: {short:?}"
        );

        let drain = scene.send_max(ONE_PER_VB);
        let only_incoming = [incoming(&scene.ours, 3, 400_000)];
        assert!(matches!(scene.select(&drain, &only_incoming), Err(UtxoError::Unconfirmed { .. })));
    }

    #[test]
    fn draining_pays_the_fee_out_of_the_amount_and_makes_no_change() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[70_000, 30_000]);
        let request = scene.send_max(ONE_PER_VB);
        let selection = scene.select(&request, &coins).unwrap();

        assert_eq!(selection.strategy, Strategy::Drain);
        assert_eq!(selection.inputs.len(), 2);
        assert_eq!(selection.change, None);
        assert_eq!(selection.donated, Amount::ZERO);
        assert_eq!(selection.input_total(), units(100_000));
        assert_eq!(sum([selection.recipient_value, selection.fee]), selection.input_total());
    }

    #[test]
    fn draining_spends_every_coin_the_wallet_can_trust() {
        let scene = bitcoin_scene();
        let coins = vec![
            confirmed(&scene.ours, 1, 200_000),
            unconfirmed(&scene.ours, 2, 300_000),
            incoming(&scene.ours, 3, 400_000),
        ];
        let request = scene.send_max(ONE_PER_VB);

        let selection = scene.select(&request, &coins).unwrap();
        assert_eq!(selection.inputs.len(), 2, "{:?}", selection.inputs);
        assert!(selection.inputs.iter().all(Utxo::is_trusted));
        assert_eq!(selection.input_total(), units(500_000));
        assert_eq!(
            selection.left_out,
            LeftOut { unconfirmed: units(400_000), overflow_count: 0, overflow: Amount::ZERO },
            "the stranger's unconfirmed payment is left out and accounted for"
        );
        assert_eq!(sum([selection.recipient_value, selection.fee]), selection.input_total());
    }

    #[test]
    fn a_refusal_over_mempool_coins_still_matches_its_send_max() {
        let scene = bitcoin_scene();
        let coins = vec![confirmed(&scene.ours, 1, 40_000), unconfirmed(&scene.ours, 2, 60_000)];
        let target = 500_000u64;

        let refused = scene.select(&scene.selection(target, ONE_PER_VB), &coins);
        let Err(UtxoError::InsufficientFunds { needed, available }) = refused else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert_eq!(available, units(100_000), "both tiers failed, so both coins were candidates");

        let drain = scene.send_max(ONE_PER_VB);
        let sendable = scene.select(&drain, &coins).unwrap().recipient_value;
        assert_eq!(
            needed.checked_sub(available),
            units(target).checked_sub(sendable),
            "needed {needed} against available {available}, send-max {sendable}"
        );
    }

    #[test]
    fn draining_an_address_that_cannot_pay_its_own_fee_fails_cleanly() {
        let scene = bitcoin_scene();
        let request = scene.send_max(TEN_PER_VB);
        assert!(matches!(scene.select(&request, &[]), Err(UtxoError::InsufficientFunds { .. })));
    }

    #[test]
    fn draining_into_a_dust_payment_is_refused_rather_than_built() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[400]);
        let request = scene.send_max(ONE_PER_VB);
        assert!(matches!(scene.select(&request, &coins), Err(UtxoError::Dust { .. })));
    }

    #[test]
    fn a_target_above_the_chains_supply_is_refused_before_anything_is_priced() {
        let scene = bitcoin_scene();
        let request = SelectionRequest {
            amount: SendAmount::Exact { value: Amount::MAX },
            ..scene.selection(1, ONE_PER_VB)
        };
        assert!(matches!(scene.select(&request, &[]), Err(UtxoError::AboveMaxMoney { .. })));
    }

    #[test]
    fn every_strategy_has_a_wire_spelling_without_spaces() {
        for strategy in Strategy::ALL {
            assert!(!strategy.as_str().contains(' '), "{strategy} is a wire spelling");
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
        fn a_selection_that_succeeds_always_conserves_value(
            values in prop::collection::vec(1_000u64..2_000_000, 1..7),
            target in 1_000u64..1_000_000,
            rate in 250u64..25_000,
        ) {
            let scene = bitcoin_scene();
            let coins = scene.coins(&values);
            let request = scene.selection(target, FeeRate::from_sat_per_kwu(rate));
            match scene.select(&request, &coins) {
                Ok(selection) => {
                    prop_assert_eq!(
                        selection.input_total(),
                        sum([selection.output_total(), selection.fee])
                    );
                    prop_assert!(selection.recipient_value >= units(target));
                    prop_assert!(!selection.inputs.is_empty());
                    if let Some(change) = selection.change {
                        prop_assert!(selection.donated.is_zero());
                        let floor = change_floor(
                            &scene.params,
                            request.long_term_fee_rate,
                            request.change_script,
                        );
                        prop_assert!(change >= floor);
                    }
                }
                Err(UtxoError::InsufficientFunds { needed, available }) => {
                    prop_assert!(needed > available, "{} against {}", needed, available);
                }
                Err(_) => {}
            }
        }

        /// Repeated values exercise the skip over identical coins.
        #[test]
        fn the_changeless_search_finds_a_set_whenever_a_brute_force_does(
            values in prop::collection::vec(
                prop::sample::select(vec![3_000u64, 5_000, 8_000, 13_000]),
                1..10,
            ),
            target in 1_000u64..40_000,
            rate in prop::sample::select(vec![250u64, 1_000, 2_600, 7_777]),
            long_term in prop::sample::select(vec![250u64, 2_500]),
        ) {
            let scene = bitcoin_scene();
            let coins = scene.coins(&values);
            let mut request = scene.selection(target, FeeRate::from_sat_per_kwu(rate));
            request.long_term_fee_rate = FeeRate::from_sat_per_kwu(long_term);
            let floor = change_floor(
                &scene.params,
                request.long_term_fee_rate,
                request.change_script,
            );
            let per_input = (i128::from(rate) - i128::from(long_term))
                * i128::from(input_weight(UtxoScript::P2wpkh).to_wu());
            let waste = |count: usize, donated: Amount| -> i128 {
                count as i128 * per_input + milli(donated)
            };

            let settle = |picked: &[Utxo]| -> Option<(Weight, Option<Amount>)> {
                let kinds = vec![UtxoScript::P2wpkh; picked.len()];
                let plain = predict_weight(kinds.clone(), [request.recipient_script_pubkey]);
                let with_change = predict_weight(kinds, [request.recipient_script_pubkey, request.change_script.script_pubkey()]);
                let spare = Utxo::total(picked).checked_sub(units(target))?;
                let fee_with_change = fee_for(request.fee_rate, with_change);
                if spare.checked_sub(fee_with_change).is_some_and(|change| change >= floor) {
                    return Some((with_change, None));
                }
                let donated = spare.checked_sub(fee_for(request.fee_rate, plain))?;
                Some((plain, Some(donated)))
            };
            let mut largest_first = coins.clone();
            largest_first.sort_by_key(|coin| Reverse(coin.value()));
            let lightest = (1..=largest_first.len())
                .find_map(|count| settle(&largest_first[..count]))
                .map(|(weight, _)| weight.to_wu());
            let cap_wu = match lightest {
                Some(lightest) if rate < long_term => lightest * long_term / rate,
                _ => u64::MAX,
            };

            let mut least: Option<i128> = None;
            for mask in 1u32..(1 << coins.len()) {
                let picked: Vec<Utxo> = coins
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .map(|(_, coin)| coin.clone())
                    .collect();
                if let Some((weight, Some(donated))) = settle(&picked)
                    && weight.to_wu() <= cap_wu
                {
                    let wasted = waste(picked.len(), donated);
                    least = Some(least.map_or(wasted, |found| found.min(wasted)));
                }
            }

            let selected = scene.select(&request, &coins);
            if let Some(least) = least {
                let selection = selected.expect("a changeless set exists");
                prop_assert_eq!(selection.strategy, Strategy::Changeless);
                // Below the long-term rate a larger set can waste less, and the search,
                // like Core's, never grows a set already in the window.
                if rate >= long_term {
                    let wasted = waste(selection.inputs.len(), selection.donated);
                    // The search models fees to the thousandth of a base unit and a node
                    // rounds them up, so it can miss the least waste by under one unit.
                    prop_assert!(
                        wasted < least + 1000,
                        "{} against {}",
                        wasted,
                        least
                    );
                }
            } else {
                let strategy = selected.ok().map(|selection| selection.strategy);
                prop_assert_ne!(strategy, Some(Strategy::Changeless));
            }
        }
    }
}
