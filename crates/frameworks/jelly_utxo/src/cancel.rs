use bitcoin::Weight;
use jelly_core::{Amount, FeeRate};

use crate::build::{BuiltTx, Source, assemble, participants};
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::UtxoParams;
use crate::payload::{Intent, Replaced, UtxoPayload};
use crate::replacement::{check_raises, extras_beside};
use crate::script::SpendableScript;
use crate::select::LeftOut;
use crate::utxo::{Utxo, sum, tx_out};
use crate::{fee, weight};

#[derive(Debug, Clone)]
pub(crate) struct CancelRequest<'a> {
    pub(crate) fee_rate: FeeRate,
    /// Everything goes to the first.
    pub(crate) sources: Vec<Source<'a>>,
    /// Only confirmed ones get added, and only when the fee takes more than the original spends.
    pub(crate) extras: &'a [Utxo],
    pub(crate) tip_height: u32,
    pub(crate) descendant_fee: Amount,
    pub(crate) incremental_relay_fee: FeeRate,
    /// What the transactions it waits for lack to reach the rate.
    pub(crate) lift: Amount,
}

pub(crate) fn cancel_weight(inputs: &[Utxo], to: &SpendableScript) -> Weight {
    weight::predict_weight(inputs.iter().map(Utxo::kind), [to.script_pubkey()])
}

/// Pays all that `original` spends back to the wallet, for a fee that meets BIP-125 rules 3 and 4.
pub(crate) fn build_cancel(
    params: &UtxoParams,
    original: &Original,
    request: &CancelRequest<'_>,
) -> Result<BuiltTx, UtxoError> {
    check_raises(params, original, request.fee_rate)?;
    let to = &request.sources[0];
    let dust = params.dust_threshold(to.script.script_pubkey());
    let evicted_fee = original.evicted_fee(request.descendant_fee);
    let mut extras =
        extras_beside(params, original, request.extras, request.fee_rate, request.tip_height)
            .into_iter();

    let mut inputs = original.inputs().to_vec();
    let value = loop {
        let weight = cancel_weight(&inputs, to.script);
        let by_rate = sum([fee::fee_for(request.fee_rate, weight), request.lift]);
        let by_rule_four =
            fee::replacement_floor(request.incremental_relay_fee, evicted_fee, weight);
        let required = by_rate.max(by_rule_four);
        let available = Utxo::total(&inputs);
        if let Some(value) = available.checked_sub(required).filter(|value| *value >= dust) {
            break value;
        }
        let Some(coin) = extras.next() else {
            return Err(UtxoError::InsufficientFunds { needed: sum([required, dust]), available });
        };
        inputs.push(coin);
    };
    let tx = assemble(
        params,
        &inputs,
        vec![tx_out(value, to.script.script_pubkey().to_owned())?],
        request.tip_height,
    )?;
    let payload = UtxoPayload::assemble(
        params,
        tx,
        &inputs,
        &Intent {
            sources: participants(&request.sources, &inputs, true),
            to: to.address.to_owned(),
            donated: Amount::ZERO,
            replaces: Some(Replaced {
                txid: original.txid(),
                reduced_payment: None,
                is_canceled: true,
            }),
            pays_for: None,
        },
    )?;
    Ok(BuiltTx { payload, left_out: LeftOut::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{
        ONE_PER_VB, Scene, TEN_PER_VB, bitcoin_scene, confirmed, sent_original, unconfirmed,
    };
    use crate::test_util::{TIP, units};
    use crate::utxo::value_of;

    const FUNDED_SAT: u64 = 500_000;
    const PAID_SAT: u64 = 100_000;

    fn cancel(scene: &Scene, original: &Original, extras: &[Utxo]) -> Result<BuiltTx, UtxoError> {
        let request = CancelRequest {
            fee_rate: TEN_PER_VB,
            sources: scene.own_source().to_vec(),
            extras,
            tip_height: TIP,
            descendant_fee: Amount::ZERO,
            incremental_relay_fee: scene.params.incremental_relay_fee,
            lift: Amount::ZERO,
        };
        build_cancel(&scene.params, original, &request)
    }

    #[test]
    fn a_cancel_leaves_other_coins_alone_when_the_original_can_pay_for_it() {
        let scene = bitcoin_scene();
        let original = sent_original(&scene, Some(PAID_SAT), ONE_PER_VB, FUNDED_SAT);
        let extras = [confirmed(&scene.ours, 5, 200_000)];
        let payload = cancel(&scene, &original, &extras).unwrap().payload;
        assert_eq!(payload.outpoints(), original.spends());
        assert_eq!(payload.fee(), units(10 * 110));
        assert_eq!(payload.intent().to, scene.ours.address());
        let [returned] = payload.unsigned_tx().output.as_slice() else { panic!("one output") };
        assert_eq!(value_of(returned), units(FUNDED_SAT - 10 * 110));
    }

    #[test]
    fn a_cancel_that_costs_more_than_the_original_spends_adds_a_confirmed_coin() {
        let scene = bitcoin_scene();
        let original = sent_original(&scene, None, ONE_PER_VB, 1_200);
        let extras = [unconfirmed(&scene.ours, 5, 900_000), confirmed(&scene.ours, 6, 200_000)];
        let payload = cancel(&scene, &original, &extras).unwrap().payload;
        let mut expected = original.spends();
        expected.push(extras[1].outpoint());
        assert_eq!(payload.outpoints(), expected, "BIP-125 rule 2 rules the other one out");
        assert_eq!(payload.fee(), units(10 * 177));

        let alone = cancel(&scene, &original, &extras[..1]);
        assert!(matches!(alone, Err(UtxoError::InsufficientFunds { .. })), "{alone:?}");
    }
}
