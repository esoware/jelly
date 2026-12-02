//! The instruction rows are decoded from the bytes that will be signed, not from the
//! request.

use jelly_core::{Amount, AssetId, TxDetail, TxPreview, TxWarning, TxWarningKind};
use solana_message::VersionedMessage;
use solana_system_interface::program::ID as SYSTEM_PROGRAM;

use crate::config::CHAIN;
use crate::error::SolanaError;
use crate::fee::{LAMPORTS_PER_SIGNATURE, UnitSource};
use crate::payload::SolanaPayload;
use crate::program;
use crate::rent::RentQuote;
use crate::route::Leg;
use crate::send::Plan;
use crate::sign;

/// `base_units` of `asset` at the asset's own scale, followed by its symbol.
fn amount_text(asset: AssetId, base_units: u64) -> String {
    format!("{} {}", Amount::from(base_units).format(asset.decimals()), asset.coin().symbol())
}

pub(crate) fn sol_text(lamports: u64) -> String {
    CHAIN.format_amount(Amount::from(lamports))
}

/// SOL and lamports both, as every fee row in a preview shows them.
pub(crate) fn lamports_text(lamports: u64) -> String {
    format!("{} ({lamports} lamports)", sol_text(lamports))
}

/// `remainder` is the lamports the transfer leaves the payer.
pub(crate) fn of(
    plan: &Plan,
    payload: &SolanaPayload,
    remainder: u64,
) -> Result<TxPreview, SolanaError> {
    Ok(TxPreview {
        chain: CHAIN,
        asset: plan.route.leg.asset(),
        from: vec![plan.route.payer.to_string()],
        to: plan.route.recipient.to_string(),
        destination_tag: None,
        amount: Amount::from(plan.amount),
        fee: Amount::from(plan.fee()?),
        rent: plan.token_account_rent.map(|rent| Amount::from(rent.lamports())),
        details: details(plan, payload)?,
        warnings: warnings(plan, remainder),
    })
}

fn details(plan: &Plan, payload: &SolanaPayload) -> Result<Vec<TxDetail>, SolanaError> {
    let unit_source = match plan.units.source() {
        UnitSource::Simulated => "Measured by simulation",
        UnitSource::Cached => "Measured earlier this session",
        UnitSource::Compiled => "Fallback estimate",
    };
    let mut details = vec![
        TxDetail::new("Fee payer", plan.route.payer.to_string()),
        TxDetail::new("Recipient", plan.route.recipient.to_string()),
        TxDetail::new("Amount", amount_text(plan.route.leg.asset(), plan.amount)),
        TxDetail::new("Recent blockhash", plan.blockhash.to_string()),
        TxDetail::new("Valid until block height", plan.expiry_height.to_string()),
        TxDetail::new("Base fee", lamports_text(LAMPORTS_PER_SIGNATURE)),
        TxDetail::new("Compute unit limit", plan.units.limit().to_string()),
        TxDetail::new("Compute unit limit source", unit_source),
        TxDetail::new(
            "Priority price",
            format!("{} micro-lamports per compute unit", plan.pricing.micro_lamports_per_unit),
        ),
        TxDetail::new("Priority fee", lamports_text(plan.priority_fee()?)),
        TxDetail::new("Fee", lamports_text(plan.fee()?)),
    ];
    if let Some(rent) = plan.token_account_rent {
        details.push(TxDetail::new("Token account rent", lamports_text(rent.lamports())));
    }
    details.push(TxDetail::new("Total SOL debited", lamports_text(plan.lamports_out()?)));
    details.push(TxDetail::new("SOL balance", lamports_text(plan.balances.lamports)));
    token_details(plan, &mut details);
    message_details(payload, &mut details);
    Ok(details)
}

fn token_details(plan: &Plan, details: &mut Vec<TxDetail>) {
    let Leg::Token { token, source, destination } = plan.route.leg else { return };
    details.push(TxDetail::new("Mint", token.mint().to_string()));
    details.push(TxDetail::new("Token decimals", token.decimals().to_string()));
    details.push(TxDetail::new("Token program", token.program().to_string()));
    details.push(TxDetail::new("Source token account", source.to_string()));
    let suffix = if plan.route.is_account_creation() { ", created here" } else { "" };
    details.push(TxDetail::new("Destination token account", format!("{destination}{suffix}")));
    if let Some(balance) = plan.balances.token_spendable {
        details.push(TxDetail::new("Spendable token balance", amount_text(token.asset(), balance)));
    }
}

fn message_details(payload: &SolanaPayload, details: &mut Vec<TxDetail>) {
    if let VersionedMessage::V0(message) = payload.message() {
        details.push(TxDetail::new("Message version", "v0"));
        details.push(TxDetail::new("Account keys", message.account_keys.len().to_string()));
        for decoded in program::decode_message(message) {
            details.push(TxDetail::new(
                format!("Instruction {}", decoded.index),
                format!("{}: {}", decoded.program, decoded.summary),
            ));
        }
    }
    details.push(TxDetail::new(
        "Serialized size",
        format!("{} bytes", sign::signed_size(payload.message_bytes().len())),
    ));
}

fn warnings(plan: &Plan, remainder: u64) -> Vec<TxWarning> {
    let mut warnings = Vec::new();
    if let Some(rent) = plan.token_account_rent {
        warnings.push(TxWarning::new(
            TxWarningKind::AccountActivation,
            format!(
                "This creates the recipient's token account with a {} rent deposit. Only the recipient can reclaim it.",
                lamports_text(rent.lamports())
            ),
        ));
    }
    if plan.account_rent.is_ceiling() || plan.token_account_rent.is_some_and(RentQuote::is_ceiling)
    {
        warnings.push(TxWarning::new(
            TxWarningKind::Estimated,
            "Rent could not be checked. This estimate uses Jelly's fallback ceiling.",
        ));
    }
    if plan.units.is_fallback() {
        warnings.push(TxWarning::new(
            TxWarningKind::Estimated,
            "Simulation failed. A fallback compute limit determines the priority fee.",
        ));
    }
    if plan.pricing.is_capped {
        warnings.push(TxWarning::new(
            TxWarningKind::Estimated,
            "The quoted priority fee exceeds Jelly's limit. This estimate uses the limit.",
        ));
    }
    if matches!(plan.route.leg, Leg::Native) {
        recipient_warnings(plan, &mut warnings);
    }
    rent_warnings(plan, remainder, &mut warnings);
    warnings
}

/// Only for native transfers, because the build already refused any token recipient
/// the tokens couldn't safely reach.
///
/// A wallet address is owned by the system program. Lamports sent to an account any
/// other program owns are lost unless that program can move them, and sending SOL to a
/// token account is the classic way to lose it. A program-derived address is off the
/// curve, and SOL sent to one is recoverable only if the owning program allows it.
/// Both are warnings, not refusals, because a program can be paid on purpose.
fn recipient_warnings(plan: &Plan, warnings: &mut Vec<TxWarning>) {
    if let Some(owner) = plan.recipient_program.filter(|owner| *owner != SYSTEM_PROGRAM) {
        warnings.push(TxWarning::new(
            TxWarningKind::AmbiguousAddress,
            format!(
                "Program {owner} controls this recipient account. You may lose access to funds sent here unless the program allows withdrawals."
            ),
        ));
    }
    if !plan.route.recipient.is_on_curve() {
        warnings.push(TxWarning::new(
            TxWarningKind::AmbiguousAddress,
            "This address has no private key and may belong to a program. Funds are recoverable only if that program allows withdrawals.",
        ));
    }
}

/// Rent is no longer collected, but a transaction that would leave a nonzero balance
/// below the rent-exempt minimum fails, and an emptied account is removed.
fn rent_warnings(plan: &Plan, remainder: u64, warnings: &mut Vec<TxWarning>) {
    let is_native = matches!(plan.route.leg, Leg::Native);
    if plan.should_send_max && is_native {
        warnings.push(TxWarning::new(
            TxWarningKind::RentExemption,
            "This empties the account. Solana may remove it, but you can fund the same address again.",
        ));
    } else if remainder > 0 && remainder < plan.account_rent.lamports() {
        warnings.push(TxWarning::new(
            TxWarningKind::RentExemption,
            format!(
                "This leaves {}, below the {} rent minimum. The network will reject this transfer.",
                sol_text(remainder),
                sol_text(plan.account_rent.lamports())
            ),
        ));
    }
    if is_native
        && !plan.route.has_destination_account
        && plan.amount < plan.account_rent.lamports()
    {
        warnings.push(TxWarning::new(
            TxWarningKind::RentExemption,
            format!(
                "The recipient needs a new account. The network will reject {} because it is below the {} rent minimum.",
                sol_text(plan.amount),
                sol_text(plan.account_rent.lamports())
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::TokenId;

    use super::*;

    #[test]
    fn a_figure_names_its_asset_at_the_assets_own_scale() {
        assert_eq!(sol_text(1_000_000), "0.001 SOL");
        assert_eq!(lamports_text(5_000), "0.000005 SOL (5000 lamports)");
        assert_eq!(amount_text(AssetId::Token(TokenId::UsdcSpl), 1_500_000), "1.5 USDC");
    }
}
