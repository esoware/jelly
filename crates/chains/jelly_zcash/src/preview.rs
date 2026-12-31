use jelly_core::{Amount, AssetId, TxDetail, TxPreview, TxWarning, TxWarningKind};
use zcash_script::script::Code;

use crate::address::{address_of, script_pubkey};
use crate::config::CHAIN;
use crate::fee::conventional_fee;
use crate::payload::Payment;

pub(crate) fn zec(zat: u64) -> String {
    CHAIN.format_amount(Amount::from(zat))
}

pub(crate) fn of(payment: &Payment) -> TxPreview {
    let mut warnings = Vec::new();
    let paid = script_pubkey(&payment.to).and_then(|script| address_of(&Code(script)));
    if let Some(paid) = paid.filter(|paid| *paid != payment.to) {
        let text = format!(
            "This pays the transparent address {paid}, which Activity shows instead. The addresses \
             and amount are public."
        );
        warnings.push(TxWarning::new(TxWarningKind::Note, text));
    }
    if payment.dropped_change_zat > 0 {
        warnings.push(TxWarning::new(
            TxWarningKind::DroppedChange,
            "Change below the minimum output amount is added to the network fee.",
        ));
    }
    warnings.extend(payment.left_out.iter().map(|text| TxWarning::new(TxWarningKind::Note, text)));
    let conventional_zat = conventional_fee(payment.target_height, payment.inputs.len());
    let details = vec![
        TxDetail::new("Payment type", "Transparent, with public addresses and amount"),
        TxDetail::new("Inputs", payment.inputs.len().to_string()),
        TxDetail::new("ZIP 317 fee", zec(conventional_zat)),
        TxDetail::new("Expires after block", payment.expiry_height.to_string()),
        TxDetail::new("Change", zec(payment.change_zat)),
    ];
    TxPreview {
        chain: CHAIN,
        asset: AssetId::Native(CHAIN),
        from: payment.sources.iter().map(|source| source.address.clone()).collect(),
        to: payment.to.clone(),
        destination_tag: None,
        comment: None,
        amount: Amount::from(payment.amount_zat),
        fee: Amount::from(payment.fee_zat),
        rent: None,
        details,
        warnings,
    }
}
