use jelly_core::{Amount, TxDetail, TxPreview, TxWarning, TxWarningKind};

use crate::config::CHAIN;
use crate::jetton::spent_nanogram;
use crate::payload::{Payment, Transfer};

pub(crate) fn of(payment: &Payment) -> TxPreview {
    let mut details = vec![
        TxDetail::new("Wallet contract", payment.version.name()),
        TxDetail::new("Sequence", payment.seqno.to_string()),
    ];
    let mut warnings = vec![TxWarning::new(
        TxWarningKind::Estimated,
        "The network fee is an estimate. TON charges the actual execution and storage fees.",
    )];
    if payment.is_deploy {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            "This payment also deploys your wallet contract. Its deployment fee is included in the estimate.",
        ));
    }
    match payment.transfer {
        Transfer::Native { is_bounceable, .. } => {
            details.push(TxDetail::new(
                "Bounce protection",
                if is_bounceable { "Enabled" } else { "Disabled" },
            ));
            if payment.is_max {
                warnings.push(TxWarning::new(
                    TxWarningKind::Estimated,
                    "The recipient receives your remaining balance after the actual network fee. The final amount may differ from this estimate.",
                ));
            }
        }
        Transfer::Jetton { token, attached_nanogram, .. } => {
            details.push(TxDetail::new("Token contract", token.contract()));
            let attached = CHAIN.format_amount(Amount::from(attached_nanogram));
            let spent = CHAIN.format_amount(Amount::from(spent_nanogram(token)));
            warnings.push(TxWarning::new(
                TxWarningKind::Estimated,
                format!(
                    "The fee includes {attached} for the token wallets. They spend up to about {spent}, and the rest comes back to you."
                ),
            ));
            details.push(TxDetail::new("Gas for the token wallets", attached));
        }
    }
    match payment.comment() {
        Some(comment) => details.push(TxDetail::new("Comment", comment)),
        None => warnings.push(TxWarning::new(
            TxWarningKind::MissingMemo,
            "No comment is included. Some exchanges require a comment to credit your deposit.",
        )),
    }
    TxPreview {
        chain: CHAIN,
        asset: payment.asset(),
        from: vec![payment.from.clone()],
        to: payment.to.clone(),
        destination_tag: None,
        amount: payment.amount(),
        fee: Amount::from(payment.cost_nanogram()),
        rent: None,
        details,
        warnings,
    }
}
