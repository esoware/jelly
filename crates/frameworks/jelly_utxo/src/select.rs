use std::cmp::Reverse;
use std::slice::from_ref;

use bitcoin::{Script, Weight};
use jelly_core::{Amount, FeeRate, SendAmount};

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::script::SpendableScript;
use crate::utxo::{Utxo, milli, sum};
use crate::{fee, weight};

const MAX_BNB_ROUNDS: usize = 100_000;

const ONE_UNIT: Amount = Amount::from_base_units(1);

#[derive(Debug, Clone, Copy)]
pub(crate) struct SelectionRequest<'a> {
    pub(crate) amount: SendAmount,
    pub(crate) fee_rate: FeeRate,
    pub(crate) long_term_fee_rate: FeeRate,
    pub(crate) recipient_script_pubkey: &'a Script,
    pub(crate) tip_height: u32,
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
    pub(crate) left_out: LeftOut,
}

/// Coins in the balance that a send can't spend. Each counts under one reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeldCoins {
    pub unconfirmed: Amount,
    pub maturing: Amount,
    /// Until the last of `maturing` can be spent.
    pub blocks_left: u32,
    pub with_tokens: Amount,
    pub below_fee: Amount,
}

impl HeldCoins {
    fn total(&self) -> Amount {
        sum([self.unconfirmed, self.maturing, self.with_tokens, self.below_fee])
    }

    pub(crate) fn wait(&self) -> String {
        match self.blocks_left {
            1 => "1 more block".to_owned(),
            blocks => format!("{blocks} more blocks"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub(crate) held: HeldCoins,
    pub(crate) overflow_count: usize,
    pub(crate) overflow: Amount,
}

/// Change goes back to the largest coin, which every selection with change spends. Any other
/// address of the wallet would show up as the payer's.
#[derive(Debug, Clone, Copy)]
struct ChangeTerms<'a> {
    script: &'a SpendableScript,
    floor: Amount,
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
    let (spendable, held) = hold_back(params, request, coins);
    let selected = match request.amount {
        SendAmount::Max => {
            let candidates = ordered_candidates(&spendable, request.fee_rate, Eligible::Trusted);
            drain(params, request, &candidates, held)
        }
        SendAmount::Exact { value: target } => {
            let confirmed = ordered_candidates(&spendable, request.fee_rate, Eligible::Confirmed);
            from_candidates(params, request, target, &confirmed).or_else(|first| {
                let all = ordered_candidates(&spendable, request.fee_rate, Eligible::Trusted);
                if all.len() == confirmed.len() {
                    Err(first)
                } else {
                    from_candidates(params, request, target, &all)
                }
            })
        }
    };
    let Err(UtxoError::InsufficientFunds { needed, available }) = selected else {
        return selected;
    };
    let waiting = HeldCoins { with_tokens: Amount::ZERO, below_fee: Amount::ZERO, ..held };
    let reason = [waiting, held]
        .into_iter()
        .find(|held| sum([available, held.total()]) >= needed)
        .or_else(|| available.is_zero().then_some(held))
        .filter(|held| !held.total().is_zero());
    Err(reason.map_or(UtxoError::InsufficientFunds { needed, available }, |held| UtxoError::Held {
        held,
        chain: params.chain,
    }))
}

fn hold_back(
    params: &UtxoParams,
    request: &SelectionRequest<'_>,
    coins: &[Utxo],
) -> (Vec<Utxo>, HeldCoins) {
    let mut held = HeldCoins::default();
    let mut spendable = Vec::with_capacity(coins.len());
    for coin in coins {
        let blocks_left = coin.blocks_to_maturity(params, request.tip_height);
        let reason = if coin.has_tokens() {
            &mut held.with_tokens
        } else if blocks_left > 0 {
            held.blocks_left = held.blocks_left.max(blocks_left);
            &mut held.maturing
        } else if !coin.is_trusted() {
            &mut held.unconfirmed
        } else if coin.effective_milli(request.fee_rate) <= 0 {
            &mut held.below_fee
        } else {
            spendable.push(coin.clone());
            continue;
        };
        *reason = sum([*reason, coin.value()]);
    }
    (spendable, held)
}

fn from_candidates(
    params: &UtxoParams,
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
) -> Result<Selection, UtxoError> {
    let Some(largest) = candidates.first() else {
        return Err(insufficient(request, target, candidates));
    };
    let change = ChangeTerms {
        script: largest.script(),
        floor: fee::change_floor(params, request.long_term_fee_rate, largest.script()),
    };
    let fewest = fewest(request, target, candidates, change)?;
    let cheaper = changeless(request, target, candidates, cost_milli(request, &fewest), change);
    Ok(cheaper.unwrap_or(fewest))
}

/// The candidates are sorted by effective value, so no smaller set pays.
///
/// With one script kind no lighter set pays either, and mixed kinds only move that bound by the
/// difference between their input weights.
fn fewest(
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
    change: ChangeTerms<'_>,
) -> Result<Selection, UtxoError> {
    let mut input_wu = 0;
    let mut effective_milli = 0;
    let mut too_few = 0;
    for (count, coin) in (1..).zip(candidates) {
        input_wu += coin.input_weight().to_wu();
        if input_wu > weight::MAX_STANDARD_WEIGHT.to_wu() {
            break;
        }
        effective_milli += coin.effective_milli(request.fee_rate);
        // The fee is never less than what the inputs cost, so until then `price` can't succeed.
        if effective_milli >= milli(target)
            && let Some(priced) = price(request, target, &candidates[..count], change)
        {
            weight::check_standard_weight(priced.weight, count)?;
            return Ok(priced.spending(candidates[..count].to_vec(), target));
        }
        too_few = count;
    }
    if price(request, target, candidates, change).is_none() {
        return Err(insufficient(request, target, candidates));
    }
    // Every candidate adds more than its input costs, so apart from rounding a longer
    // run pays whenever a shorter one does.
    let mut count = candidates.len();
    while count - too_few > 1 {
        let middle = too_few.midpoint(count);
        if price(request, target, &candidates[..middle], change).is_some() {
            count = middle;
        } else {
            too_few = middle;
        }
    }
    Err(UtxoError::TooManyInputs { inputs: count })
}

/// What a selection costs now, and to spend its change later.
///
/// Core credits each input at the long-term rate. An input counts in full here, or a low rate
/// would spend coins the payment doesn't need, for a saving that may never come.
fn cost_milli(request: &SelectionRequest<'_>, selection: &Selection) -> i128 {
    let input_wu: u64 = selection.inputs.iter().map(|coin| coin.input_weight().to_wu()).sum();
    let change_term = if selection.change.is_some() {
        let script = selection.inputs[0].script();
        fee::cost_of_change(request.fee_rate, request.long_term_fee_rate, script)
    } else {
        selection.donated
    };
    i128::from(input_wu) * i128::from(request.fee_rate.sat_per_kwu()) + milli(change_term)
}

fn changeless(
    request: &SelectionRequest<'_>,
    target: Amount,
    candidates: &[Utxo],
    cost_to_beat_milli: i128,
    change: ChangeTerms<'_>,
) -> Option<Selection> {
    let first = candidates.first()?;
    let rate_per_kwu = i128::from(request.fee_rate.sat_per_kwu());
    // The first coin's overhead stands in for every selection. That's a few wu off for
    // mixed legacy and segwit inputs, odd P2TR counts, and 253+ inputs, which is fine
    // since `price` re-checks every set the search keeps.
    let overhead_wu = plain_weight(request, from_ref(first)).to_wu() - first.input_weight().to_wu();
    let target_milli = milli(target) + rate_per_kwu * i128::from(overhead_wu);
    // `price` makes change only from what's left after the change output's own fee,
    // so the window extends past the change floor by that fee.
    let change_output_wu = i128::from(weight::output_weight(change.script.script_pubkey()).to_wu());
    let limit_milli = milli(change.floor) + rate_per_kwu * change_output_wu;

    let coins: Vec<Modeled> = candidates
        .iter()
        .map(|coin| {
            let input_wu = coin.input_weight().to_wu();
            Modeled {
                effective_milli: coin.effective_milli(request.fee_rate),
                input_wu,
                fee_milli: i128::from(input_wu) * rate_per_kwu,
            }
        })
        .collect();
    let bounds = Bounds {
        target_milli,
        rounding_milli: rate_per_kwu * i128::from(Weight::WITNESS_SCALE_FACTOR) + milli(ONE_UNIT),
        limit_milli,
        max_input_wu: weight::MAX_STANDARD_WEIGHT.to_wu() - overhead_wu,
        cost_to_beat_milli,
    };
    search(&coins, &bounds, |picked| {
        let inputs: Vec<Utxo> = picked.iter().map(|&index| candidates[index].clone()).collect();
        let priced = price(request, target, &inputs, change)?;
        if priced.change.is_some() || priced.weight > weight::MAX_STANDARD_WEIGHT {
            return None;
        }
        let selection = priced.spending(inputs, target);
        Some((cost_milli(request, &selection), selection))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Modeled {
    effective_milli: i128,
    input_wu: u64,
    fee_milli: i128,
}

#[derive(Debug)]
struct Bounds {
    /// Before rounding, so no set that pays falls short of it.
    target_milli: i128,
    /// A set can fall short of its rounded fee by less than this past the target.
    rounding_milli: i128,
    limit_milli: i128,
    max_input_wu: u64,
    cost_to_beat_milli: i128,
}

/// After Bitcoin Core's `SelectCoinsBnB`. The model only sums effective values, so
/// `settle` checks each set against [`price`] and gives what it really costs.
fn search(
    coins: &[Modeled],
    bounds: &Bounds,
    mut settle: impl FnMut(&[usize]) -> Option<(i128, Selection)>,
) -> Option<Selection> {
    let mut available_milli: i128 = coins.iter().map(|coin| coin.effective_milli).sum();
    let mut selected: Vec<usize> = Vec::new();
    let mut value_milli = 0;
    let mut input_wu = 0;
    let mut fee_milli = 0;
    let mut least_milli = bounds.cost_to_beat_milli;
    let mut best = None;
    let mut index = 0;
    for _ in 0..MAX_BNB_ROUNDS {
        let excess_milli = value_milli - bounds.target_milli;
        let should_backtrack = if excess_milli + available_milli < 0
            || excess_milli >= bounds.limit_milli
            || input_wu > bounds.max_input_wu
            || fee_milli >= least_milli
        {
            true
        } else if excess_milli >= 0 {
            let settled =
                if fee_milli + excess_milli < least_milli { settle(&selected) } else { None };
            let is_short = settled.is_none() && excess_milli < bounds.rounding_milli;
            if let Some((cost_milli, settled)) = settled
                && cost_milli < least_milli
            {
                least_milli = cost_milli;
                best = Some(settled);
            }
            !is_short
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
            fee_milli -= coin.fee_milli;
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
                fee_milli += coin.fee_milli;
            }
            index += 1;
        }
    }
    best
}

fn insufficient(request: &SelectionRequest<'_>, target: Amount, candidates: &[Utxo]) -> UtxoError {
    let fee = fee::fee_for(request.fee_rate, plain_weight(request, candidates));
    UtxoError::InsufficientFunds { needed: sum([target, fee]), available: Utxo::total(candidates) }
}

struct Priced {
    change: Option<Amount>,
    donated: Amount,
    fee: Amount,
    weight: Weight,
}

impl Priced {
    fn spending(self, inputs: Vec<Utxo>, target: Amount) -> Selection {
        Selection {
            inputs,
            recipient_value: target,
            change: self.change,
            donated: self.donated,
            fee: self.fee,
            weight: self.weight,
            left_out: LeftOut::default(),
        }
    }
}

fn price(
    request: &SelectionRequest<'_>,
    target: Amount,
    inputs: &[Utxo],
    change: ChangeTerms<'_>,
) -> Option<Priced> {
    let total = Utxo::total(inputs);

    let with_change = weight::predict_weight(
        inputs.iter().map(Utxo::kind),
        [request.recipient_script_pubkey, change.script.script_pubkey()],
    );
    let fee_with_change = fee::fee_for(request.fee_rate, with_change);
    if let Some(value) =
        total.checked_sub(target).and_then(|left| left.checked_sub(fee_with_change))
        && value >= change.floor
    {
        return Some(Priced {
            change: Some(value),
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
    mut held: HeldCoins,
) -> Result<Selection, UtxoError> {
    let (fitting, overflow) = candidates.split_at(fitting(request, candidates));
    let (spent, costly) = fitting.split_at(worthwhile(request, fitting));
    held.below_fee = sum([held.below_fee, Utxo::total(costly)]);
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
        left_out: LeftOut { held, overflow_count: overflow.len(), overflow: Utxo::total(overflow) },
    })
}

fn fitting(request: &SelectionRequest<'_>, candidates: &[Utxo]) -> usize {
    let fits =
        |count: usize| plain_weight(request, &candidates[..count]) <= weight::MAX_STANDARD_WEIGHT;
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

/// A node rounds the weight up to a whole virtual byte, so the last coins can cost more than they
/// add between them.
fn worthwhile(request: &SelectionRequest<'_>, candidates: &[Utxo]) -> usize {
    let left_after_fee = |count: usize| {
        let spent = &candidates[..count];
        Utxo::total(spent).checked_sub(fee::fee_for(request.fee_rate, plain_weight(request, spent)))
    };
    let one_vbyte_milli =
        i128::from(request.fee_rate.sat_per_kwu()) * i128::from(Weight::WITNESS_SCALE_FACTOR);
    let mut best = (left_after_fee(candidates.len()), candidates.len());
    let mut tail_milli = 0;
    for count in (1..candidates.len()).rev() {
        tail_milli += candidates[count].effective_milli(request.fee_rate);
        if tail_milli >= one_vbyte_milli {
            break;
        }
        best = best.max((left_after_fee(count), count));
    }
    best.1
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
        BITCOIN, BITCOIN_CASH, ONE_PER_VB, TEN_PER_VB, bitcoin_scene, confirmed, incoming,
        litecoin_scene, scene, unconfirmed,
    };
    use crate::script::UtxoScript;
    use crate::test_util::units;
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
        // A P2WPKH input costs 677.5 at ten per virtual byte.
        let coins = scene.coins(&[300, 677, 678]);
        assert_eq!(ordered_candidates(&coins, TEN_PER_VB, Eligible::Trusted), coins[2..]);
        assert_eq!(ordered_candidates(&coins, ONE_PER_VB, Eligible::Trusted).len(), 3);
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
    fn a_changeless_set_has_to_beat_the_fewest_coins_with_change() {
        let scene = bitcoin_scene();
        let coins = scene
            .coins(&[1_000_000, 45_000, 41_000, 38_500, 33_000, 29_000, 26_500, 24_000, 21_000]);
        for (rate, fee) in [(12_500, 7_050), (25_000, 14_100), (50_000, 28_200)] {
            let mut request = scene.selection(100_000, FeeRate::from_sat_per_kwu(rate));
            request.long_term_fee_rate = TEN_PER_VB;
            let selection = scene.select(&request, &coins).unwrap();
            assert_eq!(selection.inputs.len(), 1, "{rate}: {:?}", selection.inputs);
            assert_eq!(selection.fee, units(fee), "{rate}");
        }
    }

    #[test]
    fn bug_a_set_that_pays_to_the_last_unit_is_found() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[13_000, 8_000, 13_000]);
        let mut request = scene.selection(15_479, FeeRate::from_sat_per_kwu(7_777));
        request.long_term_fee_rate = ONE_PER_VB;
        let selection = scene.select(&request, &coins).unwrap();
        assert_eq!(selection.change, None, "{} in fees", selection.fee);
        assert_eq!(selection.input_total(), units(21_000));
    }

    #[test]
    fn a_low_rate_spends_no_coin_the_payment_can_do_without() {
        let scene = bitcoin_scene();
        let coins = scene.many_coins(12, |vout| 200_000 + 127_000 * u64::from(vout));
        for (rate, fee) in [(250, 141), (500, 282), (1_000, 564), (2_500, 1_410)] {
            let mut request = scene.selection(50_000, FeeRate::from_sat_per_kwu(rate));
            request.long_term_fee_rate = TEN_PER_VB;
            let selection = scene.select(&request, &coins).unwrap();
            assert_eq!(selection.inputs.len(), 1, "{rate}: {:?}", selection.inputs);
            assert_eq!(selection.fee, units(fee), "{rate}");
        }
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
    fn a_payment_that_needs_a_mempool_coin_leaves_the_others_alone() {
        let scene = bitcoin_scene();
        let mut coins = scene.coins(&[10_000, 10_000, 10_000]);
        coins.push(unconfirmed(&scene.ours, 10, 1_000_000));
        coins.extend((20..60u8).map(|seed| unconfirmed(&scene.ours, seed, 10_000)));
        let mut request = scene.selection(100_000, ONE_PER_VB);
        request.long_term_fee_rate = TEN_PER_VB;

        let selection = scene.select(&request, &coins).unwrap();
        let values: Vec<Amount> = selection.inputs.iter().map(Utxo::value).collect();
        assert_eq!(values, [units(1_000_000)]);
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
        assert_eq!(selection.change, None);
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
    fn bug_a_wallet_of_token_coins_is_not_told_that_it_holds_nothing() {
        let scene = scene(&BITCOIN_CASH, ScriptKind::P2pkh);
        let coin = scene.coins(&[1_000]).remove(0).holding_tokens(true);
        for request in [scene.selection(50_000, ONE_PER_VB), scene.send_max(ONE_PER_VB)] {
            let refused = scene.select(&request, from_ref(&coin));
            assert!(
                matches!(refused, Err(UtxoError::Held { held, .. })
                    if held == HeldCoins { with_tokens: units(1_000), ..HeldCoins::default() }),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn bug_a_send_max_leaves_a_coin_that_costs_more_than_it_adds() {
        let scene = scene(&BITCOIN, ScriptKind::P2tr);
        let request = scene.send_max(TEN_PER_VB);
        let selection = scene.select(&request, &scene.coins(&[101_110, 576])).unwrap();
        assert_eq!(selection.recipient_value, units(100_000));
        assert_eq!(selection.left_out.held.below_fee, units(576));
        let both = scene.select(&request, &scene.coins(&[101_110, 676])).unwrap();
        assert_eq!(both.inputs.len(), 2);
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
        assert!(selection.weight <= weight::MAX_STANDARD_WEIGHT, "{:?}", selection.weight);
        assert!(one_more > weight::MAX_STANDARD_WEIGHT, "{spent} coins left room for another");
        let left_out = selection.left_out;
        assert_eq!(left_out.overflow_count, 1_600 - spent);
        let smallest = 0..(1_600 - spent) as u64;
        assert!(selection.inputs.iter().all(|coin| coin.value() >= units(10_000 + smallest.end)));
        let expected: u64 = smallest.map(|vout| 10_000 + vout).sum();
        assert_eq!(left_out.overflow, units(expected));
        assert_eq!(left_out.held, HeldCoins::default());
    }

    #[test]
    fn a_payment_only_unconfirmed_coins_could_fund_says_they_are_unconfirmed() {
        let scene = bitcoin_scene();
        let coins = vec![confirmed(&scene.ours, 1, 100_000), incoming(&scene.ours, 2, 500_000)];

        let waiting = scene.select(&scene.selection(300_000, ONE_PER_VB), &coins);
        assert!(
            matches!(waiting, Err(UtxoError::Held { held, .. })
                if held == HeldCoins { unconfirmed: units(500_000), ..HeldCoins::default() }),
            "{waiting:?}"
        );
        let short = scene.select(&scene.selection(1_000_000, ONE_PER_VB), &coins);
        assert!(
            matches!(short, Err(UtxoError::InsufficientFunds { .. })),
            "even the unconfirmed coins can't pay: {short:?}"
        );

        let drain = scene.send_max(ONE_PER_VB);
        let only_incoming = [incoming(&scene.ours, 3, 400_000)];
        assert!(matches!(scene.select(&drain, &only_incoming), Err(UtxoError::Held { .. })));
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
            LeftOut {
                held: HeldCoins { unconfirmed: units(400_000), ..HeldCoins::default() },
                ..LeftOut::default()
            },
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
                    prop_assert_eq!(selection.recipient_value, units(target));
                    prop_assert!(!selection.inputs.is_empty());
                    if let Some(change) = selection.change {
                        prop_assert!(selection.donated.is_zero());
                        let floor = change_floor(
                            &scene.params,
                            request.long_term_fee_rate,
                            scene.ours.script(),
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
        fn no_changeless_set_and_no_run_of_the_largest_coins_costs_less(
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
                scene.ours.script(),
            );
            let change_cost = fee::cost_of_change(
                request.fee_rate,
                request.long_term_fee_rate,
                scene.ours.script(),
            );
            let per_input = i128::from(rate)
                * i128::from(input_weight(UtxoScript::P2wpkh).to_wu());
            let cost = |count: usize, change: Option<Amount>, donated: Amount| -> i128 {
                count as i128 * per_input + milli(change.map_or(donated, |_| change_cost))
            };

            let settle = |picked: &[Utxo]| -> Option<(Option<Amount>, Amount)> {
                let kinds = vec![UtxoScript::P2wpkh; picked.len()];
                let plain = predict_weight(kinds.clone(), [request.recipient_script_pubkey]);
                let with_change = predict_weight(
                    kinds,
                    [request.recipient_script_pubkey, scene.ours.script().script_pubkey()],
                );
                let spare = Utxo::total(picked).checked_sub(units(target))?;
                let left = spare.checked_sub(fee_for(request.fee_rate, with_change));
                if let Some(change) = left.filter(|change| *change >= floor) {
                    return Some((Some(change), Amount::ZERO));
                }
                Some((None, spare.checked_sub(fee_for(request.fee_rate, plain))?))
            };
            let mut largest_first = coins.clone();
            largest_first.sort_by_key(|coin| Reverse(coin.value()));
            let fewest = (1..=largest_first.len()).find_map(|count| {
                settle(&largest_first[..count])
                    .map(|(change, donated)| cost(count, change, donated))
            });
            let least = (1u32..(1 << coins.len()))
                .filter_map(|mask| {
                    let picked: Vec<Utxo> = coins
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| mask & (1 << index) != 0)
                        .map(|(_, coin)| coin.clone())
                        .collect();
                    let (change, donated) = settle(&picked)?;
                    change.is_none().then(|| cost(picked.len(), None, donated))
                })
                .chain(fewest)
                .min();

            match (scene.select(&request, &coins), least) {
                (Ok(selection), Some(least)) => {
                    let count = selection.inputs.len();
                    let paid = cost(count, selection.change, selection.donated);
                    // The search charges every weight unit, and a node rounds the weight up to a
                    // virtual byte and the fee to a base unit. It can miss the least cost by that.
                    let rounding = 3 * i128::from(rate) + 1000;
                    prop_assert!(paid < least + rounding, "{} against {}", paid, least);
                    prop_assert!(paid <= fewest.unwrap(), "{} against {:?}", paid, fewest);
                }
                (Err(UtxoError::InsufficientFunds { .. }), None) => {}
                (other, least) => prop_assert!(false, "{:?} against {:?}", other, least),
            }
        }
    }
}
