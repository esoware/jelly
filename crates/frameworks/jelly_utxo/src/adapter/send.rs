use std::collections::BTreeSet;
use std::time::Duration;

use bitcoin::consensus::deserialize;
use bitcoin::{Script, ScriptBuf, Transaction, Txid};
use jelly_core::{
    FeeLevel, FeeRate, KeyMaterial, RetryPolicy, SendAmount, SignedTx, TxId, TxPayload, TxRequest,
    TxWarning, UnsignedTx,
};
use tokio::time::timeout;

use crate::adapter::client::UtxoClient;
use crate::adapter::holdings::Holdings;
use crate::adapter::market::FeeContext;
use crate::adapter::watched::{Watched, sources_of};
use crate::build::{BuildRequest, BuiltTx, build_tx};
use crate::cpfp::Waiting;
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::payload::UtxoPayload;
use crate::preview::{PreviewQuote, conflict_warning, contested_warning, preview};
use crate::script::SpendableScript;
use crate::sign::{Signed, sign_tx};
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

/// A payment doesn't wait long for a height it can do without.
const TIP_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(super) struct Plan {
    /// Never empty.
    sources: Vec<Watched>,
    to: String,
    to_script: ScriptBuf,
    amount: SendAmount,
    holdings: Holdings,
    pub(super) tip_height: u32,
}

impl Plan {
    pub(super) async fn resolve(
        params: &UtxoParams,
        client: &UtxoClient,
        sources: Vec<Watched>,
        holdings: Holdings,
        request: &TxRequest,
    ) -> Result<Self, UtxoError> {
        let to = params.canonical(&request.to)?;
        let to_script = params.script_pubkey(&to)?;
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

/// The lower of `tip_height` and what the server that would take the payment states now, since a
/// node refuses a locktime at a block it hasn't seen.
///
/// A step back for every payment would let one be mined again in the block it guards.
pub(super) async fn lock_height(params: &UtxoParams, client: &UtxoClient, tip_height: u32) -> u32 {
    if !params.has_height_locktime {
        return tip_height;
    }
    match timeout(TIP_WAIT, client.tip_height()).await {
        Ok(Ok(stated)) => stated.min(tip_height),
        Ok(Err(_)) | Err(_) => tip_height,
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
    built: &BuiltTx,
    fee_context: &FeeContext,
    evicted: usize,
    waiting: Waiting,
) -> Result<UnsignedTx, UtxoError> {
    let quote = PreviewQuote {
        fast: fee_context.level(FeeLevel::Fast),
        slow_market: fee_context.slow_market,
        is_market_read: fee_context.is_market_read,
        evicted,
        waiting,
        left_out: built.left_out,
    };
    let preview = preview(params, &built.payload, quote)?;
    Ok(UnsignedTx { preview, payload: TxPayload::from_bytes(built.payload.encode()) })
}

pub(super) fn payload_of(params: &UtxoParams, tx: &UnsignedTx) -> Result<UtxoPayload, UtxoError> {
    params.check_chain(tx.chain())?;
    UtxoPayload::decode(tx.payload.as_bytes())
}

/// `keys` follow the preview's sources, which have to match the payload's.
pub(super) fn sign(
    params: &UtxoParams,
    tx: &UnsignedTx,
    payload: &UtxoPayload,
    keys: &[KeyMaterial],
) -> Result<Signed, UtxoError> {
    if payload.intent().sources != tx.preview.from {
        return Err(UtxoError::payload("the sources differ from the preview's"));
    }
    sign_tx(params, payload, keys)
}

/// Litecoin Core, Bitcoin Cash Node, and Dogecoin Core use Bitcoin Core's reject
/// strings, so one classifier in `jelly_electrum` covers every chain.
pub(super) async fn deliver(
    params: &UtxoParams,
    client: &UtxoClient,
    tx: &SignedTx,
) -> Result<TxId, UtxoError> {
    params.check_chain(tx.chain())?;
    let decoded: Transaction =
        deserialize(tx.raw.as_bytes()).map_err(|_| UtxoError::NotATransaction)?;
    match client.broadcast(&decoded).await {
        Ok(txid) => Ok(params.txid(txid)),
        Err(error)
            if error
                .rejection()
                .is_some_and(|rejection| rejection.retry == RetryPolicy::AlreadyLanded) =>
        {
            Ok(tx.txid.clone())
        }
        Err(error) => Err(error),
    }
}
