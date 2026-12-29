use std::collections::HashSet;

use bitcoin::OutPoint;

use crate::adapter::UtxoAdapter;
use crate::adapter::state::ChainState;
use crate::adapter::watched::Watched;
use crate::cursor::CursorPending;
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
    /// What passes have seen and what the wallet sent since.
    fn with_sent(&self, state: &ChainState) -> Unsettled {
        let sent: Vec<CursorPending> = self.sent().map(|sent| sent.pending()).collect();
        let mut unsettled = state.unsettled().clone();
        unsettled.extend(&sent);
        unsettled
    }

    pub(super) fn unsettled(&self) -> Unsettled {
        self.with_sent(&self.state.read())
    }

    /// Reads coins, claims, and tip under one lock, so a build never mixes those of two passes.
    ///
    /// Leaves out what an unconfirmed transaction pays while a conflicting one could still confirm.
    pub(super) fn holdings(&self, sources: &[Watched]) -> Holdings {
        let state = self.state.read();
        let unsettled = self.with_sent(&state);
        let tip = state.tip();
        let mut coins: Vec<Utxo> = sources
            .iter()
            .flat_map(|source| state.spendable(source.address_id, &self.claims))
            .collect();
        let mut doomed = unsettled.rivals();
        doomed.extend(self.claims.evicted());
        drop(state);

        let doomed = unsettled.with_descendants(doomed);
        coins.retain(|coin| coin.is_confirmed() || !doomed.contains(&coin.outpoint().txid));
        let spent: HashSet<OutPoint> =
            unsettled.iter().flat_map(|tx| &tx.spends).copied().collect();
        let (contested, free) =
            coins.into_iter().partition(|coin| spent.contains(&coin.outpoint()));
        Holdings { free, contested, unsettled, tip }
    }
}
