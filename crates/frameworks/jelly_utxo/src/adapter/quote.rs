use jelly_core::{Amount, FeeQuote, FeeRate, FeeSelection, LevelFee};

use crate::adapter::market::FeeContext;
use crate::adapter::send::{self, Plan};
use crate::error::UtxoError;
use crate::fee::fee_for;
use crate::params::UtxoParams;
use crate::utxo::value_of;
use crate::weight::predict_weight;

fn price(
    params: &UtxoParams,
    plan: &Plan,
    fee_context: &FeeContext,
    rate: FeeRate,
) -> Result<(Amount, Option<Amount>), UtxoError> {
    match send::build(params, fee_context, plan, rate) {
        Ok(built) => {
            let paid = value_of(&built.payload.unsigned_tx().output[0]);
            Ok((built.payload.fee(), plan.is_send_max().then_some(paid)))
        }
        Err(UtxoError::InsufficientFunds { .. } | UtxoError::Held { .. })
            if !plan.is_send_max() =>
        {
            let change = plan.change_script();
            let predicted =
                predict_weight([change.kind()], [plan.to_script(), change.script_pubkey()]);
            Ok((fee_for(rate, predicted), None))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn quote(
    params: &UtxoParams,
    plan: &Plan,
    fee_context: &FeeContext,
    rate: FeeRate,
) -> Result<FeeQuote, UtxoError> {
    let (fee, max_amount) = price(params, plan, fee_context, rate)?;
    let levels = level_fees(params, fee_context, |level_rate| {
        if level_rate == rate {
            return Ok(fee);
        }
        price(params, plan, fee_context, level_rate).map(|(level_fee, _)| level_fee)
    });
    Ok(FeeQuote { fee, custom: Some(custom(rate)), max_amount, levels })
}

pub(super) fn level_fees(
    params: &UtxoParams,
    fee_context: &FeeContext,
    fee_at: impl Fn(FeeRate) -> Result<Amount, UtxoError>,
) -> Vec<LevelFee> {
    if !fee_context.is_market_read {
        return Vec::new();
    }
    let mut levels: Vec<LevelFee> = params
        .fee_levels()
        .iter()
        .filter_map(|&level| {
            let fee = fee_at(fee_context.level(level)).ok()?;
            let target_blocks = fee_context.target_blocks.map(|targets| level.pick(targets));
            Some(LevelFee { level, fee, target_blocks })
        })
        .collect();
    // Levels that cost the same don't confirm any sooner.
    if levels.first().map(|slowest| slowest.fee) == levels.last().map(|fastest| fastest.fee) {
        for row in &mut levels {
            row.target_blocks = None;
        }
    }
    levels
}

pub(super) fn custom(rate: FeeRate) -> FeeSelection {
    FeeSelection::Rate { rate: rate.format_sat_per_vb() }
}
