//! The preview's fee is the expected cost, so it matches the quote the user saw. The worst
//! case is a detail row.

use alloy::hex;
use jelly_core::{Amount, TxDetail, TxPreview, TxWarning, TxWarningKind};

use crate::abi::{self, TokenCall};
use crate::error::EvmError;
use crate::fee::{FeeMarket, GasSource, OperatorFee, StackFees};
use crate::params::EvmParams;
use crate::payload::EvmPayload;
use crate::send::Plan;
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
    let StackFees { l1_data_wei, operator: OperatorFee { expected_wei: operator_wei, .. } } =
        plan.stack_fees;
    if params.has_l1_data_fee {
        details.push(TxDetail::new(
            "L1 data fee",
            format!("{} ({l1_data_wei} wei)", coins(l1_data_wei, params)),
        ));
    }
    if operator_wei > 0 {
        details.push(TxDetail::new(
            "Operator fee",
            format!("{} ({operator_wei} wei)", coins(operator_wei, params)),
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
    let mut warnings = Vec::new();

    if let Some(floor) = plan.replaces {
        let replacement = if plan.is_cancel {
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
    if let Some(missing) = plan.missing_nonce {
        warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            format!(
                "This transaction cannot confirm before one at nonce {missing}, which this wallet did not send."
            ),
        ));
    }
    if let Some(earlier) = plan.waits_for {
        warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            format!(
                "An earlier transaction, at nonce {earlier}, is still pending. This one cannot confirm before it, so speed up that one first."
            ),
        ));
    }
    if let Some(base_fee) = plan.market.map(FeeMarket::base_fee_per_gas)
        && let Ok(paid) = plan.fee.expected_cost_wei(1, base_fee)
        && let least = base_fee.saturating_add(params.min_priority_fee_wei)
        && paid < least
    {
        warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            format!(
                "This pays {} per gas. The network asks for {} now, so the transaction may wait until fees drop.",
                gwei(paid),
                gwei(least)
            ),
        ));
    }
    if let Some(warning) = &plan.gas_warning {
        warnings.push(TxWarning::new(TxWarningKind::Caution, warning.clone()));
    }
    if let Some(calldata) = &plan.calldata {
        warnings.push(calldata_warning(plan, tokens, calldata));
    }
    if plan.amount.is_zero() && plan.calldata.is_none() && !plan.is_cancel {
        warnings.push(TxWarning::new(TxWarningKind::Caution, "The transfer amount is zero."));
    }
    if plan.to == plan.from && !plan.is_cancel {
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
    if plan.is_nonce_pinned && plan.replaces.is_none() {
        warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            format!(
                "You set nonce {} manually. A used nonce cannot confirm. A higher nonce must wait for earlier transactions.",
                plan.nonce
            ),
        ));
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

/// Names whom the pasted data pays, or lets spend, which nobody reads out of its hex.
fn calldata_warning(plan: &Plan, tokens: &TokenTable, calldata: &[u8]) -> TxWarning {
    let token = tokens.at(plan.to);
    let symbol = token.map_or("this contract's token", |token| token.asset().symbol());
    let amount = |value| match (units::to_u128("amount", value), token) {
        (Ok(units), Some(token)) => {
            format!("{} {symbol}", Amount::from_base_units(units).format(token.decimals()))
        }
        (Ok(units), None) => format!("{units} units of {symbol}"),
        (Err(_), _) => format!("an unlimited amount of {symbol}"),
    };
    let message = match abi::decode_token_call(calldata) {
        Some(TokenCall::transfer(call)) => {
            format!("The custom data sends {} to {}.", amount(call.value), call.to)
        }
        Some(TokenCall::transferFrom(call)) => {
            format!(
                "The custom data sends {} from {} to {}.",
                amount(call.value),
                call.from,
                call.to
            )
        }
        Some(TokenCall::approve(call)) if !call.value.is_zero() => format!(
            "The custom data lets {} spend {} from your address, now or later, until you revoke it.",
            call.spender,
            amount(call.value)
        ),
        Some(TokenCall::setApprovalForAll(call)) if call.approved => format!(
            "The custom data lets {} take every token of this contract from your address, now or later, until you revoke it.",
            call.operator
        ),
        None | Some(TokenCall::approve(_) | TokenCall::setApprovalForAll(_)) => {
            return TxWarning::new(
                TxWarningKind::Caution,
                "This also calls the recipient's contract with your custom data. Check the data before signing.",
            );
        }
    };
    TxWarning::new(TxWarningKind::LostFunds, message)
}

fn coins(wei: u128, params: &EvmParams) -> String {
    params.chain.format_amount(Amount::from_base_units(wei))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{BSC, ETHEREUM, POLYGON};

    #[test]
    fn rendering_uses_the_scale_of_the_unit_being_shown() {
        assert_eq!(gwei(30_000_000_000), "30 gwei");
        assert_eq!(gwei(1_250_000_000), "1.25 gwei");
        assert_eq!(gwei(0), "0 gwei");
        assert_eq!(coins(1_000_000_000_000_000_000, &ETHEREUM), "1 ETH");
        assert_eq!(coins(630_000_000_000_000, &BSC), "0.00063 BNB");
        assert_eq!(coins(11_718_000_000_000_000, &POLYGON), "0.011718 POL");
    }
}
