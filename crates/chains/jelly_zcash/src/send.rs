use std::cmp::Reverse;

use jelly_core::{AssetId, Clock, FeeSelection, SendAmount, TxRequest};
use zcash_primitives::transaction::fees::zip317::GRACE_ACTIONS;
use zcash_protocol::value::MAX_MONEY;

use crate::client::ZcashClient;
use crate::config::{CHAIN, DUST_ZAT, MAX_INPUTS, expiry_at};
use crate::entry::{ENTRY, SPEC};
use crate::error::ZcashError;
use crate::fee::{conventional_fee, marginal_fee, paid_fee};
use crate::payload::{Payment, Source, Utxo};
use crate::preview::zec;
use crate::state::States;
use crate::watched::Watched;
use crate::zat::add;

const CHOOSE_SOURCE: &str = "Choose a Zcash source address.";

#[derive(Debug)]
struct Selection<'a> {
    inputs: Vec<&'a Utxo>,
    amount_zat: u64,
    change_zat: u64,
    fee_zat: u64,
    dropped_change_zat: u64,
}

pub(crate) struct Resolved {
    pub(crate) payment: Payment,
    pub(crate) normal_fee_zat: Option<u64>,
}

fn chosen_fee_zat(selection: &FeeSelection) -> Result<Option<u64>, ZcashError> {
    match *selection {
        FeeSelection::Level { .. } => Ok(None),
        FeeSelection::Total { fee } => u64::try_from(fee.base_units())
            .ok()
            .filter(|zat| *zat <= MAX_MONEY)
            .map(Some)
            .ok_or(ZcashError::Invalid("Enter a smaller Zcash fee.")),
        FeeSelection::Rate { .. } | FeeSelection::Evm { .. } | FeeSelection::Solana { .. } => {
            Err(ZcashError::Invalid("Choose a Zcash fee level or a fee in ZEC."))
        }
    }
}

/// Quotes and builds share this, so the user approves the numbers the payment is built
/// with.
pub(crate) async fn resolve(
    client: &ZcashClient,
    states: &States,
    clock: &dyn Clock,
    watched: &[Watched],
    request: &TxRequest,
) -> Result<Resolved, ZcashError> {
    states.sends.ensure_readable()?;
    if request.asset != AssetId::Native(CHAIN) {
        return Err(ZcashError::Invalid("Choose Zcash."));
    }
    let chosen_zat = chosen_fee_zat(&request.fee)?;
    let sources = sources(watched, &request.from_address_ids)?;
    if sources.is_empty() {
        return Err(ZcashError::Invalid(CHOOSE_SOURCE));
    }
    let to = ENTRY.validate_address(&request.to)?.into_value();
    let tip = client.recent_signing_tip(clock).await?;
    let target_height = tip.height.checked_add(1).ok_or(ZcashError::Protocol)?;
    let mut listed = Vec::new();
    let mut unconfirmed_zat = 0;
    for source in &sources {
        let held = client.coins(&source.address, &tip, states, clock).await?;
        listed.extend(held.listed);
        unconfirmed_zat = add(unconfirmed_zat, held.unconfirmed_zat)?;
    }
    let marginal_zat = marginal_fee(target_height);
    // A payment dies with an unconfirmed coin it spends, so settled ones go first.
    listed.sort_by_key(|(confirmations, coin)| {
        let depth = SPEC.settled_confirmations.min(*confirmations);
        (coin.value_zat <= marginal_zat, Reverse(depth), Reverse(coin.value_zat))
    });
    let mut coins: Vec<&Utxo> = listed.iter().map(|(_, coin)| coin).collect();
    let mut selected = select(&coins, request.amount, target_height, chosen_zat);
    let mut unspendable_zat = 0;
    // Looking up a coin takes seconds, so only the chosen ones are, unless one can't be spent.
    if let Ok(selection) = &selected
        && client.drop_unspendable(&mut selection.inputs.clone()).await? > 0
    {
        unspendable_zat = client.drop_unspendable(&mut coins).await?;
        selected = select(&coins, request.amount, target_height, chosen_zat);
    }
    let selection = match selected {
        Err(ZcashError::Funds { needed_zat, available_zat })
            if available_zat + unconfirmed_zat >= needed_zat =>
        {
            return Err(ZcashError::Unconfirmed { amount_zat: unconfirmed_zat });
        }
        Err(ZcashError::Funds { needed_zat, available_zat })
            if available_zat + unspendable_zat >= needed_zat =>
        {
            return Err(ZcashError::Unspendable { amount_zat: unspendable_zat });
        }
        selected => selected?,
    };
    let normal_fee_zat = match chosen_zat {
        None => Some(selection.fee_zat),
        Some(_) => {
            select(&coins, request.amount, target_height, None).ok().map(|normal| normal.fee_zat)
        }
    };
    let mut left_out = Vec::new();
    if request.amount == SendAmount::Max {
        let overflow = coins.iter().skip(MAX_INPUTS).map(|coin| coin.value_zat);
        let overflow_zat = overflow.filter(|zat| *zat > marginal_zat).try_fold(0, add)?;
        for (zat, reason) in [
            (unconfirmed_zat, "that is not confirmed yet. Send it once it confirms."),
            (unspendable_zat, "of a kind Jelly cannot send, such as mining rewards."),
            (overflow_zat, "in coins that do not fit in one payment. Send the maximum again."),
        ] {
            if zat > 0 {
                left_out.push(format!("This leaves out {} {reason}", zec(zat)));
            }
        }
    }
    // Change to an address that pays nothing would tie it to the payment.
    let spenders = sources
        .into_iter()
        .filter(|source| selection.inputs.iter().any(|coin| coin.address == source.address))
        .collect();
    let payment = Payment {
        sources: spenders,
        to,
        target_height,
        expiry_height: expiry_at(target_height)?,
        inputs: selection.inputs.into_iter().cloned().collect(),
        amount_zat: selection.amount_zat,
        change_zat: selection.change_zat,
        fee_zat: selection.fee_zat,
        dropped_change_zat: selection.dropped_change_zat,
        left_out,
    };
    Ok(Resolved { payment, normal_fee_zat })
}

fn sources(watched: &[Watched], address_ids: &[i64]) -> Result<Vec<Source>, ZcashError> {
    let mut sources: Vec<Source> = Vec::with_capacity(address_ids.len());
    for &address_id in address_ids {
        let entry = watched
            .iter()
            .find(|entry| entry.address_id == address_id)
            .ok_or(ZcashError::Invalid(CHOOSE_SOURCE))?;
        sources.push(Source { address_id, address: entry.address.clone() });
    }
    Ok(sources)
}

fn select<'a>(
    coins: &[&'a Utxo],
    amount: SendAmount,
    target_height: u32,
    chosen_zat: Option<u64>,
) -> Result<Selection<'a>, ZcashError> {
    let wanted_zat = match amount {
        SendAmount::Exact { value } => Some(
            u64::try_from(value.base_units())
                .ok()
                .filter(|value| *value <= MAX_MONEY)
                .ok_or(ZcashError::Invalid("Enter a smaller Zcash amount."))?,
        ),
        SendAmount::Max => None,
    };
    if let Some(wanted_zat) = wanted_zat
        && wanted_zat < DUST_ZAT
    {
        return Err(ZcashError::Dust { amount_zat: wanted_zat });
    }
    let marginal_zat = marginal_fee(target_height);
    let mut inputs = Vec::new();
    let mut total_zat = 0;
    for coin in coins {
        if inputs.len() >= GRACE_ACTIONS && coin.value_zat <= marginal_zat {
            continue;
        }
        if inputs.len() == MAX_INPUTS {
            if wanted_zat.is_none() {
                break;
            }
            let mut largest_first = coins.to_vec();
            largest_first.sort_by_key(|coin| Reverse(coin.value_zat));
            if largest_first != coins {
                return select(&largest_first, amount, target_height, chosen_zat);
            }
            return Err(ZcashError::Invalid(
                "These addresses have too many inputs for one payment. Send a smaller amount \
                 first.",
            ));
        }
        total_zat = add(total_zat, coin.value_zat)?;
        inputs.push(*coin);
        if let Some(wanted_zat) = wanted_zat {
            let fee_zat = conventional_fee(target_height, inputs.len());
            if total_zat >= wanted_zat + chosen_zat.map_or(fee_zat, |chosen| chosen.max(fee_zat)) {
                break;
            }
        }
    }
    let fee_zat = paid_fee(conventional_fee(target_height, inputs.len()), chosen_zat)?;
    let Some(wanted_zat) = wanted_zat else {
        let needed_zat = DUST_ZAT + fee_zat;
        if total_zat < needed_zat {
            return Err(ZcashError::Funds { needed_zat, available_zat: total_zat });
        }
        let amount_zat = total_zat - fee_zat;
        return Ok(Selection { inputs, amount_zat, change_zat: 0, fee_zat, dropped_change_zat: 0 });
    };
    let needed_zat = wanted_zat + fee_zat;
    if total_zat < needed_zat {
        return Err(ZcashError::Funds { needed_zat, available_zat: total_zat });
    }
    let change_zat = total_zat - needed_zat;
    if change_zat < DUST_ZAT {
        return Ok(Selection {
            inputs,
            amount_zat: wanted_zat,
            change_zat: 0,
            fee_zat: fee_zat + change_zat,
            dropped_change_zat: change_zat,
        });
    }
    Ok(Selection { inputs, amount_zat: wanted_zat, change_zat, fee_zat, dropped_change_zat: 0 })
}
