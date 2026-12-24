//! The child fee follows Electrum's `get_child_fee_from_total_feerate`, except that the
//! package includes every unconfirmed ancestor that pays less than the rate asked for.
//!
//! A miner scores the child with those and takes the others without it.

use std::iter::once;

use bitcoin::{Txid, Weight};
use jelly_core::{Amount, FeeRate};

use crate::build::{BuiltTx, Source, assemble, participants};
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::UtxoParams;
use crate::payload::{Intent, UtxoPayload};
use crate::select::{Eligible, LeftOut, Selection, Strategy, ordered_candidates};
use crate::utxo::{Utxo, sum, tx_out};
use crate::{fee, weight};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unconfirmed {
    pub(crate) txid: Txid,
    pub(crate) fee: Amount,
    pub(crate) weight: Weight,
}

impl Unconfirmed {
    fn rate(&self) -> FeeRate {
        fee::rate_for(self.fee, self.weight)
    }
}

impl From<&Original> for Unconfirmed {
    fn from(original: &Original) -> Self {
        Self { txid: original.txid(), fee: original.fee(), weight: original.weight() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Package {
    parent: Unconfirmed,
    ancestors: Vec<Unconfirmed>,
}

impl Package {
    pub(crate) const fn new(parent: Unconfirmed, ancestors: Vec<Unconfirmed>) -> Self {
        Self { parent, ancestors }
    }

    pub(crate) const fn parent(&self) -> Txid {
        self.parent.txid
    }

    /// The parent and the ancestors that hold it below `rate`.
    fn lifted(&self, rate: FeeRate) -> Lifted {
        let ancestors = self.ancestors.iter().filter(|ancestor| ancestor.rate() < rate);
        Lifted::of(once(&self.parent).chain(ancestors))
    }

    /// The highest rate the parent gets mined at as it stands.
    pub(crate) fn rate(&self) -> FeeRate {
        let mut slowest_first = self.ancestors.clone();
        slowest_first.sort_by_key(Unconfirmed::rate);
        let mut members = vec![self.parent];
        let mut rate = Lifted::of(&members).rate();
        for ancestor in slowest_first {
            if ancestor.rate() >= rate {
                break;
            }
            members.push(ancestor);
            rate = Lifted::of(&members).rate();
        }
        rate
    }
}

#[derive(Debug, Clone, Copy)]
struct Lifted {
    fee: Amount,
    /// Sums per-transaction vsizes, as a node counts an ancestor package.
    vsize: u64,
}

impl Lifted {
    fn of<'a>(members: impl IntoIterator<Item = &'a Unconfirmed>) -> Self {
        let mut lifted = Self { fee: Amount::ZERO, vsize: 0 };
        for member in members {
            lifted.fee = sum([lifted.fee, member.fee]);
            lifted.vsize += weight::vsize(member.weight);
        }
        lifted
    }

    fn rate(self) -> FeeRate {
        fee::rate_for(self.fee, Weight::from_vb_unwrap(self.vsize))
    }
}

fn child_fee(
    package: &Package,
    rate: FeeRate,
    relay_floor: FeeRate,
    child_weight: Weight,
) -> Amount {
    let lifted = package.lifted(rate);
    let total_vsize = lifted.vsize + weight::vsize(child_weight);
    let total = fee::fee_for(rate, Weight::from_vb_unwrap(total_vsize));
    let lift = total.saturating_sub(lifted.fee);
    lift.max(fee::fee_for(relay_floor, child_weight))
}

#[derive(Debug, Clone)]
pub(crate) struct ChildRequest<'a> {
    pub(crate) fee_rate: FeeRate,
    pub(crate) sources: Vec<Source<'a>>,
    pub(crate) change: &'a Utxo,
    /// Only confirmed ones get added, since an unconfirmed one brings ancestors the
    /// package doesn't price.
    pub(crate) extras: &'a [Utxo],
    pub(crate) tip_height: u32,
    pub(crate) relay_floor: FeeRate,
}

pub(crate) fn build_child(
    params: &UtxoParams,
    package: &Package,
    request: &ChildRequest<'_>,
) -> Result<BuiltTx, UtxoError> {
    let current = package.rate();
    if request.fee_rate <= current {
        return Err(UtxoError::RateNotIncreased {
            txid: package.parent(),
            old: current,
            unit: params.fee_rate_unit,
        });
    }
    fee::check_relay_floor(params, request.fee_rate, request.relay_floor)?;
    let to = &request.sources[0];
    let dust = params.dust_threshold(to.script.script_pubkey());
    let mut extras = ordered_candidates(request.extras, request.fee_rate, Eligible::Confirmed)
        .into_iter()
        .filter(|coin| {
            coin.outpoint() != request.change.outpoint()
                && coin.is_selectable(params, request.tip_height)
        });

    let mut inputs = vec![request.change.clone()];
    let (weight, child, value) = loop {
        let weight =
            weight::predict_weight(inputs.iter().map(Utxo::kind), [to.script.script_pubkey()]);
        let child = child_fee(package, request.fee_rate, request.relay_floor, weight);
        let available = Utxo::total(&inputs);
        if let Some(value) = available.checked_sub(child).filter(|value| *value >= dust) {
            break (weight, child, value);
        }
        let Some(coin) = extras.next() else {
            return Err(UtxoError::InsufficientFunds { needed: sum([child, dust]), available });
        };
        inputs.push(coin);
    };
    weight::check_standard_weight(params, weight, inputs.len())?;
    fee::check_fee_ceiling(params, child)?;
    let tx = assemble(
        params,
        &inputs,
        vec![tx_out(value, to.script.script_pubkey().to_owned())?],
        request.tip_height,
    )?;
    let payload = UtxoPayload::assemble(
        tx,
        &inputs,
        &Intent {
            sources: participants(&request.sources, &inputs, true),
            to: to.address.to_owned(),
            strategy: Strategy::ChildPaysForParent,
            donated: Amount::ZERO,
            replaces: None,
            pays_for: Some(package.parent()),
        },
    )?;
    let selection = Selection {
        inputs,
        recipient_value: value,
        change: None,
        donated: Amount::ZERO,
        fee: child,
        weight,
        strategy: Strategy::ChildPaysForParent,
        left_out: LeftOut::default(),
    };
    Ok(BuiltTx { payload, selection })
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use bitcoin::{OutPoint, Transaction};
    use jelly_core::TxWarningKind;

    use super::*;
    use crate::fixtures::{
        FLOOR_QUOTE, ONE_PER_VB, Scene, TEN_PER_VB, confirmed, litecoin_scene, sent_original,
    };
    use crate::preview::preview;
    use crate::sign::sign_tx;
    use crate::test_util::{TIP, fixture_txid, kwu, units};
    use crate::utxo::Origin;

    fn pending(seed: usize, fee: u64, vsize: u64) -> Unconfirmed {
        Unconfirmed {
            txid: fixture_txid(seed),
            fee: units(fee),
            weight: Weight::from_vb_unwrap(vsize),
        }
    }

    #[test]
    fn the_child_pays_the_package_rate_over_both_sizes_less_what_the_parent_paid() {
        let package = Package::new(pending(1, 200, 200), Vec::new());
        let child = Weight::from_vb_unwrap(110);
        assert_eq!(child_fee(&package, TEN_PER_VB, ONE_PER_VB, child), units(2_900));
        assert_eq!(package.rate(), ONE_PER_VB);
    }

    #[test]
    fn every_unconfirmed_ancestor_is_lifted_with_the_parent() {
        let package = Package::new(pending(1, 200, 200), vec![pending(2, 150, 150)]);
        let child = Weight::from_vb_unwrap(110);
        assert_eq!(
            child_fee(&package, TEN_PER_VB, ONE_PER_VB, child),
            units(4_600 - 350),
            "460 virtual bytes at ten, less the 350 the two already paid"
        );
    }

    #[test]
    fn a_package_that_already_pays_the_rate_still_leaves_the_child_its_relay_fee() {
        let package = Package::new(pending(1, 20_000, 200), Vec::new());
        let child = Weight::from_vb_unwrap(110);
        assert_eq!(child_fee(&package, TEN_PER_VB, ONE_PER_VB, child), units(110));
    }

    #[test]
    fn a_package_fee_rounds_up_so_the_rate_is_reached() {
        let package = Package::new(pending(1, 100, 101), Vec::new());
        let child = Weight::from_vb_unwrap(110);
        let rate = kwu(375);
        assert_eq!(
            child_fee(&package, rate, ONE_PER_VB, child),
            units(217),
            "211 virtual bytes at 1.5 is 316.5, which rounds up to 317, less the 100 paid"
        );
    }

    struct Parent {
        scene: Scene,
        tx: Transaction,
        package: Package,
        change: Utxo,
    }

    fn parent(funded: u64, paid: u64) -> Parent {
        let scene = litecoin_scene();
        let (original, _) = sent_original(&scene, Some(paid), ONE_PER_VB, funded);
        let tx = original.tx().clone();
        let change_value = tx.output[1].value.to_sat();
        let change = Utxo::new(
            OutPoint { txid: tx.compute_txid(), vout: 1 },
            units(change_value),
            scene.ours.script().clone(),
            None,
            Origin::Own,
        );
        Parent {
            scene,
            tx,
            package: Package::new(Unconfirmed::from(&original), Vec::new()),
            change,
        }
    }

    impl Parent {
        fn request<'a>(&'a self, rate: FeeRate, extras: &'a [Utxo]) -> ChildRequest<'a> {
            ChildRequest {
                fee_rate: rate,
                sources: self.scene.own_source().to_vec(),
                change: &self.change,
                extras,
                tip_height: TIP,
                relay_floor: self.scene.params.min_relay_fee,
            }
        }
    }

    #[test]
    fn a_child_spends_the_change_and_pays_it_back_less_the_package_fee() {
        let parent = parent(500_000, 100_000);
        let built =
            build_child(&parent.scene.params, &parent.package, &parent.request(TEN_PER_VB, &[]))
                .unwrap();
        let tx = built.payload.unsigned_tx();
        assert_eq!(built.payload.outpoints(), [parent.change.outpoint()]);
        assert_eq!(tx.output.len(), 1);
        let output = &tx.output[0];
        assert_eq!(output.script_pubkey, *parent.scene.ours.script_pubkey());
        let expected = child_fee(&parent.package, TEN_PER_VB, ONE_PER_VB, built.selection.weight);
        assert_eq!(built.selection.fee, expected);
        assert_eq!(sum([units(output.value.to_sat()), expected]), parent.change.value());
        assert_eq!(built.payload.intent().pays_for, Some(parent.tx.compute_txid()));

        let shown = preview(&parent.scene.params, &built.payload, FLOOR_QUOTE).unwrap();
        assert!(shown.amount.is_zero(), "nothing leaves the wallet but the fee");
        assert_eq!(shown.fee, expected);
        assert!(
            shown.warnings.iter().any(|warning| warning.kind == TxWarningKind::ChildPays
                && warning.message.contains("second transaction")),
            "{:?}",
            shown.warnings
        );
        let signed =
            sign_tx(&parent.scene.params, &built.payload, &[parent.scene.ours.material()]).unwrap();
        assert_eq!(signed.txid(), built.payload.unsigned_txid());
    }

    #[test]
    fn a_change_too_small_to_pay_is_topped_up_from_a_confirmed_coin() {
        let parent = parent(105_000, 100_000);
        let extras = [confirmed(&parent.scene.ours, 9, 50_000)];
        let built = build_child(
            &parent.scene.params,
            &parent.package,
            &parent.request(kwu(25_000), &extras),
        )
        .unwrap();
        assert_eq!(built.payload.outpoints().len(), 2);
        assert_eq!(built.payload.outpoints()[0], parent.change.outpoint());
    }

    #[test]
    fn a_child_adds_only_the_inputs_needed_to_leave_a_non_dust_output() {
        let parent = parent(105_000, 100_000);
        let extras = [
            confirmed(&parent.scene.ours, 5, 18_000),
            confirmed(&parent.scene.ours, 6, 20_000),
            confirmed(&parent.scene.ours, 7, 19_000),
        ];
        let built = build_child(
            &parent.scene.params,
            &parent.package,
            &parent.request(kwu(25_000), &extras),
        )
        .unwrap();
        assert_eq!(
            built.payload.outpoints(),
            [parent.change.outpoint(), extras[1].outpoint(), extras[2].outpoint()]
        );
        assert_eq!(
            sum([built.selection.recipient_value, built.selection.fee]),
            Utxo::total(&built.selection.inputs)
        );
        assert!(
            built.selection.recipient_value
                >= parent.scene.params.dust_threshold(parent.scene.ours.script().script_pubkey())
        );
    }

    #[test]
    fn an_unconfirmed_coin_is_never_added_to_a_child() {
        let parent = parent(105_000, 100_000);
        let extra = Utxo::new(
            OutPoint { txid: fixture_txid(9), vout: 0 },
            units(50_000),
            parent.scene.ours.script().clone(),
            None,
            Origin::Own,
        );
        let error = build_child(
            &parent.scene.params,
            &parent.package,
            &parent.request(kwu(25_000), from_ref(&extra)),
        )
        .unwrap_err();
        assert!(matches!(error, UtxoError::InsufficientFunds { .. }), "{error:?}");
    }

    #[test]
    fn a_rate_the_package_already_pays_is_refused() {
        let parent = parent(500_000, 100_000);
        let current = parent.package.rate();
        let error =
            build_child(&parent.scene.params, &parent.package, &parent.request(current, &[]))
                .unwrap_err();
        assert!(
            matches!(error, UtxoError::RateNotIncreased { txid, .. } if txid == parent.tx.compute_txid()),
            "{error:?}"
        );
    }

    /// Bitcoin Core's `MiniMiner` mines an ancestor that already pays the rate on its own, then
    /// scores what is left without it.
    #[test]
    fn bug_a_parent_stuck_behind_an_ancestor_that_pays_well_can_still_be_sped_up() {
        let parent = parent(500_000, 100_000);
        let stuck = parent.package.parent;
        let package = Package::new(stuck, vec![pending(9, 20_000, 200)]);
        let built = build_child(&parent.scene.params, &package, &parent.request(TEN_PER_VB, &[]))
            .expect("the parent pays one per virtual byte, so ten is an increase");
        let vsize = weight::vsize(stuck.weight) + weight::vsize(built.selection.weight);
        let paid = sum([stuck.fee, built.selection.fee]);
        assert!(
            paid >= units(vsize * 10),
            "the parent and the child should pay ten per virtual byte, but pay {paid} over {vsize}"
        );
    }
}
