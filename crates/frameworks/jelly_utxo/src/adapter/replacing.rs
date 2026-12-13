use bitcoin::{Script, ScriptBuf};
use jelly_core::{FeeRate, TxDirection};

use crate::adapter::market::FeeContext;
use crate::adapter::state::Descendants;
use crate::adapter::watched::{Watched, sources_led_by, sources_of, spenders};
use crate::build::BuiltTx;
use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::UtxoParams;
use crate::replacement::{ReplacementRequest, build_replacement, min_replacement_rate};
use crate::utxo::Utxo;

/// Misidentifying the change only shifts which output pays the higher fee, never
/// redirects funds.
#[derive(Debug, Clone)]
pub(super) struct Replacing {
    original: Original,
    sources: Vec<Watched>,
    recipient: ScriptBuf,
    recipient_address: String,
    descendants: Descendants,
}

impl Replacing {
    pub(super) fn resolve(
        params: &UtxoParams,
        watched: &[Watched],
        original: Original,
        descendants: Descendants,
    ) -> Result<Self, UtxoError> {
        let txid = original.txid();
        let pays = |entry: &Watched, script: &Script| entry.script.script_pubkey() == script;
        let spenders = spenders(watched, &original)?;
        let outputs = &original.tx().output;
        let recipient_index = outputs
            .iter()
            .position(|txout| !spenders.iter().any(|entry| pays(entry, &txout.script_pubkey)))
            .unwrap_or(0);
        let recipient =
            outputs.get(recipient_index).ok_or(UtxoError::RecipientNotFound)?.script_pubkey.clone();
        let change = outputs
            .iter()
            .enumerate()
            .rev()
            .filter(|&(index, _)| index != recipient_index)
            .find_map(|(_, txout)| watched.iter().find(|entry| pays(entry, &txout.script_pubkey)));
        let sources = sources_led_by(change, spenders);
        let recipient_address =
            params.address_of(&recipient).ok_or(UtxoError::UnnameableRecipient { txid })?;
        Ok(Self { original, sources, recipient, recipient_address, descendants })
    }

    pub(super) fn min_rate(&self, fee_context: &FeeContext) -> Result<FeeRate, UtxoError> {
        min_replacement_rate(
            fee_context.incremental_relay_fee,
            &self.original,
            self.descendants.fee,
        )
    }

    pub(super) fn sources(&self) -> &[Watched] {
        &self.sources
    }

    /// The direction has to match what a pass records for the same send.
    pub(super) fn pending(&self) -> CursorPending {
        let direction =
            if self.sources.iter().any(|source| source.address == self.recipient_address) {
                TxDirection::SelfTransfer
            } else {
                TxDirection::Outgoing
            };
        CursorPending { txid: self.original.txid(), direction, spends: self.original.spends() }
    }

    pub(super) const fn evicted(&self) -> usize {
        self.descendants.count
    }

    pub(super) fn build(
        &self,
        params: &UtxoParams,
        fee_context: &FeeContext,
        extras: &[Utxo],
        tip_height: u32,
        rate: FeeRate,
    ) -> Result<BuiltTx, UtxoError> {
        let request = ReplacementRequest {
            fee_rate: rate,
            sources: sources_of(&self.sources),
            to: &self.recipient_address,
            to_script: &self.recipient,
            extras,
            tip_height,
            descendant_fee: self.descendants.fee,
            incremental_relay_fee: fee_context.incremental_relay_fee,
        };
        build_replacement(params, &self.original, &request)
    }
}
