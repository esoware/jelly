use std::collections::BTreeSet;

use bitcoin::{Script, TxOut, Txid};
use jelly_core::{Amount, FeeLevel, FeeRate};

use crate::adapter::market::FeeContext;
use crate::adapter::watched::{Watched, sources_led_by, sources_of, spenders};
use crate::build::BuiltTx;
use crate::cpfp::{Unconfirmed, shortfall};
use crate::error::UtxoError;
use crate::fee::{check_relay_floor, fee_for};
use crate::original::Original;
use crate::params::UtxoParams;
use crate::replacement::{ReplacementRequest, build_replacement, min_replacement_rate};
use crate::sent::SentTx;
use crate::unsettled::Eviction;
use crate::utxo::{Utxo, sum};

/// How many times the chain's incremental relay fee a fee level adds to what it replaces. Nodes from
/// before Bitcoin Core 29.1 want that much, and Dogecoin Core's wallet adds it.
const LEVEL_STEPS: u64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BumpGoal {
    SpeedUp,
    Cancel,
}

#[derive(Debug, Clone)]
pub(super) struct Replacing {
    original: Original,
    sources: Vec<Watched>,
    /// `None` cancels the original.
    recipient: Option<usize>,
    to: String,
    eviction: Eviction,
    ancestors: Vec<Unconfirmed>,
}

impl Replacing {
    pub(super) fn resolve(
        params: &UtxoParams,
        watched: &[Watched],
        original: Original,
        eviction: Eviction,
        ancestors: Vec<Unconfirmed>,
        goal: BumpGoal,
    ) -> Result<Self, UtxoError> {
        let is_cancel = goal == BumpGoal::Cancel;
        let txid = original.txid();
        let pays = |entry: &Watched, script: &Script| entry.script.script_pubkey() == script;
        let spenders = spenders(watched, &original)?;
        let owned = original
            .inputs()
            .iter()
            .filter(|coin| watched.iter().any(|entry| pays(entry, coin.script_pubkey())));
        if owned.count() < original.tx().input.len() {
            return Err(UtxoError::SharedFunding { txid });
        }
        let outputs = &original.tx().output;
        let owner_of =
            |txout: &TxOut| watched.iter().find(|entry| pays(entry, &txout.script_pubkey));
        let is_spender =
            |txout: &TxOut| spenders.iter().any(|entry| pays(entry, &txout.script_pubkey));
        // A stranger, or else another address of the wallet.
        let (recipient, payment) = outputs
            .iter()
            .enumerate()
            .min_by_key(|(_, txout)| (owner_of(txout).is_some(), is_spender(txout)))
            .ok_or(UtxoError::RecipientNotFound)?;
        if is_cancel && owner_of(payment).is_some() {
            return Err(UtxoError::NothingToCancel { txid });
        }
        let mut others = outputs.iter().enumerate().rev().filter(|&(index, _)| index != recipient);
        let change = others.find_map(|(_, txout)| owner_of(txout));
        let sources = sources_led_by(change, spenders);
        let to = if is_cancel {
            sources[0].address.clone()
        } else if outputs.len() > 1 + usize::from(change.is_some()) {
            return Err(UtxoError::UnknownOutput { txid });
        } else {
            params
                .address_of(&payment.script_pubkey)
                .ok_or(UtxoError::UnnameableRecipient { txid })?
        };
        let recipient = (!is_cancel).then_some(recipient);
        Ok(Self { original, sources, recipient, to, eviction, ancestors })
    }

    /// The least a fee level pays. A custom rate can be as low as the node takes.
    pub(super) fn min_level_rate(
        &self,
        params: &UtxoParams,
        fee_context: &FeeContext,
    ) -> Result<FeeRate, UtxoError> {
        let least = min_replacement_rate(
            fee_context.incremental_relay_fee,
            &self.original,
            self.eviction.descendant_fee,
        )?;
        let step = params.incremental_relay_fee.sat_per_kwu() * LEVEL_STEPS;
        Ok(least.max(FeeRate::from_sat_per_kwu(self.original.rate().sat_per_kwu() + step)))
    }

    pub(super) fn sources(&self) -> &[Watched] {
        &self.sources
    }

    pub(super) const fn original(&self) -> &Original {
        &self.original
    }

    pub(super) fn sent(&self, params: &UtxoParams) -> SentTx {
        SentTx {
            chain: params.chain,
            tx: self.original.tx().clone(),
            prevouts: self.original.prevouts().to_vec(),
        }
    }

    pub(super) const fn evicted(&self) -> &BTreeSet<Txid> {
        &self.eviction.txids
    }

    /// The minimum leaves out what the descendants paid, which the planner adds to the fee.
    pub(super) fn build(
        &self,
        params: &UtxoParams,
        fee_context: &FeeContext,
        extras: &[Utxo],
        tip_height: u32,
        rate: FeeRate,
    ) -> Result<BuiltTx, UtxoError> {
        if rate > self.original.rate() {
            let incremental = fee_context.incremental_relay_fee;
            let minimum = min_replacement_rate(incremental, &self.original, Amount::ZERO)?;
            check_relay_floor(params, rate, minimum.max(fee_context.relay_floor))?;
        }
        // A rate that only outbids says nothing about what an ancestor should pay.
        let package_rate = rate.min(fee_context.level(FeeLevel::Fast));
        let weight = self.original.weight();
        let lift = sum([shortfall(&self.ancestors, package_rate), fee_for(package_rate, weight)])
            .saturating_sub(fee_for(rate, weight));
        let request = ReplacementRequest {
            fee_rate: rate,
            sources: sources_of(&self.sources),
            to: &self.to,
            recipient: self.recipient,
            extras,
            tip_height,
            descendant_fee: self.eviction.descendant_fee,
            incremental_relay_fee: fee_context.incremental_relay_fee,
            lift,
        };
        // The recipient never pays for an earlier payment.
        if !lift.is_zero()
            && let Ok(built) = build_replacement(params, &self.original, &request)
            && built.payload.intent().replaces.is_some_and(|by| by.reduced_payment.is_none())
        {
            return Ok(built);
        }
        let alone = ReplacementRequest { lift: Amount::ZERO, ..request };
        build_replacement(params, &self.original, &alone)
    }
}
