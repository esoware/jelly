use std::collections::BTreeSet;

use jelly_core::{Amount, TxDetail, TxPreview, TxWarning, TxWarningKind};
use monero_address::AddressType;

use crate::fee::{MoneroPriority, PAYMENT_AND_CHANGE};
use crate::params::{ASSET, CHAIN, FEE_RATE_UNIT, RING_LEN};
use crate::send::{Built, Plan};
use crate::subaddress::Subaddress;

const STALE_SCAN_WARN_BLOCKS: u64 = 720;

pub(crate) fn of(plan: &Plan, built: &Built, ring_height: u64) -> TxPreview {
    TxPreview {
        chain: CHAIN,
        asset: ASSET,
        from: vec![plan.from.clone()],
        to: plan.recipient.to_string(),
        destination_tag: None,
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
    details
}

fn warnings(plan: &Plan, built: &Built) -> Vec<TxWarning> {
    let mut warnings = vec![TxWarning::new(
        TxWarningKind::RemoteDecoys,
        "A remote node supplies the decoy data. A malicious node can influence decoy selection and weaken your privacy.",
    )];
    let locked = plan.balance.locked();
    if locked > Amount::ZERO {
        warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!("{} is still locked and cannot be spent yet.", CHAIN.format_amount(locked)),
        ));
    }
    let reserved = plan.balance.reserved();
    if reserved > Amount::ZERO {
        warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!("Pending sends have reserved {}.", CHAIN.format_amount(reserved)),
        ));
    }
    if plan.scan_gap > STALE_SCAN_WARN_BLOCKS {
        warnings.push(TxWarning::new(
            TxWarningKind::Estimated,
            format!(
                "This balance may be outdated. The wallet has not scanned the latest {} blocks.",
                plan.scan_gap
            ),
        ));
    }
    if plan.recipient.payment_id().is_some() {
        warnings.push(TxWarning::new(
            TxWarningKind::Other,
            "This integrated address includes a payment ID. Integrated addresses are deprecated. Use a subaddress when possible.",
        ));
    }
    if built.change_piconero == 0 && plan.target_piconero.is_some() {
        warnings.push(TxWarning::new(
            TxWarningKind::DroppedChange,
            "This payment uses the selected coins exactly and leaves no change.",
        ));
    }
    let spent = plan.candidates.iter().take(built.input_count);
    let spent_from: BTreeSet<Subaddress> = spent.map(|coin| coin.subaddress).collect();
    match spent_from.len() {
        1 if spent_from.contains(&plan.subaddress) => {}
        1 => warnings.push(TxWarning::new(
            TxWarningKind::Other,
            "The coins of the chosen address do not cover this, so it spends those of another address in this account.",
        )),
        count => warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "This spends coins of {count} addresses in this account together, which can show others that all of them are yours."
            ),
        )),
    }
    let overflow = CHAIN.format_amount(Amount::from_base_units(plan.left_out.amount_piconero));
    match plan.left_out.count {
        0 => {}
        1 => warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "One transaction can't spend every coin, so this leaves out 1 coin holding {overflow}. Send the maximum again to move it."
            ),
        )),
        count => warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "One transaction can't spend every coin, so this leaves out {count} coins holding {overflow}. Send the maximum again to move them."
            ),
        )),
    }
    warnings
}
