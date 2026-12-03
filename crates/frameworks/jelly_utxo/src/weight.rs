use bitcoin::consensus::encode::VarInt;
use bitcoin::transaction::{InputWeightPrediction, predict_weight as predict_signed_weight};
use bitcoin::{Script, Weight};

use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::script::UtxoScript;

/// Assumes the largest signature encoding, so a prediction never undershoots.
const fn input_prediction(kind: UtxoScript) -> InputWeightPrediction {
    match kind {
        UtxoScript::P2tr => InputWeightPrediction::P2TR_KEY_DEFAULT_SIGHASH,
        UtxoScript::P2wpkh => InputWeightPrediction::P2WPKH_MAX,
        // A single push of the 22-byte `OP_0 <keyhash>` redeem script.
        UtxoScript::P2shP2wpkh => InputWeightPrediction::from_slice(23, &[72, 33]),
        UtxoScript::P2pkh => InputWeightPrediction::P2PKH_COMPRESSED_MAX,
    }
}

/// A test pins this table to the `bitcoin` predictor.
pub(crate) const fn input_weight(kind: UtxoScript) -> Weight {
    Weight::from_wu(match kind {
        UtxoScript::P2tr => 230,
        UtxoScript::P2wpkh => 272,
        UtxoScript::P2shP2wpkh => 364,
        UtxoScript::P2pkh => 592,
    })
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

pub(crate) const fn vsize(weight: Weight) -> u64 {
    weight.to_wu().div_ceil(Weight::WITNESS_SCALE_FACTOR)
}

/// With at most two outputs, only the inputs can make a transaction this large.
pub(crate) const fn check_standard_weight(
    params: &UtxoParams,
    weight: Weight,
    inputs: usize,
) -> Result<(), UtxoError> {
    if weight.to_wu() > params.max_standard_weight.to_wu() {
        return Err(UtxoError::TooManyInputs { inputs });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::iter::empty;

    use bitcoin::ScriptBuf;

    use super::*;
    use crate::test_util::{BITCOIN, BITCOIN_CASH, DOGECOIN, test_key};

    #[test]
    fn the_input_weight_table_matches_the_predictor() {
        for kind in UtxoScript::ALL {
            let with = predict_signed_weight([input_prediction(kind)], empty::<usize>());
            let without = predict_signed_weight(empty(), empty::<usize>());
            // The segwit marker and flag belong to the transaction, not the input.
            let overhead = if kind == UtxoScript::P2pkh { 0 } else { 2 };
            let expected = with.to_wu() - without.to_wu() - overhead;
            assert_eq!(input_weight(kind).to_wu(), expected, "{kind:?}");
        }
    }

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
        assert_eq!(vsize(weight), 141);
    }

    #[test]
    fn a_legacy_only_transaction_carries_no_witness_overhead() {
        let recipient = script_pubkey(UtxoScript::P2pkh);
        let legacy = predict_weight([UtxoScript::P2pkh], [recipient.as_script()]);
        let segwit = predict_weight([UtxoScript::P2wpkh], [recipient.as_script()]);
        // Version, locktime, and two counts make 10 frame bytes. Only segwit pays the
        // 2 wu of marker and flag.
        assert_eq!(legacy.to_wu(), 10 * 4 + 592 + 34 * 4);
        assert_eq!(segwit.to_wu(), 10 * 4 + 2 + 272 + 34 * 4);
    }

    #[test]
    fn virtual_size_rounds_up_the_way_a_node_does() {
        assert_eq!(vsize(Weight::from_wu(0)), 0);
        assert_eq!(vsize(Weight::from_wu(1)), 1);
        assert_eq!(vsize(Weight::from_wu(4)), 1);
        assert_eq!(vsize(Weight::from_wu(5)), 2);
        assert_eq!(vsize(Weight::from_wu(561)), 141);
        assert_eq!(vsize(Weight::from_wu(564)), 141);
    }

    #[test]
    fn a_transaction_above_the_standard_weight_limit_is_refused_by_its_coin_count() {
        for params in [BITCOIN, BITCOIN_CASH, DOGECOIN] {
            check_standard_weight(&params, params.max_standard_weight, 1_469).unwrap();
            let error =
                check_standard_weight(&params, Weight::from_wu(400_001), 1_470).unwrap_err();
            assert!(matches!(error, UtxoError::TooManyInputs { inputs: 1_470 }), "{error:?}");
            assert_eq!(
                error.to_string(),
                "This needs 1470 coins, more than one transaction can spend. Send a smaller \
                 amount, or first send the maximum to your own address to combine coins."
            );
        }
    }
}
