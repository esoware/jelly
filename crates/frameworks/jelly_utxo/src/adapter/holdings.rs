use std::collections::HashSet;

use bitcoin::OutPoint;

use crate::adapter::UtxoAdapter;
use crate::adapter::state::ChainState;
use crate::adapter::watched::Watched;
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
    pub(super) fn unsettled(&self) -> Unsettled {
        self.unsettled_in(&self.state.read())
    }

    fn unsettled_in(&self, state: &ChainState) -> Unsettled {
        let mut unsettled = state.unsettled().clone();
        for sent in self.sent() {
            unsettled.extend([&sent.pending()]);
        }
        unsettled
    }

    /// Reads coins, sends, and tip under one lock, so a build never mixes those of two passes.
    ///
    /// Leaves out what an unconfirmed transaction pays while a conflicting one could still confirm.
    pub(super) fn holdings(&self, sources: &[Watched]) -> Holdings {
        let state = self.state.read();
        let unsettled = self.unsettled_in(&state);
        let tip = state.tip();
        let mut coins: Vec<Utxo> =
            sources.iter().flat_map(|source| state.coins(source.address_id)).cloned().collect();
        drop(state);

        let doomed = unsettled.with_descendants(unsettled.rivals());
        coins.retain(|coin| coin.is_confirmed() || !doomed.contains(&coin.outpoint().txid));
        let spent: HashSet<OutPoint> =
            unsettled.iter().flat_map(|tx| &tx.spends).copied().collect();
        let (contested, free) =
            coins.into_iter().partition(|coin| spent.contains(&coin.outpoint()));
        Holdings { free, contested, unsettled, tip }
    }
}
