use bitcoin::consensus::encode::VarInt;
use bitcoin::transaction::{InputWeightPrediction, predict_weight as predict_signed_weight};
use bitcoin::{Script, Weight};

use crate::error::UtxoError;
use crate::script::UtxoScript;

pub(crate) const MAX_STANDARD_WEIGHT: Weight = Weight::from_wu(400_000);

/// Assumes the largest signature with a low R, so a prediction never undershoots.
const fn input_prediction(kind: UtxoScript) -> InputWeightPrediction {
    match kind {
        UtxoScript::P2tr => InputWeightPrediction::P2TR_KEY_DEFAULT_SIGHASH,
        UtxoScript::P2wpkh => InputWeightPrediction::ground_p2wpkh(1),
        // A single push of the 22-byte `OP_0 <keyhash>` redeem script.
        UtxoScript::P2shP2wpkh => InputWeightPrediction::from_slice(23, &[71, 33]),
        UtxoScript::P2pkh => InputWeightPrediction::ground_p2pkh_compressed(1),
    }
}

pub(crate) const fn input_weight(kind: UtxoScript) -> Weight {
    // The outpoint and the sequence take 40 bytes, which the prediction leaves out.
    Weight::from_wu(40 * Weight::WITNESS_SCALE_FACTOR + input_prediction(kind).weight().to_wu())
}

pub(crate) fn output_weight(script_pubkey: &Script) -> Weight {
    let length = script_pubkey.len() as u64;
    Weight::from_non_witness_data_size(8 + VarInt(length).size() as u64 + length)
}

pub(crate) fn predict_weight<'a>(
    inputs: impl IntoIterator<Item = UtxoScript>,
    outputs: impl IntoIterator<Item = &'a Script>,
) -> Weight {
    predict_signed_weight(
        inputs.into_iter().map(input_prediction),
        outputs.into_iter().map(Script::len),
    )
}

/// With at most two outputs, only the inputs can make a transaction this large.
pub(crate) const fn check_standard_weight(weight: Weight, inputs: usize) -> Result<(), UtxoError> {
    if weight.to_wu() > MAX_STANDARD_WEIGHT.to_wu() {
        return Err(UtxoError::TooManyInputs { inputs });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bitcoin::ScriptBuf;

    use super::*;
    use crate::fixtures::BITCOIN;
    use crate::test_util::test_key;

    fn script_pubkey(kind: UtxoScript) -> ScriptBuf {
        test_key(&BITCOIN, kind.into(), 1).script_pubkey()
    }

    #[test]
    fn an_output_weighs_its_value_its_length_prefix_and_its_script() {
        assert_eq!(output_weight(script_pubkey(UtxoScript::P2wpkh).as_script()).to_wu(), 31 * 4);
        assert_eq!(output_weight(script_pubkey(UtxoScript::P2tr).as_script()).to_wu(), 43 * 4);
        assert_eq!(output_weight(script_pubkey(UtxoScript::P2pkh).as_script()).to_wu(), 34 * 4);
    }

    #[test]
    fn a_one_input_two_output_segwit_spend_is_one_hundred_and_forty_one_vbytes() {
        let recipient = script_pubkey(UtxoScript::P2wpkh);
        let change = script_pubkey(UtxoScript::P2wpkh);
        let weight =
            predict_weight([UtxoScript::P2wpkh], [recipient.as_script(), change.as_script()]);
        assert_eq!(weight.to_vbytes_ceil(), 141);
    }

    #[test]
    fn a_legacy_only_transaction_carries_no_witness_overhead() {
        let recipient = script_pubkey(UtxoScript::P2pkh);
        let legacy = predict_weight([UtxoScript::P2pkh], [recipient.as_script()]);
        let segwit = predict_weight([UtxoScript::P2wpkh], [recipient.as_script()]);
        // Version, locktime, and two counts make 10 frame bytes. Only segwit pays the
        // 2 wu of marker and flag.
        assert_eq!(legacy.to_wu(), 10 * 4 + 588 + 34 * 4);
        assert_eq!(segwit.to_wu(), 10 * 4 + 2 + 271 + 34 * 4);
        assert_eq!(input_weight(UtxoScript::P2shP2wpkh).to_wu(), 363);
    }

    #[test]
    fn a_transaction_above_the_standard_weight_limit_is_refused_by_its_coin_count() {
        check_standard_weight(MAX_STANDARD_WEIGHT, 1_469).unwrap();
        let error = check_standard_weight(Weight::from_wu(400_001), 1_470).unwrap_err();
        assert!(matches!(error, UtxoError::TooManyInputs { inputs: 1_470 }), "{error:?}");
        assert_eq!(
            error.to_string(),
            "This needs 1470 coins, more than one transaction can spend. Send a smaller \
             amount, or first send the maximum to your own address to combine coins."
        );
    }
}
