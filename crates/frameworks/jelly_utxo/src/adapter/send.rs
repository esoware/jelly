use std::collections::BTreeSet;

use bitcoin::consensus::deserialize;
use bitcoin::{OutPoint, Script, ScriptBuf, Transaction, Txid};
use jelly_core::{
    FeeLevel, FeeRate, KeyMaterial, RawTx, RetryPolicy, SendAmount, SignedTx, TxId, TxPayload,
    TxRequest, TxWarning, UnsignedTx,
};

use crate::adapter::client::UtxoClient;
use crate::adapter::holdings::Holdings;
use crate::adapter::market::FeeContext;
use crate::adapter::watched::{Watched, sources_of};
use crate::build::{BuildRequest, BuiltTx, build_tx};
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::payload::UtxoPayload;
use crate::preview::{PreviewQuote, conflict_warning, contested_warning, preview};
use crate::script::SpendableScript;
use crate::sign::sign_tx;
use crate::utxo::Utxo;

#[derive(Debug, Clone)]
pub(super) struct Plan {
    /// Never empty. Change goes to the first.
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
        let to = params.canonical(&request.to)?;
        let to_script = params.script_pubkey(&to)?;
        let tip_height = tip_height(client, holdings.tip).await?;
        Ok(Self { sources, to, to_script, amount: request.amount, holdings, tip_height })
    }

    pub(super) fn conflicts(&self, spends: &[OutPoint]) -> BTreeSet<Txid> {
        self.holdings.unsettled.conflicts(spends)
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

/// Takes contested coins only when the free ones can't pay. Never taking them would strand the
/// coins of a payment every node has forgotten.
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
            | UtxoError::Unconfirmed { .. }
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
) -> Result<UnsignedTx, UtxoError> {
    let quote = PreviewQuote {
        relay_floor: fee_context.relay_floor,
        fast: fee_context.level(FeeLevel::Fast),
        slow_market: fee_context.slow_market,
        evicted,
        left_out: built.selection.left_out,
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
    keys: &[KeyMaterial],
) -> Result<SignedTx, UtxoError> {
    let payload = payload_of(params, tx)?;
    if payload.intent().sources != tx.preview.from {
        return Err(UtxoError::payload("the sources differ from the preview's"));
    }
    let (raw, txid) = sign_tx(params, &payload, keys)?.into_parts();
    Ok(SignedTx { raw: RawTx::from_bytes(raw), txid: params.txid(txid) })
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
