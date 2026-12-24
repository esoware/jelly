use std::collections::BTreeSet;

use bitcoin::{OutPoint, Txid};

use crate::adapter::UtxoAdapter;
use crate::adapter::watched::Watched;
use crate::cursor::SyncCursor;
use crate::error::UtxoError;
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

/// What the sources hold that no build has claimed.
#[derive(Debug, Clone)]
pub(super) struct Holdings {
    pub(super) free: Vec<Utxo>,
    /// The last server lists these as unspent, but a transaction that could still confirm spends
    /// them. A payment may take one only if it says so.
    pub(super) contested: Vec<Utxo>,
    pub(super) unsettled: Unsettled,
    /// `None` when a source's coins come from its cursor, which has no tip.
    pub(super) tip: Option<u32>,
}

impl Holdings {
    /// Every transaction that can't confirm beside one that spends `spends`.
    pub(super) fn conflicts(&self, spends: &[OutPoint]) -> BTreeSet<Txid> {
        let spenders = spends.iter().flat_map(|outpoint| self.unsettled.spenders(*outpoint));
        self.unsettled.with_descendants(spenders.collect())
    }
}

impl UtxoAdapter {
    /// The transactions of every address no pass has read yet come from its cursor.
    pub(super) async fn unsettled(&self) -> Result<Unsettled, UtxoError> {
        Ok(self.holdings(&[]).await?.unsettled)
    }

    /// Reads coins, claims, and tip under one lock, so a build can't pair one pass's coins with
    /// another pass's height or with claims a later one released.
    ///
    /// What an unconfirmed transaction pays is left out once a conflicting one could confirm
    /// instead.
    pub(super) async fn holdings(&self, sources: &[Watched]) -> Result<Holdings, UtxoError> {
        let watched = self.watch_set();
        let unread: Vec<&Watched> = {
            let state = self.state.read();
            watched.iter().filter(|entry| !state.has_read(entry.address_id)).collect()
        };
        let stored = self.load_cursors(unread).await?;

        let state = self.state.read();
        let mut unsettled = state.unsettled().clone();
        unsettled.extend(stored.values().flat_map(SyncCursor::pending));
        let mut tip = state.tip();
        let mut coins = Vec::new();
        for source in sources {
            if let Some(known) = state.spendable(source.address_id, &self.claims) {
                coins.extend(known);
                continue;
            }
            tip = None;
            if let Some(cursor) = stored.get(&source.address_id) {
                coins.extend(self.claims.spendable(&cursor.restore(&source.script)));
            }
        }
        let mut doomed = unsettled.rivals();
        doomed.extend(self.claims.evicted());
        drop(state);

        let doomed = unsettled.with_descendants(doomed);
        coins.retain(|coin| coin.is_confirmed() || !doomed.contains(&coin.outpoint().txid));
        let (contested, free) = coins
            .into_iter()
            .partition(|coin| unsettled.spenders(coin.outpoint()).next().is_some());
        Ok(Holdings { free, contested, unsettled, tip })
    }
}
