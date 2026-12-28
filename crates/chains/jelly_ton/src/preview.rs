use jelly_core::{Amount, TxDetail, TxPreview, TxWarning, TxWarningKind};

use crate::config::CHAIN;
use crate::jetton::spent_nanogram;
use crate::payload::{Payment, Transfer};

pub(crate) fn of(payment: &Payment) -> TxPreview {
    let mut details = vec![
        TxDetail::new("Wallet contract", payment.version.name()),
        TxDetail::new("Sequence", payment.seqno.to_string()),
        TxDetail::new("Network fee", "Estimated, since TON charges what running the payment costs"),
    ];
    let mut warnings = Vec::new();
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
            details.push(TxDetail::new(
                "Part of the fee for the token wallets",
                format!("{attached}, of which about {spent} is spent and the rest comes back"),
            ));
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
        comment: payment.comment().map(str::to_owned),
        amount: payment.amount(),
        fee: Amount::from(payment.cost_nanogram()),
        rent: None,
        details,
        warnings,
    }
}
