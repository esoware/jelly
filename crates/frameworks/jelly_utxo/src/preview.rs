use std::collections::BTreeSet;

use bitcoin::{Script, Txid};
use jelly_core::{
    Amount, AssetId, FeeRate, ScriptKind, TxDetail, TxPreview, TxWarning, TxWarningKind,
};

use crate::cpfp::Waiting;
use crate::error::UtxoError;
use crate::fee::rate_for;
use crate::params::UtxoParams;
use crate::payload::UtxoPayload;
use crate::select::LeftOut;
use crate::utxo::value_of;

const HIGH_RATE_MULTIPLE: u64 = 20;
/// A rate just under the slow rate still confirms.
const LOW_RATE_DIVISOR: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreviewQuote {
    pub(crate) fast: FeeRate,
    pub(crate) slow_market: FeeRate,
    pub(crate) is_market_read: bool,
    pub(crate) evicted: usize,
    pub(crate) waiting: Waiting,
    pub(crate) left_out: LeftOut,
}

#[derive(Debug, Clone)]
struct PreviewOutput<'a> {
    script_pubkey: &'a Script,
    address: Option<String>,
    value: Amount,
    is_change: bool,
}

#[derive(Debug, Clone)]
struct DecodedTx<'a> {
    outputs: Vec<PreviewOutput<'a>>,
    paid: Amount,
    vsize: u64,
    rate: FeeRate,
}

fn decode<'a>(params: &UtxoParams, payload: &'a UtxoPayload) -> Result<DecodedTx<'a>, UtxoError> {
    let intent = payload.intent();
    let change_script_pubkey = params.script_pubkey(&intent.sources[0])?;
    let recipient_script_pubkey = params.script_pubkey(&intent.to)?;
    let tx = payload.unsigned_tx();

    // A child only pays for its parent, so everything it pays back is change.
    let recipient_index = if intent.pays_for.is_some() {
        None
    } else {
        Some(
            tx.output
                .iter()
                .position(|txout| txout.script_pubkey == recipient_script_pubkey)
                .ok_or(UtxoError::RecipientNotFound)?,
        )
    };
    let outputs: Vec<PreviewOutput<'_>> = tx
        .output
        .iter()
        .enumerate()
        .map(|(index, txout)| PreviewOutput {
            script_pubkey: txout.script_pubkey.as_script(),
            // One script has several spellings, and the user compares it with the one they gave.
            address: if Some(index) == recipient_index {
                Some(intent.to.clone())
            } else {
                params.address_of(txout.script_pubkey.as_script())
            },
            value: value_of(txout),
            is_change: Some(index) != recipient_index
                && txout.script_pubkey == change_script_pubkey,
        })
        .collect();
    // The review names only the payment, so nothing else may leave the wallet.
    if outputs
        .iter()
        .enumerate()
        .any(|(index, output)| Some(index) != recipient_index && !output.is_change)
    {
        return Err(UtxoError::payload("an output is neither the payment nor the change"));
    }

    let paid = recipient_index.map_or(Amount::ZERO, |index| outputs[index].value);
    let weight = payload.predicted_weight();

    Ok(DecodedTx {
        outputs,
        paid,
        vsize: weight.to_vbytes_ceil(),
        rate: rate_for(payload.fee(), weight),
    })
}

pub(crate) fn preview(
    params: &UtxoParams,
    payload: &UtxoPayload,
    quote: PreviewQuote,
) -> Result<TxPreview, UtxoError> {
    let decoded = decode(params, payload)?;
    let warnings = warnings(params, payload, &decoded, quote);
    Ok(flatten(params, payload, &decoded, warnings))
}

fn warnings(
    params: &UtxoParams,
    payload: &UtxoPayload,
    decoded: &DecodedTx<'_>,
    quote: PreviewQuote,
) -> Vec<TxWarning> {
    let mut warnings = Vec::new();
    let intent = payload.intent();

    for output in &decoded.outputs {
        let threshold = params.dust_threshold(output.script_pubkey);
        if output.value < threshold {
            let to = output.address.as_deref().unwrap_or("a non-standard script");
            warnings.push(TxWarning::new(
                TxWarningKind::DustOutput,
                format!(
                    "The output of {} to {to} is below the {} network minimum. Nodes will reject it.",
                    params.chain.format_amount(output.value),
                    params.chain.format_amount(threshold)
                ),
            ));
        }
    }

    if !intent.donated.is_zero() {
        warnings.push(TxWarning::new(
            TxWarningKind::DroppedChange,
            format!(
                "The remaining {} would cost more to return as change. It is added to the fee.",
                params.chain.format_amount(intent.donated)
            ),
        ));
    }

    let held = quote.left_out.held;
    if !held.unconfirmed.is_zero() {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "This leaves out {} from payments that are not confirmed yet. Send it once they confirm.",
                params.chain.format_amount(held.unconfirmed)
            ),
        ));
    }
    if !held.maturing.is_zero() {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "This leaves out {} that the network locks for {}.",
                params.chain.format_amount(held.maturing),
                held.wait()
            ),
        ));
    }
    if !held.below_fee.is_zero() {
        warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "This leaves out {} in coins worth less than the fee to spend them.",
                params.chain.format_amount(held.below_fee)
            ),
        ));
    }
    let overflow = params.chain.format_amount(quote.left_out.overflow);
    match quote.left_out.overflow_count {
        0 => {}
        1 => warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "One transaction can't spend every coin, so this leaves out 1 coin holding {overflow}. Send the maximum again to move it."
            ),
        )),
        count => warnings.push(TxWarning::new(
            TxWarningKind::Note,
            format!(
                "One transaction can't spend every coin, so this leaves out {count} coins holding {overflow}. Send the maximum again to move them."
            ),
        )),
    }

    for note in params.address_notes {
        if intent.to.starts_with(note.prefix) {
            warnings.push(TxWarning::new(TxWarningKind::AmbiguousAddress, note.message));
        }
    }

    if let Some(parent) = intent.pays_for {
        warnings.push(TxWarning::new(
            TxWarningKind::ChildPays,
            format!(
                "This sends a second transaction that pays the fee for {parent}, which stays as it is, and for any earlier unconfirmed transaction it waits on. Nothing leaves your wallet but this fee."
            ),
        ));
    }

    warnings.extend(rate_warning(params, decoded, quote, intent.pays_for.is_some()));
    warnings.extend(waiting_warning(params, decoded, quote.waiting));

    if let Some(replaced) = intent.replaces {
        let message = if replaced.is_canceled {
            format!(
                "This cancels {} by returning its coins to you. Only one of the two can confirm. If the original confirms first, this one never runs and costs nothing.",
                replaced.txid
            )
        } else {
            format!("This replaces {}, which is still unconfirmed.", replaced.txid)
        };
        warnings.push(TxWarning::new(TxWarningKind::Replacement, message));
        // Bitcoin Core refuses a bump that evicts descendants. This allows it and says
        // what it cancels.
        match quote.evicted {
            0 => {}
            1 => warnings.push(TxWarning::new(
                TxWarningKind::Replacement,
                "This also cancels a later unconfirmed transaction that spends its outputs. Send that payment again once this one confirms.",
            )),
            count => warnings.push(TxWarning::new(
                TxWarningKind::Replacement,
                format!(
                    "This also cancels {count} later unconfirmed transactions that spend its outputs. Send those payments again once this one confirms."
                ),
            )),
        }
        if let Some(reduction) = replaced.reduced_payment {
            warnings.push(TxWarning::new(
                TxWarningKind::Replacement,
                format!(
                    "The higher fee reduces the payment to {} instead of {}.",
                    params.chain.format_amount(reduction.to),
                    params.chain.format_amount(reduction.from)
                ),
            ));
        }
    }

    warnings
}

pub(crate) fn conflict_warning(txid: Txid) -> TxWarning {
    TxWarning::new(
        TxWarningKind::Replacement,
        format!(
            "Transaction {txid} is not confirmed yet and needs a coin this payment spends. Only one payment can go through."
        ),
    )
}

/// One line for all of them, or those a hostile server made up could bury the warning about a real
/// payment.
pub(crate) fn given_up_warning(given_up: &BTreeSet<Txid>) -> Option<TxWarning> {
    let first = given_up.first()?;
    let message = if given_up.len() == 1 {
        format!(
            "No server shows transaction {first} any more, but it needs a coin this payment spends. Only one payment can go through."
        )
    } else {
        format!(
            "No server shows {} earlier transactions any more, but they need coins this payment spends. If it goes through, they cannot.",
            given_up.len()
        )
    };
    Some(TxWarning::new(TxWarningKind::Replacement, message))
}

pub(crate) fn contested_warning(params: &UtxoParams, amount: Amount) -> TxWarning {
    TxWarning::new(
        TxWarningKind::Note,
        format!(
            "This leaves out {} that an earlier unconfirmed payment spends.",
            params.chain.format_amount(amount)
        ),
    )
}

fn rate_warning(
    params: &UtxoParams,
    decoded: &DecodedTx<'_>,
    quote: PreviewQuote,
    is_child: bool,
) -> Option<TxWarning> {
    if !quote.is_market_read {
        return Some(TxWarning::new(
            TxWarningKind::Caution,
            "The current network fees could not be read. This fee may be too low to confirm.",
        ));
    }
    // A child's own rate is high by design.
    if is_child {
        return None;
    }
    let rate = params.format_rate(decoded.rate);
    if decoded.rate.sat_per_kwu() < quote.slow_market.sat_per_kwu() / LOW_RATE_DIVISOR {
        return Some(TxWarning::new(
            TxWarningKind::Caution,
            format!(
                "The {rate} fee rate is under half the network's slow rate of {}. Confirmation may take a long time.",
                params.format_rate(quote.slow_market)
            ),
        ));
    }
    if decoded.rate.sat_per_kwu() > quote.fast.sat_per_kwu().saturating_mul(HIGH_RATE_MULTIPLE) {
        return Some(TxWarning::new(
            TxWarningKind::HighFee,
            format!(
                "The {rate} fee rate is far above the fast rate of {}. Check the fee before signing.",
                params.format_rate(quote.fast)
            ),
        ));
    }
    None
}

fn waiting_warning(
    params: &UtxoParams,
    decoded: &DecodedTx<'_>,
    waiting: Waiting,
) -> Option<TxWarning> {
    let kind = match waiting {
        Waiting::Lifting { .. } => TxWarningKind::Note,
        Waiting::Nothing | Waiting::Slower { .. } | Waiting::Unknown => TxWarningKind::Caution,
    };
    let message = match waiting {
        Waiting::Nothing => return None,
        Waiting::Slower { rate } => {
            let advice = if params.bump_method.is_some() {
                " Speed up the earlier one first."
            } else {
                ""
            };
            format!(
                "This waits for an earlier unconfirmed transaction that pays a lower fee. Together they pay {}, so it confirms later than {} would.{advice}",
                params.format_rate(rate),
                params.format_rate(decoded.rate)
            )
        }
        Waiting::Lifting { fee } => format!(
            "This includes {} for an earlier unconfirmed transaction that it waits for, so that both confirm at the rate you chose.",
            params.chain.format_amount(fee)
        ),
        Waiting::Unknown => "This waits for an earlier unconfirmed transaction, so it can take longer if that one pays a lower fee.".to_owned(),
    };
    Some(TxWarning::new(kind, message))
}

fn flatten(
    params: &UtxoParams,
    payload: &UtxoPayload,
    decoded: &DecodedTx<'_>,
    warnings: Vec<TxWarning>,
) -> TxPreview {
    let intent = payload.intent();
    let mut details: Vec<TxDetail> = Vec::new();
    if let Some(replaced) = intent.replaces {
        details.push(TxDetail::new("Replaces", replaced.txid.to_string()));
    }
    if let Some(parent) = intent.pays_for {
        details.push(TxDetail::new("Pays for", parent.to_string()));
    }
    details.push(TxDetail::new("Inputs", payload.inputs().len().to_string()));
    for (index, input) in payload.inputs().iter().enumerate() {
        let from = params
            .address_of(input.script.script_pubkey())
            .map_or_else(String::new, |address| format!(" from {address}"));
        details.push(TxDetail::new(
            format!("Input {index}"),
            format!("{} - {}{from}", input.outpoint, params.chain.format_amount(input.value)),
        ));
    }
    details.push(TxDetail::new("Outputs", decoded.outputs.len().to_string()));
    for (index, output) in decoded.outputs.iter().enumerate() {
        let note = if output.is_change { ", change" } else { "" };
        let to = output.address.as_deref().unwrap_or("a non-standard script");
        details.push(TxDetail::new(
            format!("Output {index}"),
            format!("{} to {to}{note}", params.chain.format_amount(output.value)),
        ));
    }
    details.push(TxDetail::new("Fee", params.chain.format_amount(payload.fee())));
    details.push(TxDetail::new("Fee rate", params.format_rate(decoded.rate)));
    if params.script_kinds.contains(&ScriptKind::P2wpkh) {
        details.push(TxDetail::new("Virtual size", format!("{} vB", decoded.vsize)));
    } else {
        details.push(TxDetail::new("Size", format!("{} bytes", decoded.vsize)));
    }
    if !intent.donated.is_zero() {
        details.push(TxDetail::new("To the miner", params.chain.format_amount(intent.donated)));
    }

    TxPreview {
        chain: params.chain,
        asset: AssetId::Native(params.chain),
        from: intent.sources.clone(),
        to: intent.to.clone(),
        destination_tag: None,
        comment: None,
        amount: decoded.paid,
        fee: payload.fee(),
        rent: None,
        details,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::build_tx;
    use crate::fee::change_floor;
    use crate::fixtures::{
        FLOOR_QUOTE, ONE_PER_VB, TEN_PER_VB, bitcoin_cash_scene, bitcoin_scene, incoming,
        litecoin_scene,
    };
    use crate::test_util::{test_key, units};
    use crate::utxo::sum;

    fn kinds(warnings: &[TxWarning]) -> Vec<TxWarningKind> {
        warnings.iter().map(|warning| warning.kind).collect()
    }

    #[test]
    fn change_back_to_the_spending_address_is_labeled_as_change() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let decoded = decode(&scene.params, &built.payload).unwrap();

        assert_eq!(decoded.outputs.len(), 2);
        let payment = &decoded.outputs[0];
        let change = &decoded.outputs[1];
        assert!(!payment.is_change);
        assert!(change.is_change);
        assert_eq!(payment.address.as_deref(), Some(scene.theirs.address()));
        assert_eq!(change.address.as_deref(), Some(scene.ours.address()));
        assert_eq!(decoded.paid, units(50_000));
        let input_total = sum(built.payload.inputs().iter().map(|input| input.value));
        let output_total = sum(decoded.outputs.iter().map(|output| output.value));
        assert_eq!(input_total, sum([output_total, built.payload.fee()]));
    }

    #[test]
    fn paying_yourself_does_not_turn_the_payment_into_change() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[200_000]);
        let mut request = scene.request(Some(50_000), ONE_PER_VB, &coins);
        request.to = scene.ours.address();
        request.to_script = scene.ours.script().script_pubkey();
        let built = build_tx(&scene.params, &request).unwrap();
        let decoded = decode(&scene.params, &built.payload).unwrap();

        assert!(!decoded.outputs[0].is_change);
        assert!(decoded.outputs.get(1).is_none_or(|change| change.is_change));
        assert_eq!(decoded.paid, units(50_000));
    }

    #[test]
    fn the_displayed_rate_is_the_real_one() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), TEN_PER_VB, &scene.coins(&[200_000])).unwrap();
        let decoded = decode(&scene.params, &built.payload).unwrap();
        let weight = built.payload.predicted_weight();

        assert_eq!(decoded.vsize, 141);
        assert_eq!(built.payload.fee(), units(1_410));
        assert_eq!(decoded.rate, rate_for(built.payload.fee(), weight));
        assert!(decoded.rate >= TEN_PER_VB, "{:?} must not undershoot", decoded.rate);
    }

    #[test]
    fn a_send_max_says_what_it_leaves_out_of_the_balance() {
        let scene = bitcoin_scene();
        let mut coins = scene.many_coins(1_600, |_| 10_000);
        coins.push(incoming(&scene.ours, 1, 300_000));

        let built = scene.build(None, ONE_PER_VB, &coins).unwrap();
        let left_out = built.left_out;
        let quote = PreviewQuote { left_out, ..FLOOR_QUOTE };
        let rendered = preview(&scene.params, &built.payload, quote).unwrap();

        let messages: Vec<&str> =
            rendered.warnings.iter().map(|warning| warning.message.as_str()).collect();
        assert!(
            messages.contains(
                &"This leaves out 0.003 BTC from payments that are not confirmed yet. Send it \
                  once they confirm."
            ),
            "{messages:?}"
        );
        let overflow = format!(
            "One transaction can't spend every coin, so this leaves out {} coins holding {}. Send \
             the maximum again to move them.",
            left_out.overflow_count,
            scene.params.chain.format_amount(left_out.overflow)
        );
        assert!(messages.contains(&overflow.as_str()), "{messages:?}");
        assert_eq!(built.payload.inputs().len() + left_out.overflow_count, 1_600);
    }

    #[test]
    fn every_input_and_output_renders_as_an_address_on_both_chains() {
        for scene in [bitcoin_scene(), litecoin_scene()] {
            let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[500_000])).unwrap();
            let decoded = decode(&scene.params, &built.payload).unwrap();
            assert!(decoded.outputs.iter().all(|output| output.address.is_some()));
            let rendered = preview(&scene.params, &built.payload, FLOOR_QUOTE).unwrap();
            let input = rendered.details.iter().find(|detail| detail.label == "Input 0").unwrap();
            let from = format!(" from {}", scene.ours.address());
            assert!(input.value.ends_with(&from), "{input:?}");
        }
    }

    #[test]
    fn a_dust_output_is_warned_about_with_the_chains_own_threshold() {
        let scene = litecoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        // Above Bitcoin's 294 and below Litecoin's 2940.
        let dust = bitcoin::Amount::from_sat(1_000);
        let payload = built.payload.altered(|tx| tx.output[0].value = dust).unwrap();
        let rendered = preview(&scene.params, &payload, FLOOR_QUOTE).unwrap();
        let warning = rendered
            .warnings
            .iter()
            .find(|warning| warning.kind == TxWarningKind::DustOutput)
            .unwrap_or_else(|| panic!("{:?}", rendered.warnings));
        assert!(warning.message.contains("below the 0.0000294 LTC network minimum"), "{warning:?}");
    }

    #[test]
    fn value_that_went_to_the_miner_is_reported() {
        let scene = bitcoin_scene();
        let floor = change_floor(&scene.params, ONE_PER_VB, scene.ours.script());
        let leftover = u64::try_from(floor.base_units()).unwrap() - 1;
        let built = scene
            .build(Some(50_000), ONE_PER_VB, &scene.coins(&[50_000 + 110 + leftover]))
            .unwrap();
        assert_eq!(built.payload.intent().donated, units(leftover));

        let rendered = preview(&scene.params, &built.payload, FLOOR_QUOTE).unwrap();
        assert!(
            kinds(&rendered.warnings).contains(&TxWarningKind::DroppedChange),
            "{:?}",
            rendered.warnings
        );
        assert!(
            rendered.details.iter().any(|detail| detail.label == "To the miner"),
            "{:?}",
            rendered.details
        );
    }

    #[test]
    fn a_rate_well_below_the_network_rate_and_one_far_above_it_are_both_flagged() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();

        let busy = PreviewQuote { fast: TEN_PER_VB, slow_market: TEN_PER_VB, ..FLOOR_QUOTE };
        let rendered = preview(&scene.params, &built.payload, busy).unwrap();
        assert!(
            kinds(&rendered.warnings).contains(&TxWarningKind::Caution),
            "{:?}",
            rendered.warnings
        );
        assert!(
            rendered.warnings.iter().any(|warning| warning.message.contains("under half")),
            "{:?}",
            rendered.warnings
        );

        let generous = scene
            .build(Some(50_000), FeeRate::from_sat_per_kwu(25_000), &scene.coins(&[200_000]))
            .unwrap();
        let rendered = preview(&scene.params, &generous.payload, FLOOR_QUOTE).unwrap();
        assert!(
            rendered.warnings.iter().any(|warning| warning.kind == TxWarningKind::HighFee
                && warning.message.contains("far above the fast rate")),
            "{:?}",
            rendered.warnings
        );
    }

    #[test]
    fn a_relayable_rate_near_the_network_rate_is_not_called_slow() {
        let ltc = litecoin_scene();
        let two = FeeRate::from_sat_per_kwu(500);
        let built = ltc.build(Some(50_000), two, &ltc.coins(&[500_000])).unwrap();
        let quiet = PreviewQuote { fast: TEN_PER_VB, slow_market: two, ..FLOOR_QUOTE };
        let rendered = preview(&ltc.params, &built.payload, quiet).unwrap();
        assert_eq!(rendered.warnings, []);

        let btc = bitcoin_scene();
        let built = btc.build(Some(50_000), TEN_PER_VB, &btc.coins(&[200_000])).unwrap();
        let just_above = PreviewQuote {
            fast: FeeRate::from_sat_per_kwu(2_501),
            slow_market: FeeRate::from_sat_per_kwu(2_501),
            ..FLOOR_QUOTE
        };
        let rendered = preview(&btc.params, &built.payload, just_above).unwrap();
        assert_eq!(rendered.warnings, []);
    }

    #[test]
    fn a_rate_warning_counts_in_the_chains_own_unit() {
        let scene = litecoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[500_000])).unwrap();
        let raised = PreviewQuote { fast: TEN_PER_VB, slow_market: TEN_PER_VB, ..FLOOR_QUOTE };
        let rendered = preview(&scene.params, &built.payload, raised).unwrap();
        let warning = rendered
            .warnings
            .iter()
            .find(|warning| warning.message.contains("under half"))
            .expect("the rate is under half the slow rate");
        assert!(warning.message.contains("slow rate of 10 lit/vB"), "{warning:?}");
        assert!(!warning.message.contains("sat/vB"), "{warning:?}");
    }

    #[test]
    fn the_flattened_preview_carries_every_row_the_interface_renders() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let rendered = preview(&scene.params, &built.payload, FLOOR_QUOTE).unwrap();

        assert_eq!(rendered.chain, scene.params.chain);
        assert_eq!(rendered.asset, AssetId::Native(scene.params.chain));
        assert_eq!(rendered.from, [scene.ours.address()]);
        assert_eq!(rendered.to, scene.theirs.address());
        assert_eq!(rendered.amount, units(50_000));
        assert_eq!(rendered.fee, units(141));

        let labels: Vec<&str> =
            rendered.details.iter().map(|detail| detail.label.as_str()).collect();
        for wanted in ["Inputs", "Outputs", "Fee", "Fee rate", "Virtual size"] {
            assert!(labels.contains(&wanted), "{wanted} is missing from {labels:?}");
        }
    }

    #[test]
    fn a_chain_without_segwit_shows_the_size_in_bytes() {
        let scene = bitcoin_cash_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let rendered = preview(&scene.params, &built.payload, FLOOR_QUOTE).unwrap();
        let size = rendered.details.iter().find(|detail| detail.label == "Size").unwrap();
        assert_eq!(size.value, "225 bytes");
        assert!(rendered.details.iter().all(|detail| detail.label != "Virtual size"));
    }

    #[test]
    fn a_payload_whose_recipient_is_not_paid_is_refused() {
        let scene = bitcoin_scene();
        let stranger = test_key(&scene.params, ScriptKind::P2wpkh, 9);
        let coins = scene.coins(&[200_000]);
        let mut request = scene.request(Some(50_000), ONE_PER_VB, &coins);
        request.to = stranger.address();
        let built = build_tx(&scene.params, &request).unwrap();
        assert!(matches!(decode(&scene.params, &built.payload), Err(UtxoError::RecipientNotFound)));
    }

    #[test]
    fn a_payload_with_an_output_that_is_neither_the_payment_nor_change_is_refused() {
        let scene = bitcoin_scene();
        let stranger = test_key(&scene.params, ScriptKind::P2wpkh, 9);
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let elsewhere = stranger.script_pubkey();
        let payload = built.payload.altered(|tx| tx.output[1].script_pubkey = elsewhere).unwrap();
        let outcome = preview(&scene.params, &payload, FLOOR_QUOTE);
        assert!(matches!(outcome, Err(UtxoError::Payload { .. })), "{outcome:?}");
    }
}
