use jelly_core::{AssetId, Clock, FeeSelection, SendAmount, TxRequest};
use zcash_primitives::transaction::fees::zip317::{GRACE_ACTIONS, marginal_fee};
use zcash_protocol::{
    consensus::{BlockHeight, MAIN_NETWORK},
    value::MAX_MONEY,
};

use crate::address::script;
use crate::client::ZcashClient;
use crate::coins::{Coin, Coins};
use crate::config::{CHAIN, DUST_ZAT, MAX_INPUTS, expiry_at};
use crate::entry::ENTRY;
use crate::error::ZcashError;
use crate::fee::{conventional_fee, paid_fee};
use crate::payload::{LeftOut, Payment, Source, Utxo};
use crate::state::States;
use crate::watched::Watched;
use crate::zat::add;

const CHOOSE_SOURCE: &str = "Choose a Zcash source address.";

#[derive(Debug)]
struct Selection {
    inputs: Vec<Utxo>,
    amount_zat: u64,
    change_zat: u64,
    fee_zat: u64,
    dropped_change_zat: u64,
    /// The coins a payment of the maximum has no room for.
    overflow_count: usize,
    overflow_zat: u64,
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
    states.ensure_readable()?;
    if request.asset != AssetId::Native(CHAIN) {
        return Err(ZcashError::Invalid("Choose Zcash."));
    }
    let chosen_zat = chosen_fee_zat(&request.fee)?;
    let amount = wanted(request.amount)?;
    let sources = sources(watched, &request.from_address_ids)?;
    let Some(change) = sources.first() else {
        return Err(ZcashError::Invalid(CHOOSE_SOURCE));
    };
    let to = ENTRY.validate_address(&request.to)?.into_value();
    let tip = client.signing_tip(clock).await?;
    let target_height = tip.height.checked_add(1).ok_or(ZcashError::Protocol)?;
    let mut coins = Coins::read(client, states, &sources).await?;
    let choice = Choice { amount, target_height, to: &to, change_address: &change.address };
    let selection = loop {
        let selected = choice.select(coins.spendable()?, chosen_zat);
        let selection = selected.map_err(|error| explained(error, &coins))?;
        if coins.prove(&selection.inputs).await? {
            break selection;
        }
    };
    let normal_fee_zat = match chosen_zat {
        None => Some(selection.fee_zat),
        Some(_) => choice.select(coins.spendable()?, None).ok().map(|normal| normal.fee_zat),
    };
    let left_out = match request.amount {
        SendAmount::Exact { .. } => LeftOut::default(),
        SendAmount::Max => LeftOut {
            unconfirmed_zat: coins.unconfirmed_zat,
            rewards_zat: coins.rewards_zat,
            overflow_count: selection.overflow_count,
            overflow_zat: selection.overflow_zat,
        },
    };
    let moved: Vec<Source> = sources
        .into_iter()
        .enumerate()
        .filter(|(position, source)| {
            (*position == 0 && selection.change_zat > 0)
                || selection.inputs.iter().any(|coin| coin.address == source.address)
        })
        .map(|(_, source)| source)
        .collect();
    let payment = Payment {
        sources: moved,
        to,
        target_height,
        expiry_height: expiry_at(target_height)?,
        inputs: selection.inputs,
        amount_zat: selection.amount_zat,
        change_zat: selection.change_zat,
        fee_zat: selection.fee_zat,
        dropped_change_zat: selection.dropped_change_zat,
        left_out,
    };
    payment.validate()?;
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

/// `None` for the maximum.
fn wanted(amount: SendAmount) -> Result<Option<u64>, ZcashError> {
    let SendAmount::Exact { value } = amount else { return Ok(None) };
    let wanted_zat = u64::try_from(value.base_units())
        .ok()
        .filter(|value| *value <= MAX_MONEY)
        .ok_or(ZcashError::Invalid("Enter a smaller Zcash amount."))?;
    if wanted_zat < DUST_ZAT {
        return Err(ZcashError::Dust { amount_zat: wanted_zat });
    }
    Ok(Some(wanted_zat))
}

/// Names the coins that would have made up a shortfall.
fn explained(error: ZcashError, coins: &Coins<'_>) -> ZcashError {
    let ZcashError::Funds { needed_zat, available_zat } = error else { return error };
    let Coins { unconfirmed_zat, rewards_zat, .. } = *coins;
    if unconfirmed_zat > 0 && available_zat + unconfirmed_zat >= needed_zat {
        ZcashError::Unconfirmed { amount_zat: unconfirmed_zat }
    } else if rewards_zat > 0 && available_zat + unconfirmed_zat + rewards_zat >= needed_zat {
        ZcashError::MiningRewards { amount_zat: rewards_zat }
    } else {
        error
    }
}

struct Choice<'a> {
    /// `None` for the maximum.
    amount: Option<u64>,
    target_height: u32,
    to: &'a str,
    change_address: &'a str,
}

impl Choice<'_> {
    fn select(&self, coins: &[Coin], chosen_zat: Option<u64>) -> Result<Selection, ZcashError> {
        let largest_first = largest_first(coins);
        let Some(wanted_zat) = self.amount else {
            return self.sweep(&largest_first, chosen_zat);
        };
        let mut settled_first = largest_first.clone();
        settled_first.sort_by_key(|coin| (self.is_worthless(coin), coin.depth));
        // The largest coins can fit where the settled ones are too many.
        for ordered in [settled_first, largest_first] {
            if let Some(selection) = self.gather(&ordered, wanted_zat, chosen_zat)? {
                return Ok(selection);
            }
        }
        Err(ZcashError::Invalid(
            "These addresses have too many inputs for one payment. Send a smaller amount first.",
        ))
    }

    /// Past the grace actions each input costs the marginal fee, so a coin worth no more adds
    /// nothing.
    fn is_worthless(&self, coin: &Coin) -> bool {
        let target_height = BlockHeight::from_u32(self.target_height);
        coin.utxo.value_zat <= u64::from(marginal_fee(&MAIN_NETWORK, target_height))
    }

    /// `None` when the payment takes more coins than one transaction holds.
    fn gather(
        &self,
        ordered: &[&Coin],
        wanted_zat: u64,
        chosen_zat: Option<u64>,
    ) -> Result<Option<Selection>, ZcashError> {
        let outputs = [&script(self.to), &script(self.change_address)];
        let mut inputs = Vec::new();
        let mut total_zat = 0;
        let mut conventional_zat = conventional_fee(self.target_height, &inputs, &outputs)?;
        for coin in ordered {
            if total_zat >= wanted_zat + chosen_zat.unwrap_or_default().max(conventional_zat) {
                break;
            }
            if inputs.len() >= GRACE_ACTIONS && self.is_worthless(coin) {
                continue;
            }
            if inputs.len() == MAX_INPUTS {
                return Ok(None);
            }
            total_zat = add(total_zat, coin.utxo.value_zat)?;
            inputs.push(coin.utxo.clone());
            conventional_zat = conventional_fee(self.target_height, &inputs, &outputs)?;
        }
        let fee_zat = paid_fee(self.target_height, conventional_zat, chosen_zat)?;
        let needed_zat = wanted_zat + fee_zat;
        let change_zat = total_zat
            .checked_sub(needed_zat)
            .ok_or(ZcashError::Funds { needed_zat, available_zat: total_zat })?;
        let dropped_change_zat = if change_zat < DUST_ZAT { change_zat } else { 0 };
        Ok(Some(Selection {
            inputs,
            amount_zat: wanted_zat,
            change_zat: change_zat - dropped_change_zat,
            fee_zat: fee_zat + dropped_change_zat,
            dropped_change_zat,
            overflow_count: 0,
            overflow_zat: 0,
        }))
    }

    fn sweep(
        &self,
        largest_first: &[&Coin],
        chosen_zat: Option<u64>,
    ) -> Result<Selection, ZcashError> {
        let worth_spending: Vec<&Utxo> = largest_first
            .iter()
            .enumerate()
            .filter(|(position, coin)| *position < GRACE_ACTIONS || !self.is_worthless(coin))
            .map(|(_, coin)| &coin.utxo)
            .collect();
        let (spent, overflow) = worth_spending.split_at(worth_spending.len().min(MAX_INPUTS));
        let total = |coins: &[&Utxo]| {
            coins.iter().try_fold(0, |total_zat, coin| add(total_zat, coin.value_zat))
        };
        let inputs: Vec<Utxo> = spent.iter().copied().cloned().collect();
        let conventional_zat = conventional_fee(self.target_height, &inputs, &[&script(self.to)])?;
        let fee_zat = paid_fee(self.target_height, conventional_zat, chosen_zat)?;
        let needed_zat = DUST_ZAT + fee_zat;
        let total_zat = total(spent)?;
        if total_zat < needed_zat {
            return Err(ZcashError::Funds { needed_zat, available_zat: total_zat });
        }
        Ok(Selection {
            inputs,
            amount_zat: total_zat - fee_zat,
            change_zat: 0,
            fee_zat,
            dropped_change_zat: 0,
            overflow_count: overflow.len(),
            overflow_zat: total(overflow)?,
        })
    }
}

fn largest_first(coins: &[Coin]) -> Vec<&Coin> {
    let mut ordered: Vec<&Coin> = coins.iter().collect();
    ordered.sort_by(|left, right| {
        let (left, right) = (&left.utxo, &right.utxo);
        right
            .value_zat
            .cmp(&left.value_zat)
            .then_with(|| left.txid.cmp(&right.txid))
            .then(left.index.cmp(&right.index))
    });
    ordered
}
