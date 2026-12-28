//! The preview's fee is the expected cost, so it matches the quote the user saw. The worst
//! case is a detail row.

use alloy::hex;
use jelly_core::{Amount, TxDetail, TxPreview, TxWarning, TxWarningKind};

use crate::abi::{self, TokenCall};
use crate::error::EvmError;
use crate::fee::{FeeMarket, GasDoubt, GasSource};
use crate::params::EvmParams;
use crate::payload::EvmPayload;
use crate::send::{Plan, Purpose};
use crate::token::{TokenHolding, TokenTable};
use crate::units::{self, gwei};

pub(crate) fn of(
    plan: &Plan,
    built: &EvmPayload,
    tokens: &TokenTable,
    worst_case_fee_wei: u128,
) -> Result<TxPreview, EvmError> {
    let params = plan.params;
    let decimals = plan.asset.decimals();
    let asset_label = match plan.token {
        Some(TokenHolding { token, .. }) => match token.asset().coin() {
            Some(coin) => format!("{} ({})", coin.symbol(), params.token_standard),
            None => format!("{} token you added", params.token_standard),
        },
        None => params.symbol().to_owned(),
    };
    let amount_symbol = plan.asset.symbol();
    let calldata = &built.tx().input;
    let target = built.tx().to.into_to().unwrap_or(plan.to);
    let gas_source = match plan.gas.source() {
        GasSource::Estimated => "Estimated by the node",
        GasSource::UserOverride => "Set by hand",
        GasSource::Original => "Same as the original transaction",
    };

    let mut details = vec![
        TxDetail::new("Chain id", params.chain_id.to_string()),
        TxDetail::new("Asset", asset_label),
        TxDetail::new("Amount", format!("{} {amount_symbol}", plan.amount.format(decimals))),
        TxDetail::new("Recipient", plan.to.to_string()),
        TxDetail::new("Transaction to", target.to_string()),
        TxDetail::new("Value in wei", built.tx().value.to_string()),
        TxDetail::new("Nonce", plan.nonce.to_string()),
        TxDetail::new("Gas limit", plan.gas.limit().to_string()),
        TxDetail::new("Gas limit source", gas_source),
        TxDetail::new(
            "Max fee per gas",
            format!("{} ({} wei)", gwei(plan.fee.max_fee_per_gas()), plan.fee.max_fee_per_gas()),
        ),
        TxDetail::new(
            "Max priority fee per gas",
            format!(
                "{} ({} wei)",
                gwei(plan.fee.max_priority_fee_per_gas()),
                plan.fee.max_priority_fee_per_gas()
            ),
        ),
        TxDetail::new(
            "Max total fee",
            format!("{} ({worst_case_fee_wei} wei)", coins(worst_case_fee_wei, params)),
        ),
        TxDetail::new("Transaction type", "EIP-1559 (type 2)"),
        TxDetail::new(
            "Calldata",
            if calldata.is_empty() {
                String::from("None")
            } else {
                format!("0x{}", hex::encode(calldata))
            },
        ),
        TxDetail::new("Calldata bytes", calldata.len().to_string()),
    ];

    if let Some(TokenHolding { token, .. }) = plan.token {
        details.push(TxDetail::new("Token contract", token.address().to_string()));
        details.push(TxDetail::new("Token decimals", token.decimals().to_string()));
    }
    if params.has_l1_data_fee {
        details.push(TxDetail::new(
            "L1 data fee",
            format!("{} ({} wei)", coins(plan.data_fee_wei, params), plan.data_fee_wei),
        ));
    }
    let expected_fee_wei = plan.expected_fee_wei()?;
    if let Some(market) = plan.market {
        details.push(TxDetail::new("Base fee", gwei(market.base_fee_per_gas())));
        details.push(TxDetail::new(
            "Estimated fee",
            format!("{} ({expected_fee_wei} wei)", coins(expected_fee_wei, params)),
        ));
    }

    let native_cost_wei = plan.native_cost_wei()?;
    // The build refuses a plan the balance doesn't cover before it asks for a preview.
    let left_wei = plan.native_balance_wei - native_cost_wei;
    details.push(TxDetail::new(
        "Maximum total cost",
        if plan.token.is_some() {
            format!(
                "{} {amount_symbol} plus up to {} in gas",
                plan.amount.format(decimals),
                coins(worst_case_fee_wei, params)
            )
        } else {
            format!("Up to {}", coins(native_cost_wei, params))
        },
    ));
    details.push(TxDetail::new("Native balance after", coins(left_wei, params)));

    Ok(TxPreview {
        chain: params.chain,
        asset: plan.asset,
        from: vec![plan.from.to_string()],
        to: plan.to.to_string(),
        destination_tag: None,
        comment: None,
        amount: plan.amount,
        fee: Amount::from_base_units(expected_fee_wei),
        rent: None,
        details,
        warnings: warnings(plan, tokens, worst_case_fee_wei, left_wei),
    })
}

fn warnings(
    plan: &Plan,
    tokens: &TokenTable,
    worst_case_fee_wei: u128,
    left_wei: u128,
) -> Vec<TxWarning> {
    let params = plan.params;
    let is_cancel = plan.purpose == Purpose::Cancel;
    let mut warnings = Vec::new();

    if let Some(floor) = plan.replaces {
        let replacement = if is_cancel {
            format!(
                "This cancels the transaction at nonce {} by sending nothing to yourself in its place. Only one can confirm. If the original confirms first, this one never runs and costs nothing.",
                plan.nonce
            )
        } else {
            format!("This replaces the transaction at nonce {}. Only one can confirm.", plan.nonce)
        };
        warnings.push(TxWarning::new(
            TxWarningKind::Replacement,
            format!(
                "{replacement} The maximum fee is {} per gas. The required minimum is {}.",
                gwei(plan.fee.max_fee_per_gas()),
                gwei(floor.max_fee_per_gas())
            ),
        ));
    }
    if let Some(original) = plan.reduced_from {
        warnings.push(TxWarning::new(
            TxWarningKind::Replacement,
            format!(
                "The higher fee reduces the payment to {} instead of {}.",
                params.chain.format_amount(plan.amount),
                params.chain.format_amount(original)
            ),
        ));
    }
    if let Some(message) = price_warning(plan) {
        warnings.push(TxWarning::new(TxWarningKind::Caution, message));
    }
    match plan.gas_doubt {
        Some(GasDoubt::Reverts) if !is_cancel => warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            "The network expects this transaction to fail. It would still cost its fee.",
        )),
        Some(GasDoubt::Short { estimate }) => warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            format!(
                "The network expects this to need {estimate} gas. With a limit of {}, it is likely to fail and still cost its fee.",
                plan.gas.limit()
            ),
        )),
        // One that fails still takes the nonce, which is all a cancel is for.
        None | Some(GasDoubt::Reverts) => {}
    }
    if plan.has_old_tip {
        warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            "No endpoint has a block from the last two minutes. The balance may be out of date, and this transaction may not reach the network. Check your endpoints and the clock of this device.",
        ));
    }
    if let Some(calldata) = &plan.calldata {
        warnings.push(token_call_warning(plan, tokens, calldata).unwrap_or_else(|| {
            TxWarning::new(
                TxWarningKind::Caution,
                "This also calls the recipient's contract with your custom data. Check the data before signing.",
            )
        }));
    }
    if plan.amount.is_zero() && plan.calldata.is_none() && !is_cancel {
        warnings.push(TxWarning::new(TxWarningKind::Caution, "The transfer amount is zero."));
    }
    if plan.to == plan.from && !is_cancel {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            "You are sending to the same address. You will still pay gas.",
        ));
    }
    if tokens.at(plan.to).is_some() {
        warnings.push(TxWarning::new(
            TxWarningKind::LostFunds,
            "This recipient is a token contract. Funds sent here may be unrecoverable.",
        ));
    }
    if let Some(message) = nonce_warning(plan) {
        warnings.push(TxWarning::new(TxWarningKind::Caution, message));
    }
    if plan.should_send_max && plan.token.is_none() {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "At the maximum gas fee, this leaves {} and costs {} in fees.",
                coins(left_wei, params),
                coins(worst_case_fee_wei, params)
            ),
        ));
    } else if left_wei < worst_case_fee_wei {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "This leaves {}, less than the {} fee. You may need more funds to send again.",
                coins(left_wei, params),
                coins(worst_case_fee_wei, params)
            ),
        ));
    }
    if plan.token.is_some() && plan.should_send_max {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!("Sending all tokens still requires {} for gas.", params.symbol()),
        ));
    }
    warnings
}

fn price_warning(plan: &Plan) -> Option<String> {
    let base_fee_per_gas = plan.market.map(FeeMarket::base_fee_per_gas)?;
    let cap = plan.fee.max_fee_per_gas();
    let Some(headroom) = cap.checked_sub(base_fee_per_gas) else {
        return Some(format!(
            "The maximum fee of {} per gas is below the current base fee of {}. The transaction waits until the base fee drops.",
            gwei(cap),
            gwei(base_fee_per_gas)
        ));
    };
    let earned = headroom.min(plan.fee.max_priority_fee_per_gas());
    let least = plan.params.min_priority_fee_wei;
    (earned < least).then(|| {
        format!(
            "Block producers would earn {} per gas from this, and few accept less than {}. The transaction may wait a long time.",
            gwei(earned),
            gwei(least)
        )
    })
}

/// Names whom the pasted data pays, or lets spend, which nobody reads out of its hex.
fn token_call_warning(plan: &Plan, tokens: &TokenTable, calldata: &[u8]) -> Option<TxWarning> {
    let token = tokens.at(plan.to);
    let symbol = token.map_or("this contract's token", |token| token.asset().symbol());
    let amount = |value| match (units::to_u128("amount", value), token) {
        (Ok(units), Some(token)) => {
            format!("{} {symbol}", Amount::from_base_units(units).format(token.decimals()))
        }
        (Ok(units), None) => format!("{units} units of {symbol}"),
        (Err(_), _) => format!("an unlimited amount of {symbol}"),
    };
    let call = abi::decode_token_call(calldata)?;
    let takes_nothing = match call {
        TokenCall::Transfer { .. } => false,
        TokenCall::Approval { value, .. } => value.is_zero(),
        TokenCall::ApprovalForAll { is_approved, .. } => !is_approved,
    };
    let kind = if takes_nothing { TxWarningKind::Caution } else { TxWarningKind::LostFunds };
    let message = match call {
        TokenCall::Transfer { from: None, to, value } => {
            format!("The custom data sends {} from your address to {to}.", amount(value))
        }
        TokenCall::Transfer { from: Some(from), to, value } => {
            format!("The custom data sends {} from {from} to {to}.", amount(value))
        }
        TokenCall::Approval { spender, value } if value.is_zero() => format!(
            "The custom data takes back the permission of {spender} to spend {symbol} from your address."
        ),
        TokenCall::Approval { spender, value } => format!(
            "The custom data lets {spender} spend {} from your address, now or later, until you revoke it.",
            amount(value)
        ),
        TokenCall::ApprovalForAll { operator, is_approved: true } => format!(
            "The custom data lets {operator} take every token of this contract from your address, now or later, until you revoke it."
        ),
        TokenCall::ApprovalForAll { operator, is_approved: false } => format!(
            "The custom data takes back the permission of {operator} to move this contract's tokens from your address."
        ),
    };
    Some(TxWarning::new(kind, message))
}

fn nonce_warning(plan: &Plan) -> Option<String> {
    let nonce = plan.nonce;
    if plan.position.is_used {
        return Some(format!(
            "Nonce {nonce} has already been used, so this transaction cannot confirm. The next free one is nonce {}.",
            plan.next_nonce
        ));
    }
    if let Some(gap) = plan.position.gap {
        return Some(format!(
            "This transaction cannot confirm until another one fills nonce {gap}, and none from this wallet does."
        ));
    }
    if let Some((earlier, to)) = plan.position.earlier
        && plan.purpose != Purpose::Send
    {
        return Some(format!(
            "An earlier transaction to {to}, at nonce {earlier}, has not been seen in a block yet. This one cannot confirm before it, so speed up that one first."
        ));
    }
    let later = plan.position.later.filter(|_| plan.replaces.is_none())?;
    Some(format!(
        "This fills nonce {nonce}, which the transaction at nonce {later} is waiting for. If another wallet has already sent one at nonce {nonce}, only one of the two can confirm."
    ))
}

fn coins(wei: u128, params: &EvmParams) -> String {
    params.chain.format_amount(Amount::from_base_units(wei))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{BSC, ETHEREUM, POLYGON};

    #[test]
    fn rendering_uses_the_scale_of_the_coin_being_shown() {
        assert_eq!(coins(1_000_000_000_000_000_000, &ETHEREUM), "1 ETH");
        assert_eq!(coins(630_000_000_000_000, &BSC), "0.00063 BNB");
        assert_eq!(coins(11_718_000_000_000_000, &POLYGON), "0.011718 POL");
    }
}
