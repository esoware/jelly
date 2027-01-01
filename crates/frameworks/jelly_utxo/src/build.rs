use std::collections::HashSet;

use bitcoin::absolute::LockTime;
use bitcoin::transaction::Version;
use bitcoin::{Script, ScriptBuf, Transaction, TxIn, TxOut, Witness};
use jelly_core::{FeeRate, SendAmount};

use crate::error::UtxoError;
use crate::fee;
use crate::params::UtxoParams;
use crate::payload::{Intent, UtxoPayload};
use crate::script::SpendableScript;
use crate::select::{LeftOut, SelectionRequest, select_coins};
use crate::utxo::{Utxo, tx_out};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Source<'a> {
    pub(crate) address: &'a str,
    pub(crate) script: &'a SpendableScript,
}

pub(crate) fn participants(
    sources: &[Source<'_>],
    inputs: &[&Utxo],
    has_change: bool,
) -> Vec<String> {
    let spent: HashSet<&Script> = inputs.iter().map(|coin| coin.script_pubkey()).collect();
    sources
        .iter()
        .enumerate()
        .filter(|&(position, source)| {
            (has_change && position == 0) || spent.contains(source.script.script_pubkey())
        })
        .map(|(_, source)| source.address.to_owned())
        .collect()
}

#[derive(Debug, Clone)]
pub(crate) struct BuildRequest<'a> {
    pub(crate) sources: Vec<Source<'a>>,
    pub(crate) to: &'a str,
    pub(crate) to_script: &'a Script,
    pub(crate) amount: SendAmount,
    pub(crate) fee_rate: FeeRate,
    pub(crate) coins: &'a [Utxo],
    pub(crate) tip_height: u32,
    pub(crate) relay_floor: FeeRate,
}

#[derive(Debug, Clone)]
pub(crate) struct BuiltTx {
    pub(crate) payload: UtxoPayload,
    pub(crate) left_out: LeftOut,
}

pub(crate) fn build_tx(
    params: &UtxoParams,
    request: &BuildRequest<'_>,
) -> Result<BuiltTx, UtxoError> {
    fee::check_relay_floor(params, request.fee_rate, request.relay_floor)?;

    if let SendAmount::Exact { value } = request.amount {
        let dust = params.dust_threshold(request.to_script);
        if value < dust {
            return Err(UtxoError::Dust { value, threshold: dust, chain: params.chain });
        }
    }

    let selection = select_coins(
        params,
        &SelectionRequest {
            amount: request.amount,
            fee_rate: request.fee_rate,
            long_term_fee_rate: params.long_term_fee_rate,
            recipient_script_pubkey: request.to_script,
            change_script: request.sources[0].script,
            tip_height: request.tip_height,
        },
        request.coins,
    )?;

    let mut outputs = vec![tx_out(selection.recipient_value, request.to_script.to_owned())?];
    let mut sources = request.sources.clone();
    if let Some(value) = selection.change {
        let script_pubkey = selection.inputs[0].script_pubkey();
        outputs.push(tx_out(value, script_pubkey.to_owned())?);
        // The review tells the change apart by the first source.
        sources.sort_by_key(|source| source.script.script_pubkey() != script_pubkey);
    }

    let tx = assemble(params, &selection.inputs, outputs, request.tip_height)?;
    let payload = UtxoPayload::assemble(
        params,
        tx,
        &selection.inputs,
        Intent {
            sources: participants(&sources, &selection.inputs, selection.change.is_some()),
            to: request.to.to_owned(),
            donated: selection.donated,
            replaces: None,
            pays_for: None,
        },
    )?;
    Ok(BuiltTx { payload, left_out: selection.left_out })
}

pub(crate) fn assemble(
    params: &UtxoParams,
    inputs: &[&Utxo],
    outputs: Vec<TxOut>,
    tip_height: u32,
) -> Result<Transaction, UtxoError> {
    let lock_time = if params.has_height_locktime {
        LockTime::from_height(tip_height)
            .map_err(|_| UtxoError::InvalidTip { height: tip_height })?
    } else {
        LockTime::ZERO
    };
    Ok(Transaction {
        version: Version::TWO,
        lock_time,
        input: inputs
            .iter()
            .map(|coin| TxIn {
                previous_output: coin.outpoint(),
                script_sig: ScriptBuf::new(),
                sequence: params.input_sequence(),
                witness: Witness::new(),
            })
            .collect(),
        output: outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{BITCOIN, ONE_PER_VB, bitcoin_cash_scene, bitcoin_scene, scene};
    use crate::script::UtxoScript;
    use crate::test_util::TIP;
    use crate::weight::predict_weight;

    #[test]
    fn a_bitcoin_transaction_signals_replacement_and_carries_the_anti_fee_sniping_locktime() {
        let scene = bitcoin_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let tx = built.payload.unsigned_tx();

        assert_eq!(tx.version.0, 2);
        assert_eq!(tx.lock_time.to_consensus_u32(), TIP);
        assert!(tx.input.iter().all(|txin| txin.sequence == BITCOIN.input_sequence()));
        assert!(tx.input.iter().all(|txin| txin.sequence.is_rbf()));
    }

    #[test]
    fn a_bitcoin_cash_transaction_signals_no_replacement_and_carries_no_locktime() {
        let scene = bitcoin_cash_scene();
        let built = scene.build(Some(50_000), ONE_PER_VB, &scene.coins(&[200_000])).unwrap();
        let tx = built.payload.unsigned_tx();
        assert_eq!(tx.lock_time, LockTime::ZERO);
        assert!(tx.input.iter().all(|txin| !txin.sequence.is_rbf()));
        assert!(tx.input.iter().all(|txin| txin.sequence.enables_absolute_lock_time()));
    }

    #[test]
    fn every_input_of_the_payload_carries_the_output_it_spends() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[90_000, 80_000]);
        let built = scene.build(Some(120_000), ONE_PER_VB, &coins).unwrap();

        assert_eq!(built.payload.inputs().len(), 2);
        for (input, coin) in built.payload.inputs().iter().zip(&coins) {
            assert_eq!(input.outpoint, coin.outpoint());
            assert_eq!(input.value, coin.value());
            assert_eq!(input.script.script_pubkey(), coin.script_pubkey());
            assert_eq!(input.script.kind(), coin.kind());
        }
        assert_eq!(built.payload.outpoints(), coins.iter().map(Utxo::outpoint).collect::<Vec<_>>());
    }

    #[test]
    fn all_four_script_kinds_build_and_predict_their_own_weight() {
        for kind in UtxoScript::ALL {
            let scene = scene(&BITCOIN, kind.into());
            let coins = scene.coins(&[500_000]);
            let built = scene.build(Some(100_000), ONE_PER_VB, &coins).unwrap();
            assert_eq!(built.payload.inputs()[0].script.kind(), kind);
            let expected = predict_weight(
                [kind],
                [scene.theirs.script().script_pubkey(), scene.ours.script().script_pubkey()],
            );
            assert_eq!(built.payload.predicted_weight(), expected, "{kind:?}");
            assert_eq!(built.payload.fee(), fee::fee_for(ONE_PER_VB, expected), "{kind:?}");
        }
    }

    #[test]
    fn a_tip_that_is_not_a_block_height_is_refused() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[200_000]);
        let mut request = scene.request(Some(50_000), ONE_PER_VB, &coins);
        request.tip_height = 600_000_000;
        assert!(matches!(build_tx(&scene.params, &request), Err(UtxoError::InvalidTip { .. })));
    }
}
