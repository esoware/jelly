use bitcoin::Script;
use jelly_core::WatchedAddress;

use crate::build::Source;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::UtxoParams;
use crate::script::SpendableScript;
use crate::verify::{Commitment, is_signed};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Watched {
    pub(super) address_id: i64,
    pub(super) address: String,
    pub(super) script: SpendableScript,
}

/// Rejects the whole set on one bad address, since skipping it could report a false
/// zero balance.
pub(super) fn resolve(
    params: &UtxoParams,
    addresses: &[WatchedAddress],
) -> Result<Vec<Watched>, UtxoError> {
    let mut watched = Vec::with_capacity(addresses.len());
    for entry in addresses {
        params.check_chain(entry.chain())?;
        let address = params.canonical(entry.address.value())?;
        let script = params.spendable_script(&address)?;
        watched.push(Watched { address_id: entry.id, address, script });
    }
    Ok(watched)
}

pub(super) fn sources_of(watched: &[Watched]) -> Vec<Source<'_>> {
    watched.iter().map(|entry| Source { address: &entry.address, script: &entry.script }).collect()
}

/// A server can make up a transaction that spends the wallet's coins, and the txid of a real one
/// doesn't cover its witness.
pub(super) fn check_signed(
    watched: &[Watched],
    original: &Original,
    commitment: Commitment,
) -> Result<(), UtxoError> {
    let own_scripts: Vec<&Script> =
        watched.iter().map(|entry| entry.script.script_pubkey()).collect();
    if is_signed(original.tx(), original.prevouts(), &own_scripts, commitment) {
        Ok(())
    } else {
        Err(UtxoError::UnsignedOriginal { txid: original.txid() })
    }
}

pub(super) fn spenders(
    watched: &[Watched],
    original: &Original,
) -> Result<Vec<Watched>, UtxoError> {
    let mut spenders: Vec<Watched> = Vec::new();
    for coin in original.inputs() {
        if let Some(entry) =
            watched.iter().find(|entry| entry.script.script_pubkey() == coin.script_pubkey())
            && !spenders.contains(entry)
        {
            spenders.push(entry.clone());
        }
    }
    if spenders.is_empty() {
        return Err(UtxoError::NotOurs { txid: original.txid() });
    }
    Ok(spenders)
}

/// What a send of the wallet paid somebody else.
pub(super) fn first_unwatched(watched: &[Watched], original: &Original) -> Option<usize> {
    original.tx().output.iter().position(|txout| {
        !watched.iter().any(|entry| entry.script.script_pubkey() == txout.script_pubkey.as_script())
    })
}

pub(super) fn sources_led_by(first: Option<&Watched>, spenders: Vec<Watched>) -> Vec<Watched> {
    let mut sources: Vec<Watched> = first.into_iter().cloned().collect();
    for spender in spenders {
        if !sources.contains(&spender) {
            sources.push(spender);
        }
    }
    sources
}
