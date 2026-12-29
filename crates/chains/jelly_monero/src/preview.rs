use jelly_core::{Amount, TxDetail, TxPreview, TxWarning, TxWarningKind};
use monero_address::AddressType;

use crate::fee::{MoneroPriority, PAYMENT_AND_CHANGE};
use crate::params::{ASSET, CHAIN, FEE_RATE_UNIT, RING_LEN};
use crate::send::{Built, Plan};

const STALE_SCAN_WARN_BLOCKS: u64 = 720;

pub(crate) fn of(plan: &Plan, built: &Built, ring_height: u64) -> TxPreview {
    TxPreview {
        chain: CHAIN,
        asset: ASSET,
        from: vec![plan.from.clone()],
        to: plan.recipient.to_string(),
        destination_tag: None,
        comment: None,
        amount: Amount::from(built.sent_piconero),
        fee: Amount::from(built.fee_piconero),
        rent: None,
        details: details(plan, built, ring_height),
        warnings: warnings(plan, built),
    }
}

fn details(plan: &Plan, built: &Built, ring_height: u64) -> Vec<TxDetail> {
    let address_type = match plan.recipient.kind() {
        AddressType::Legacy => "Standard address",
        AddressType::Subaddress => "Subaddress",
        AddressType::LegacyIntegrated(_) => "Integrated address",
        AddressType::Featured { .. } => "Featured address",
    };
    let mut details = vec![
        TxDetail::new("Ring size", RING_LEN.to_string()),
        TxDetail::new("Inputs", built.input_count.to_string()),
        TxDetail::new("Outputs", format!("{PAYMENT_AND_CHANGE} (payment and change)")),
        TxDetail::new("Change", CHAIN.format_amount(Amount::from(built.change_piconero))),
        TxDetail::new(
            "Change goes to",
            format!("Account {} primary address", plan.subaddress.major),
        ),
        TxDetail::new(
            "Total debited",
            CHAIN.format_amount(Amount::from(built.input_sum_piconero - built.change_piconero)),
        ),
        TxDetail::new("Fee rate", format!("{} {FEE_RATE_UNIT}", plan.rate.per_weight())),
        TxDetail::new("Decoys chosen at height", ring_height.to_string()),
        TxDetail::new("Decoy data from", "The connected node, which can weaken your privacy"),
        TxDetail::new("Address type", address_type),
    ];
    // wallet2's names. This can differ from the level, as when the normal level finds
    // the chain quiet.
    if let Some(priority) = plan.priority {
        let priority = match priority {
            MoneroPriority::Unimportant => "Unimportant",
            MoneroPriority::Normal => "Normal",
            MoneroPriority::Elevated => "Elevated",
        };
        details.push(TxDetail::new("Priority", priority));
    }
    let set_aside = [
        ("Still locked", plan.balance.locked()),
        ("Set aside for pending sends", plan.balance.reserved()),
    ];
    for (label, amount) in set_aside.into_iter().filter(|(_, amount)| !amount.is_zero()) {
        details.push(TxDetail::new(label, CHAIN.format_amount(amount)));
    }
    details
}

fn warnings(plan: &Plan, built: &Built) -> Vec<TxWarning> {
    let mut warnings = Vec::new();
    if plan.scan_gap > STALE_SCAN_WARN_BLOCKS {
        warnings.push(TxWarning::new(
            TxWarningKind::Estimated,
            format!(
                "This balance may be outdated. The wallet has not scanned the latest {} blocks.",
                plan.scan_gap
            ),
        ));
    }
    if built.change_piconero == 0 && plan.target_piconero.is_some() {
        warnings.push(TxWarning::new(
            TxWarningKind::DroppedChange,
            "This payment uses the selected coins exactly and leaves no change.",
        ));
    }
    let mut spent = plan.candidates.iter().take(built.input_count);
    if spent.any(|coin| coin.subaddress != plan.subaddress) {
        warnings.push(TxWarning::new(
            TxWarningKind::Caution,
            "The chosen address does not cover this alone, so it also spends coins of other addresses in this account. That can show others that all of them are yours.",
        ));
    }
    if plan.target_piconero.is_none() && !plan.left_out.is_zero() {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "One transaction can't spend every coin, so this leaves {} behind. Send the maximum again to move the rest.",
                CHAIN.format_amount(plan.left_out)
            ),
        ));
    }
    warnings
}
