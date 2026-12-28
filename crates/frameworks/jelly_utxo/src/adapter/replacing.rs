use std::sync::Arc;

use bitcoin::Script;
use jelly_core::{Amount, FeeRate, TxDirection};

use crate::adapter::market::FeeContext;
use crate::adapter::watched::{
    Watched, check_signed, first_unwatched, sources_led_by, sources_of, spenders,
};
use crate::build::BuiltTx;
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

/// Never redirects funds, because `resolve` refuses an original the wallet didn't sign.
///
/// Misidentifying the change only shifts which output pays the higher fee.
#[derive(Debug, Clone)]
pub(super) struct Replacing {
    original: Original,
    sources: Vec<Watched>,
    layout: Layout,
    recipient_address: String,
    eviction: Eviction,
}

impl Replacing {
    pub(super) fn resolve(
        params: &UtxoParams,
        watched: &[Watched],
        original: Original,
        eviction: Eviction,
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
        let recipient_index = first_unwatched(watched, &original)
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
        if outputs.len() > 1 + usize::from(change.is_some()) {
            return Err(UtxoError::UnknownOutput { txid });
        }
        let layout = Layout { recipient: recipient_index, change: change.map(|(index, _)| index) };
        let sources = sources_led_by(change.map(|(_, owner)| owner), spenders);
        let recipient_address =
            params.address_of(recipient).ok_or(UtxoError::UnnameableRecipient { txid })?;
        Ok(Self { original, sources, layout, recipient_address, eviction })
    }

    pub(super) fn min_rate(&self, fee_context: &FeeContext) -> Result<FeeRate, UtxoError> {
        min_replacement_rate(
            fee_context.incremental_relay_fee,
            &self.original,
            self.eviction.descendant_fee,
        )
    }

    pub(super) fn sources(&self) -> &[Watched] {
        &self.sources
    }

    /// The direction has to match what a pass records for the same send.
    pub(super) fn sent(&self, params: &UtxoParams) -> SentTx {
        let direction =
            if self.sources.iter().any(|source| source.address == self.recipient_address) {
                TxDirection::SelfTransfer
            } else {
                TxDirection::Outgoing
            };
        let tx = self.original.tx();
        SentTx {
            chain: params.chain,
            address_id: self.sources[0].address_id,
            decoded: Arc::new(Decoded::new(tx.clone(), self.original.prevouts())),
            direction,
            to: self.recipient_address.clone(),
            amount: value_of(&tx.output[self.layout.recipient]),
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
            let minimum = min_replacement_rate(incremental, &self.original, Amount::ZERO)?;
            check_relay_floor(params, rate, minimum.max(fee_context.relay_floor))?;
        }
        let request = ReplacementRequest {
            fee_rate: rate,
            sources: sources_of(&self.sources),
            to: &self.recipient_address,
            layout: self.layout,
            extras,
            tip_height,
            descendant_fee: self.eviction.descendant_fee,
            incremental_relay_fee: fee_context.incremental_relay_fee,
            lift,
        };
        build_replacement(params, &self.original, &request)
    }
}
