use jelly_core::{Amount, AssetId, TxDetail, TxPreview, TxWarning, TxWarningKind};

use crate::address::unified_receiver;
use crate::config::CHAIN;
use crate::fee::conventional_fee;
use crate::payload::{LeftOut, Payment};

pub(crate) fn zec(zat: u64) -> String {
    CHAIN.format_amount(Amount::from(zat))
}

pub(crate) fn of(payment: &Payment) -> TxPreview {
    let notice = unified_receiver(&payment.to).map_or_else(
        || String::from("This is a transparent payment. The addresses and amount are public."),
        |receiver| {
            format!(
                "Jelly pays the transparent receiver of this unified address, {receiver}. The \
                 addresses and amount are public."
            )
        },
    );
    let mut warnings = vec![TxWarning::new(TxWarningKind::Other, notice)];
    if payment.dropped_change_zat > 0 {
        warnings.push(TxWarning::new(
            TxWarningKind::DroppedChange,
            "Change below the minimum output amount is added to the network fee.",
        ));
    }
    let LeftOut { unconfirmed_zat, rewards_zat, overflow_count, overflow_zat } = payment.left_out;
    if unconfirmed_zat > 0 {
        warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "This leaves out {} from payments that are not confirmed yet. Send it once they \
                 confirm.",
                zec(unconfirmed_zat)
            ),
        ));
    }
    if rewards_zat > 0 {
        warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "This leaves out {} of mining rewards, which Jelly cannot send. To move them, \
                 restore this wallet in one that can shield coins.",
                zec(rewards_zat)
            ),
        ));
    }
    let overflow = zec(overflow_zat);
    match overflow_count {
        0 => {}
        1 => warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "One transaction can't spend every coin, so this leaves out 1 coin holding \
                 {overflow}. Send the maximum again to move it."
            ),
        )),
        count => warnings.push(TxWarning::new(
            TxWarningKind::Other,
            format!(
                "One transaction can't spend every coin, so this leaves out {count} coins holding \
                 {overflow}. Send the maximum again to move them."
            ),
        )),
    }
    let details = vec![
        TxDetail::new("Payment type", "Transparent"),
        TxDetail::new("Inputs", payment.inputs.len().to_string()),
        TxDetail::new(
            "ZIP 317 fee",
            zec(conventional_fee(payment.target_height, payment.inputs.len())),
        ),
        TxDetail::new("Expires after block", payment.expiry_height.to_string()),
        TxDetail::new("Change", zec(payment.change_zat)),
    ];
    TxPreview {
        chain: CHAIN,
        asset: AssetId::Native(CHAIN),
        from: payment.sources.iter().map(|source| source.address.clone()).collect(),
        to: payment.to.clone(),
        destination_tag: None,
        amount: Amount::from(payment.amount_zat),
        fee: Amount::from(payment.fee_zat),
        rent: None,
        details,
        warnings,
    }
}
