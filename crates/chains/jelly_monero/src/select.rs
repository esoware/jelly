use jelly_core::Amount;
use monero_interface::FeeRate;

use crate::fee::{estimate_fee, is_worth_spending};
use crate::state::OwnedOutput;
use crate::subaddress::Subaddress;

/// What choosing a coin depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Coin {
    pub amount_piconero: u64,
    pub height: u64,
    pub txid: [u8; 32],
    pub subaddress: Subaddress,
}

impl From<&OwnedOutput> for Coin {
    fn from(owned: &OwnedOutput) -> Self {
        Self {
            amount_piconero: owned.amount(),
            height: owned.height(),
            txid: owned.output().transaction(),
            subaddress: owned.subaddress(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub count: usize,
    pub amount_piconero: u128,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    /// Positions of the coins to spend, in turn.
    pub coins: Vec<usize>,
    /// How many of them cover the send and its estimated fee.
    pub input_count: usize,
    /// What a sweep has no inputs left for.
    pub left_out: LeftOut,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Shortfall {
    Funds { needed: Amount, available: Amount },
    Inputs,
}

/// Chooses from `coins`, which come largest first, without a random draw, so a rebuild spends the
/// coins of the transaction it replaces.
///
/// A sweep, which has no `target`, empties the address `from`. A payment takes that address's
/// coins before others, and ones unlikely to share a past before ones that arrived together.
///
/// Like wallet2, neither takes a coin that costs more to spend than it holds.
pub(crate) fn select(
    coins: &[Coin],
    from: Subaddress,
    target_piconero: Option<u64>,
    rate: FeeRate,
    max_inputs: usize,
) -> Result<Selection, Shortfall> {
    let is_worth = |&at: &usize| is_worth_spending(coins[at].amount_piconero, rate);
    let is_own = |&at: &usize| coins[at].subaddress == from;
    let Some(target) = target_piconero else {
        let own: Vec<usize> = (0..coins.len()).filter(is_own).filter(is_worth).collect();
        let (swept, left) = own.split_at(own.len().min(max_inputs));
        let fee = estimate_fee(rate, swept.len().max(1));
        let held = Amount::from_base_units(total(coins, swept));
        if held <= fee {
            return Err(Shortfall::Funds { needed: fee, available: held });
        }
        let left_out = LeftOut { count: left.len(), amount_piconero: total(coins, left) };
        return Ok(Selection { coins: swept.to_vec(), input_count: swept.len(), left_out });
    };

    let worth: Vec<usize> = (0..coins.len()).filter(is_worth).collect();
    let (own, others): (Vec<usize>, Vec<usize>) = worth.iter().copied().partition(is_own);
    let mut preferred = Vec::new();
    take_unrelated(coins, own, max_inputs, &mut preferred);
    take_unrelated(coins, others, max_inputs, &mut preferred);
    let largest = worth[..worth.len().min(max_inputs)].to_vec();
    for chosen in [preferred, largest] {
        if let Some(input_count) = covering(coins, &chosen, target, rate) {
            return Ok(Selection { coins: chosen, input_count, left_out: LeftOut::default() });
        }
    }
    if covering(coins, &worth, target, rate).is_some() {
        return Err(Shortfall::Inputs);
    }
    let target = Amount::from(target);
    let held =
        Amount::from_base_units(coins.iter().map(|coin| u128::from(coin.amount_piconero)).sum());
    let with_fee = Amount::from_base_units(
        target.base_units() + estimate_fee(rate, worth.len().max(1)).base_units(),
    );
    let needed = if held < target { target } else { with_fee };
    // Coins not worth spending can add up to more than is needed.
    let spendable = Amount::from_base_units(total(coins, &worth));
    let available = if held < needed { held } else { spendable };
    Err(Shortfall::Funds { needed, available })
}

/// What a quote counts where nothing covers the payment.
pub(crate) fn input_count(
    coins: &[Coin],
    from: Subaddress,
    target_piconero: Option<u64>,
    rate: FeeRate,
    max_inputs: usize,
) -> usize {
    select(coins, from, target_piconero, rate, max_inputs).map_or_else(
        |_| {
            let is_worth = |coin: &&Coin| is_worth_spending(coin.amount_piconero, rate);
            coins.iter().filter(is_worth).count().clamp(1, max_inputs)
        },
        |selection| selection.input_count,
    )
}

/// How many of the coins, in turn, cover the payment and the fee for spending them.
fn covering(
    coins: &[Coin],
    chosen: &[usize],
    target_piconero: u64,
    rate: FeeRate,
) -> Option<usize> {
    let mut held: u128 = 0;
    (1..).zip(chosen).find_map(|(count, &at)| {
        held += u128::from(coins[at].amount_piconero);
        let needed = u128::from(target_piconero) + estimate_fee(rate, count).base_units();
        (held >= needed).then_some(count)
    })
}

fn total(coins: &[Coin], chosen: &[usize]) -> u128 {
    chosen.iter().map(|&at| u128::from(coins[at].amount_piconero)).sum()
}

/// wallet2's `get_output_relatedness`, whose scores only have to be in the right order. Rings
/// around two outputs of one time and place are the plainest sign of a real spend.
const fn relatedness(one: &Coin, other: &Coin) -> u8 {
    let is_same_tx = {
        let mut byte = 0;
        while byte < one.txid.len() && one.txid[byte] == other.txid[byte] {
            byte += 1;
        }
        byte == one.txid.len()
    };
    if is_same_tx {
        return 4;
    }
    match one.height.abs_diff(other.height) {
        0 => 3,
        1 => 2,
        2..10 => 1,
        _ => 0,
    }
}

/// Adds the least related to those already in `chosen`, the largest first among equals.
fn take_unrelated(coins: &[Coin], from: Vec<usize>, max_inputs: usize, chosen: &mut Vec<usize>) {
    let to_chosen = |at: usize, chosen: &[usize]| {
        chosen.iter().map(|&known| relatedness(&coins[at], &coins[known])).max().unwrap_or(0)
    };
    let mut left: Vec<(usize, u8)> =
        from.into_iter().map(|at| (at, to_chosen(at, chosen))).collect();
    while chosen.len() < max_inputs
        && let Some(next) = (0..left.len()).min_by_key(|&index| left[index].1)
    {
        let (at, _) = left.remove(next);
        for (other, score) in &mut left {
            *score = relatedness(&coins[*other], &coins[at]).max(*score);
        }
        chosen.push(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Subaddress = Subaddress::new(0, 1);

    fn rate() -> FeeRate {
        FeeRate::new(1, 1).expect("a usable rate")
    }

    /// Coins by amount and height, each from a transaction of its own, at the primary address.
    fn coins<const N: usize>(amounts: [(u64, u64); N]) -> [Coin; N] {
        let mut txid = 0;
        amounts.map(|(amount_piconero, height)| {
            txid += 1;
            Coin { amount_piconero, height, txid: [txid; 32], subaddress: Subaddress::PRIMARY }
        })
    }

    fn fee(inputs: usize) -> u64 {
        u64::try_from(estimate_fee(rate(), inputs).base_units()).expect("a small fee")
    }

    fn chosen(coins: &[Coin], from: Subaddress, target: u64, max_inputs: usize) -> Vec<usize> {
        let selection =
            select(coins, from, Some(target), rate(), max_inputs).expect("it's covered");
        selection.coins[..selection.input_count].to_vec()
    }

    /// wallet2's `order` test, in `tests/unit_tests/output_selection.cpp`.
    #[test]
    fn coins_unlikely_to_share_a_past_are_taken_first() {
        let coins =
            coins([(10_000, 700), (10_000, 700), (10_000, 704), (10_000, 716), (10_000, 701)]);
        let all = 50_000 - fee(5);
        assert_eq!(chosen(&coins, Subaddress::PRIMARY, all, 140), [0, 3, 2, 4, 1]);

        // wallet2's `one_out_of_N`.
        let mut crowd = [coins[0]; 10];
        for (byte, coin) in (0..).zip(&mut crowd) {
            coin.txid = [byte; 32];
            coin.height = 1_000;
        }
        crowd[6].height = 700;
        assert_eq!(chosen(&crowd, Subaddress::PRIMARY, 20_000 - fee(2), 140), [0, 6]);
    }

    #[test]
    fn outputs_of_one_transaction_are_taken_together_last() {
        let mut coins = coins([(10_000, 700), (9_000, 700), (8_000, 700)]);
        coins[1].txid = coins[0].txid;
        assert_eq!(chosen(&coins, Subaddress::PRIMARY, 11_000, 140), [0, 2]);
    }

    #[test]
    fn one_coin_that_covers_the_payment_is_enough() {
        let coins = coins([(fee(1) + 500, 700), (fee(1) + 400, 900)]);
        assert_eq!(chosen(&coins, Subaddress::PRIMARY, 500, 140), [0]);
        assert_eq!(chosen(&coins, Subaddress::PRIMARY, 501, 140), [0, 1]);
    }

    #[test]
    fn the_coins_of_the_chosen_address_come_first_and_others_only_help_out() {
        let mut coins = coins([(100_000, 100), (9_000, 200), (8_000, 300), (7_000, 400)]);
        for coin in &mut coins[1..] {
            coin.subaddress = OWN;
        }
        assert_eq!(chosen(&coins, OWN, 5_000, 140), [1]);
        assert_eq!(chosen(&coins, OWN, 12_000, 140), [1, 2]);
        assert_eq!(chosen(&coins, OWN, 30_000, 140), [1, 2, 3, 0]);
        // Three inputs hold no room for the coin that covers it, unless it comes first.
        assert_eq!(chosen(&coins, OWN, 30_000, 3), [0]);

        let sweep = select(&coins, OWN, None, rate(), 2).expect("a sweep");
        let left_out = LeftOut { count: 1, amount_piconero: 7_000 };
        assert_eq!(sweep, Selection { coins: vec![1, 2], input_count: 2, left_out });
    }

    #[test]
    fn a_coin_that_costs_more_than_it_holds_is_never_taken() {
        let input_cost = fee(2) - fee(1);
        let coins = coins([(20_000, 100), (input_cost + 1, 200), (input_cost, 300), (0, 400)]);
        let sweep = select(&coins, Subaddress::PRIMARY, None, rate(), 140).expect("a sweep");
        assert_eq!((sweep.coins, sweep.left_out), (vec![0, 1], LeftOut::default()));

        let target = 20_000 - fee(1) + 2;
        let shortfall = select(&coins, Subaddress::PRIMARY, Some(target), rate(), 140);
        let needed = Amount::from(target + fee(2));
        let available = Amount::from(20_000 + input_cost + 1);
        assert_eq!(
            shortfall,
            Err(Shortfall::Funds { needed, available }),
            "with the third coin there would seem to be enough"
        );
    }

    #[test]
    fn a_shortfall_says_what_is_missing() {
        let one = coins([(10_000, 100)]);
        let short = |coins: &[Coin], target| {
            select(coins, Subaddress::PRIMARY, target, rate(), 2).expect_err("too much")
        };
        let funds = |needed: u64, available: u64| Shortfall::Funds {
            needed: Amount::from(needed),
            available: Amount::from(available),
        };
        assert_eq!(short(&one, Some(10_001)), funds(10_001, 10_000));
        assert_eq!(short(&one, Some(10_000)), funds(10_000 + fee(1), 10_000));
        assert_eq!(short(&[], Some(1)), funds(1, 0));
        assert_eq!(short(&[], None), funds(fee(1), 0));
        assert_eq!(
            short(&coins([(700, 1)]), None),
            funds(fee(1), 700),
            "less than one input's fee"
        );

        let three = coins([(10_000, 1), (10_000, 20), (10_000, 40)]);
        assert_eq!(short(&three, Some(20_000)), Shortfall::Inputs, "a third input would cover it");
        assert_eq!(short(&three, Some(30_000)), funds(30_000 + fee(3), 30_000));

        // A crowd of worthless coins holds more than is needed, and still can't pay.
        let dust = [coins([(600, 1)])[0]; 100];
        assert_eq!(short(&dust, Some(100)), funds(100 + fee(1), 0));
        assert_eq!(input_count(&dust, Subaddress::PRIMARY, Some(100), rate(), 2), 1);
        assert_eq!(input_count(&three, Subaddress::PRIMARY, Some(30_000), rate(), 2), 2);
    }
}
