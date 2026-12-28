use std::sync::Arc;

use bitcoin::{Script, Weight};
use jelly_core::{Amount, FeeRate, TxDirection};

use crate::adapter::market::FeeContext;
use crate::adapter::watched::{
    Watched, check_signed, first_unwatched, sources_led_by, sources_of, spenders,
};
use crate::build::BuiltTx;
use crate::cancel::{CancelRequest, build_cancel, cancel_weight};
use crate::error::UtxoError;
use crate::fee::check_relay_floor;
use crate::original::Original;
use crate::params::UtxoParams;
use crate::pass::Decoded;
use crate::replacement::{Layout, ReplacementRequest, build_replacement, min_replacement_rate};
use crate::sent::SentTx;
use crate::unsettled::Eviction;
use crate::utxo::{Utxo, value_of};
use crate::verify::Commitment;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    SpeedUp,
    Cancel,
}

#[derive(Debug, Clone)]
enum Plan {
    /// Misidentifying the change only shifts which output pays the higher fee.
    SpeedUp {
        layout: Layout,
        recipient_address: String,
    },
    Cancel,
}

/// Never redirects funds, because `resolve` refuses an original the wallet didn't sign.
#[derive(Debug, Clone)]
pub(super) struct Replacing {
    original: Original,
    /// Change goes to the first, and so does everything on a cancel.
    sources: Vec<Watched>,
    plan: Plan,
    /// The output of the original that paid somebody, if any did.
    recipient: usize,
    eviction: Eviction,
}

impl Replacing {
    pub(super) fn resolve(
        params: &UtxoParams,
        watched: &[Watched],
        original: Original,
        eviction: Eviction,
        purpose: Purpose,
    ) -> Result<Self, UtxoError> {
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
        check_signed(watched, &original, Commitment::Whole)?;
        let outputs = &original.tx().output;
        let paid = first_unwatched(watched, &original);
        if purpose == Purpose::Cancel && paid.is_none() {
            return Err(UtxoError::NothingToCancel { txid });
        }
        let recipient_index = paid
            .or_else(|| {
                outputs.iter().position(|txout| {
                    !spenders.iter().any(|entry| pays(entry, &txout.script_pubkey))
                })
            })
            .unwrap_or(0);
        let recipient =
            &outputs.get(recipient_index).ok_or(UtxoError::RecipientNotFound)?.script_pubkey;
        let change = outputs
            .iter()
            .enumerate()
            .rev()
            .filter(|&(index, _)| index != recipient_index)
            .find_map(|(index, txout)| {
                let owner = watched.iter().find(|entry| pays(entry, &txout.script_pubkey))?;
                Some((index, owner))
            });
        let plan = match purpose {
            Purpose::SpeedUp => {
                if outputs.len() > 1 + usize::from(change.is_some()) {
                    return Err(UtxoError::UnknownOutput { txid });
                }
                let change = change.map(|(index, _)| index);
                let layout = Layout { recipient: recipient_index, change };
                let recipient_address =
                    params.address_of(recipient).ok_or(UtxoError::UnnameableRecipient { txid })?;
                Plan::SpeedUp { layout, recipient_address }
            }
            Purpose::Cancel => Plan::Cancel,
        };
        let sources = sources_led_by(change.map(|(_, owner)| owner), spenders);
        Ok(Self { original, sources, plan, recipient: recipient_index, eviction })
    }

    /// Assumes a sped-up payment weighs the same as the original.
    fn weight(&self) -> Weight {
        match self.plan {
            Plan::SpeedUp { .. } => self.original.weight(),
            Plan::Cancel => cancel_weight(self.original.inputs(), &self.sources[0].script),
        }
    }

    pub(super) fn min_rate(&self, fee_context: &FeeContext) -> Result<FeeRate, UtxoError> {
        min_replacement_rate(
            fee_context.incremental_relay_fee,
            &self.original,
            self.weight(),
            self.eviction.descendant_fee,
        )
    }

    pub(super) fn sources(&self) -> &[Watched] {
        &self.sources
    }

    /// The direction has to match what a pass records for the same send.
    pub(super) fn sent(&self, params: &UtxoParams) -> SentTx {
        let tx = self.original.tx();
        let paid = &tx.output[self.recipient];
        let is_transfer = self
            .sources
            .iter()
            .any(|source| source.script.script_pubkey() == paid.script_pubkey.as_script());
        SentTx {
            chain: params.chain,
            address_id: self.sources[0].address_id,
            decoded: Arc::new(Decoded::new(tx.clone(), self.original.prevouts())),
            direction: if is_transfer { TxDirection::SelfTransfer } else { TxDirection::Outgoing },
            to: params.address_of(&paid.script_pubkey),
            amount: value_of(paid),
        }
    }

    pub(super) const fn original(&self) -> &Original {
        &self.original
    }

    pub(super) const fn eviction(&self) -> &Eviction {
        &self.eviction
    }

    /// The minimum leaves out what the descendants paid, which the planner adds to the fee.
    pub(super) fn build(
        &self,
        params: &UtxoParams,
        fee_context: &FeeContext,
        extras: &[Utxo],
        tip_height: u32,
        rate: FeeRate,
        lift: Amount,
    ) -> Result<BuiltTx, UtxoError> {
        if rate > self.original.rate() {
            let incremental = fee_context.incremental_relay_fee;
            let minimum =
                min_replacement_rate(incremental, &self.original, self.weight(), Amount::ZERO)?;
            check_relay_floor(params, rate, minimum.max(fee_context.relay_floor))?;
        }
        let sources = sources_of(&self.sources);
        let descendant_fee = self.eviction.descendant_fee;
        let incremental_relay_fee = fee_context.incremental_relay_fee;
        match self.plan {
            Plan::SpeedUp { layout, ref recipient_address } => {
                let request = ReplacementRequest {
                    fee_rate: rate,
                    sources,
                    to: recipient_address,
                    layout,
                    extras,
                    tip_height,
                    descendant_fee,
                    incremental_relay_fee,
                    lift,
                };
                build_replacement(params, &self.original, &request)
            }
            Plan::Cancel => {
                let request = CancelRequest {
                    fee_rate: rate,
                    sources,
                    extras,
                    tip_height,
                    descendant_fee,
                    incremental_relay_fee,
                    lift,
                };
                build_cancel(params, &self.original, &request)
            }
        }
    }
}
