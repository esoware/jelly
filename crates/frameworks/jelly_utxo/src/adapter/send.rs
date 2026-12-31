use std::collections::BTreeSet;

use bitcoin::{Script, ScriptBuf, Transaction, Txid};
use jelly_core::{
    FeeLevel, FeeRate, KeyMaterial, ReplacedTx, SendAmount, TxPayload, TxRequest, TxWarning,
    UnsignedTx,
};

use crate::adapter::client::UtxoClient;
use crate::adapter::holdings::Holdings;
use crate::adapter::market::FeeContext;
use crate::adapter::watched::{Watched, sources_of};
use crate::address::ParsedAddress;
use crate::build::{BuildRequest, BuiltTx, build_tx};
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::payload::UtxoPayload;
use crate::preview::{PreviewQuote, conflict_warning, contested_warning, preview};
use crate::script::SpendableScript;
use crate::sign::sign_tx;
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

#[derive(Debug, Clone)]
pub(super) struct Plan {
    /// Never empty.
    sources: Vec<Watched>,
    to: String,
    to_script: ScriptBuf,
    amount: SendAmount,
    holdings: Holdings,
    tip_height: u32,
}

impl Plan {
    pub(super) async fn resolve(
        params: &UtxoParams,
        client: &UtxoClient,
        sources: Vec<Watched>,
        holdings: Holdings,
        request: &TxRequest,
    ) -> Result<Self, UtxoError> {
        let ParsedAddress { canonical: to, script: to_script } = params.codec.parse(&request.to)?;
        let tip_height = tip_height(client, holdings.tip).await?;
        Ok(Self { sources, to, to_script, amount: request.amount, holdings, tip_height })
    }

    pub(super) const fn unsettled(&self) -> &Unsettled {
        &self.holdings.unsettled
    }

    pub(super) fn contested_warnings(
        &self,
        params: &UtxoParams,
        conflicts: &BTreeSet<Txid>,
    ) -> Vec<TxWarning> {
        if self.is_send_max() && conflicts.is_empty() && !self.holdings.contested.is_empty() {
            return vec![contested_warning(params, Utxo::total(&self.holdings.contested))];
        }
        conflicts.iter().copied().map(conflict_warning).collect()
    }

    pub(super) fn to_script(&self) -> &Script {
        &self.to_script
    }

    pub(super) const fn is_send_max(&self) -> bool {
        matches!(self.amount, SendAmount::Max)
    }

    pub(super) fn change_script(&self) -> &SpendableScript {
        &self.sources[0].script
    }
}

pub(super) async fn tip_height(client: &UtxoClient, known: Option<u32>) -> Result<u32, UtxoError> {
    match known {
        Some(height) => Ok(height),
        None => client.tip_height().await,
    }
}

/// Never taking contested coins would strand those of a payment every node has forgotten.
pub(super) fn build(
    params: &UtxoParams,
    fee_context: &FeeContext,
    plan: &Plan,
    rate: FeeRate,
) -> Result<BuiltTx, UtxoError> {
    let Holdings { ref free, ref contested, .. } = plan.holdings;
    let build_from = |coins: &[Utxo]| {
        let request = BuildRequest {
            sources: sources_of(&plan.sources),
            to: &plan.to,
            to_script: &plan.to_script,
            amount: plan.amount,
            fee_rate: rate,
            coins,
            tip_height: plan.tip_height,
            relay_floor: fee_context.relay_floor,
        };
        build_tx(params, &request)
    };
    match build_from(free) {
        Err(
            UtxoError::InsufficientFunds { .. }
            | UtxoError::Held { .. }
            | UtxoError::TooManyInputs { .. }
            | UtxoError::Dust { .. },
        ) if !contested.is_empty() => build_from(&[free.as_slice(), contested].concat()),
        built => built,
    }
}

/// The preview comes from the payload the signer consumes, so the user approves
/// exactly what gets signed.
pub(super) fn unsigned(
    params: &UtxoParams,
    built: BuiltTx,
    fee_context: &FeeContext,
    evicted: usize,
    waits_for_slower: bool,
) -> Result<UnsignedTx, UtxoError> {
    let quote = PreviewQuote {
        fast: fee_context.level(FeeLevel::Fast),
        slow_market: fee_context.slow_market,
        is_market_read: fee_context.is_market_read,
        evicted,
        waits_for_slower,
        left_out: built.left_out,
    };
    let preview = preview(params, &built.payload, quote)?;
    let replaces = built.payload.intent().replaces.map(|replaced| ReplacedTx {
        txid: params.txid(replaced.txid),
        is_canceled: replaced.is_canceled,
    });
    Ok(UnsignedTx { preview, payload: TxPayload::new(built.payload), replaces })
}

pub(super) fn payload_of<'a>(
    params: &UtxoParams,
    tx: &'a UnsignedTx,
) -> Result<&'a UtxoPayload, UtxoError> {
    params.check_chain(tx.chain())?;
    tx.payload.read().ok_or_else(|| UtxoError::payload("another adapter built it"))
}

/// `keys` follow the preview's sources, which have to match the payload's.
pub(super) fn sign(
    params: &UtxoParams,
    tx: &UnsignedTx,
    payload: &UtxoPayload,
    keys: &[KeyMaterial],
) -> Result<Transaction, UtxoError> {
    if payload.intent().sources != tx.preview.from {
        return Err(UtxoError::payload("the sources differ from the preview's"));
    }
    sign_tx(params, payload, keys)
}
