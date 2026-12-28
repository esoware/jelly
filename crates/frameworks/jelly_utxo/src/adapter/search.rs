use std::collections::BTreeSet;

use async_trait::async_trait;
use bitcoin::{ScriptBuf, Txid};
use jelly_core::{Address, AddressSearch, ChainError};
use jelly_electrum::HistoryEntry;

use crate::adapter::UtxoAdapter;
use crate::error::UtxoError;
use crate::pass::Fetched;

const TARGET: &str = "jelly::utxo::search";

/// How many servers in turn can list what nothing backs.
const MAX_DISPROVEN: usize = 3;

/// The oldest transaction of an address pays it. Bitcoin Cash sorts a block by txid, though, so
/// what spends a coin in the block that made it can come first.
const PAYERS_READ: usize = 5;

struct Candidate {
    index: usize,
    history: Vec<HistoryEntry>,
}

impl UtxoAdapter {
    /// Hands out the indexes of those that were paid.
    ///
    /// Only a transaction that pays an address shows its use, and a mined one takes the proof of
    /// its block. Otherwise one server could fill the wallet with addresses.
    async fn find_paid(
        &self,
        scripts: &[ScriptBuf],
        found: &(dyn Fn(usize) + Send + Sync),
    ) -> Result<(), UtxoError> {
        let mut open: Vec<usize> = (0..scripts.len()).collect();
        for _ in 0..MAX_DISPROVEN {
            let asked: Vec<ScriptBuf> = open.iter().map(|&index| scripts[index].clone()).collect();
            let listed = self.client.histories(&asked, self.horizon(None)).await?;
            let mut candidates = Vec::new();
            for (index, history) in open.into_iter().zip(listed.histories) {
                match history {
                    // Too long for each server that was asked.
                    None => found(index),
                    Some(history) if !history.is_empty() => {
                        candidates.push(Candidate { index, history });
                    }
                    Some(_) => {}
                }
            }
            let mut fetched = Fetched::default();
            let mut waiting = Vec::new();
            for depth in 0..PAYERS_READ {
                self.read_payers(&candidates, depth, &mut fetched).await?;
                candidates.retain(|candidate| {
                    let Some(entry) = candidate.history.get(depth) else { return true };
                    let script = scripts[candidate.index].as_script();
                    if !fetched.pays(&self.params, &entry.txid, script) {
                        return true;
                    }
                    match entry.height {
                        None => waiting.push((candidate.index, entry.txid)),
                        Some(height) if fetched.is_proven(&self.params, &(entry.txid, height)) => {
                            found(candidate.index);
                        }
                        Some(_) => return true,
                    }
                    false
                });
            }
            let txids: BTreeSet<Txid> = waiting.iter().map(|&(_, txid)| txid).collect();
            let known = self.client.known_elsewhere(&txids, &listed.server).await;
            for (index, txid) in waiting {
                if known.contains(&txid) {
                    found(index);
                }
            }
            if candidates.is_empty() {
                return Ok(());
            }
            tracing::warn!(
                target: TARGET,
                chain = self.params.chain.as_str(),
                "a server listed transactions for an address that nothing shows it was paid by"
            );
            self.client.demote(&listed.server);
            open = candidates.into_iter().map(|candidate| candidate.index).collect();
        }
        Ok(())
    }

    async fn read_payers(
        &self,
        candidates: &[Candidate],
        depth: usize,
        fetched: &mut Fetched,
    ) -> Result<(), UtxoError> {
        let entries = || candidates.iter().filter_map(|candidate| candidate.history.get(depth));
        let txids: BTreeSet<Txid> = entries().map(|entry| entry.txid).collect();
        if txids.is_empty() {
            return Ok(());
        }
        self.client.fetch_txs(&Vec::from_iter(txids), fetched).await?;
        let mined: BTreeSet<(Txid, u32)> =
            entries().filter_map(|entry| Some((entry.txid, entry.height?))).collect();
        if mined.is_empty() {
            return Ok(());
        }
        self.client.fetch_blocks(&Vec::from_iter(mined), fetched).await
    }
}

#[async_trait]
impl AddressSearch for UtxoAdapter {
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        let searching = async {
            let scripts = addresses
                .iter()
                .map(|address| self.params.script_pubkey(address.value()))
                .collect::<Result<Vec<_>, _>>()?;
            self.find_paid(&scripts, &|index| found(addresses[index].clone())).await
        };
        searching.await.map_err(|error: UtxoError| error.into_chain_error(self.params.chain))
    }
}
