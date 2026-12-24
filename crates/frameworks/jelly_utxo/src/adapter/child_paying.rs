use bitcoin::OutPoint;
use jelly_core::FeeRate;

use crate::adapter::market::FeeContext;
use crate::adapter::watched::{Watched, sources_led_by, sources_of, spenders};
use crate::build::BuiltTx;
use crate::cpfp::{ChildRequest, Package, Unconfirmed, build_child};
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::UtxoParams;
use crate::utxo::{Origin, Utxo, value_of};

#[derive(Debug, Clone)]
pub(super) struct ChildPaying {
    package: Package,
    sources: Vec<Watched>,
    change: Utxo,
}

impl ChildPaying {
    pub(super) fn resolve(
        watched: &[Watched],
        original: &Original,
        ancestors: Vec<Unconfirmed>,
    ) -> Result<Self, UtxoError> {
        let txid = original.txid();
        let spenders = spenders(watched, original)?;
        let owner_of = |script: &bitcoin::Script| {
            watched.iter().find(|entry| entry.script.script_pubkey() == script)
        };
        let outputs = &original.tx().output;
        let payment = outputs.iter().position(|txout| owner_of(&txout.script_pubkey).is_none());
        let (index, owner) = outputs
            .iter()
            .enumerate()
            .rev()
            .filter(|&(index, _)| Some(index) != payment)
            .find_map(|(index, txout)| owner_of(&txout.script_pubkey).map(|owner| (index, owner)))
            .ok_or(UtxoError::NoChange { txid })?;
        let vout = u32::try_from(index).expect("a decoded transaction has under 2^32 outputs");
        let change = Utxo::new(
            OutPoint { txid, vout },
            value_of(&outputs[index]),
            owner.script.clone(),
            None,
            Origin::Ordinary,
        );
        Ok(Self {
            package: Package::new(Unconfirmed::from(original), ancestors),
            sources: sources_led_by(Some(owner), spenders),
            change,
        })
    }

    pub(super) const fn change(&self) -> &Utxo {
        &self.change
    }

    pub(super) fn sources(&self) -> &[Watched] {
        &self.sources
    }

    pub(super) fn min_rate(&self) -> FeeRate {
        FeeRate::from_sat_per_kwu(self.package.rate().sat_per_kwu().saturating_add(1))
    }

    pub(super) fn build(
        &self,
        params: &UtxoParams,
        fee_context: &FeeContext,
        coins: &[Utxo],
        tip_height: u32,
        rate: FeeRate,
    ) -> Result<BuiltTx, UtxoError> {
        let change = coins
            .iter()
            .find(|coin| coin.outpoint() == self.change.outpoint())
            .ok_or(UtxoError::ChangeSpent { txid: self.package.parent() })?;
        let request = ChildRequest {
            fee_rate: rate,
            sources: sources_of(&self.sources),
            change,
            extras: coins,
            tip_height,
            relay_floor: fee_context.relay_floor,
        };
        build_child(params, &self.package, &request)
    }
}
