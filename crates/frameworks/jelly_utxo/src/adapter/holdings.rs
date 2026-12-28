use std::collections::HashSet;

use bitcoin::OutPoint;

use crate::adapter::UtxoAdapter;
use crate::adapter::watched::Watched;
use crate::cursor::SyncCursor;
use crate::error::UtxoError;
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

#[derive(Debug, Clone)]
pub(super) struct Holdings {
    pub(super) free: Vec<Utxo>,
    /// Listed as unspent, but spent by a transaction that could still confirm. A payment that takes
    /// one has to say so.
    pub(super) contested: Vec<Utxo>,
    pub(super) unsettled: Unsettled,
    pub(super) tip: Option<u32>,
}

impl UtxoAdapter {
    pub(super) async fn unsettled(&self) -> Result<Unsettled, UtxoError> {
        Ok(self.holdings(&[]).await?.unsettled)
    }

    /// Reads coins, claims, and tip under one lock, so a build never mixes those of two passes.
    ///
    /// Leaves out what an unconfirmed transaction pays while a conflicting one could still confirm.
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
        let revocable = unsettled.with_descendants(unsettled.strangers());
        let coins = coins.into_iter().map(|coin| {
            let can_vanish = !coin.is_confirmed() && revocable.contains(&coin.outpoint().txid);
            if can_vanish { coin.distrusted() } else { coin }
        });
        let spent: HashSet<OutPoint> =
            unsettled.iter().flat_map(|tx| &tx.spends).copied().collect();
        let (contested, free) = coins.partition(|coin| spent.contains(&coin.outpoint()));
        Ok(Holdings { free, contested, unsettled, tip })
    }
}
