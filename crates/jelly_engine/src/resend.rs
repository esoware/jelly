use std::collections::{BTreeMap, BTreeSet};

use jelly_core::{ChainError, ChainId, CoreError, TxDirection, TxId};

use crate::WalletEngine;
use crate::history::TxEntry;

impl WalletEngine {
    /// Offers a sent payment to servers again, as it was signed.
    ///
    /// Only for a user who asks, since they may have paid another way meanwhile. The payment stays
    /// pending whatever this returns. A refusal is one of this attempt alone.
    pub async fn resend_tx(&self, txid: &TxId) -> Result<(), CoreError> {
        let (session, _sending) = self.begin_send().await?;
        self.require_sent_tx(session.wallet_id(), txid).await?;
        let adapter = self.adapter(txid.chain())?;
        let refused = CoreError::Unsupported("this chain sends a pending payment again by itself");
        let resender = adapter.resender().ok_or(refused)?;
        // An earlier attempt may have gone through, so a lock can cut this one short.
        let resent = session.until_locked(resender.resend(txid)).await;
        self.wake_chain(txid.chain());
        match resent {
            Err(CoreError::Chain(ChainError::Unresolved(source))) => Err(CoreError::Chain(*source)),
            resent => resent,
        }
    }

    /// Marks the payments among `entries` that no server shows.
    pub(crate) fn mark_unseen(&self, entries: &mut [TxEntry]) {
        let is_waiting =
            |entry: &TxEntry| entry.height.is_none() && entry.direction != TxDirection::Incoming;
        let chains: BTreeSet<ChainId> =
            entries.iter().filter(|entry| is_waiting(entry)).map(|it| it.asset.chain()).collect();
        let adapters = chains.into_iter().filter_map(|chain| self.adapter(chain).ok());
        let unseen: BTreeMap<TxId, bool> = adapters
            .filter_map(|adapter| Some(adapter.resender()?.unseen()))
            .flatten()
            .map(|unseen| (unseen.txid, unseen.can_resend))
            .collect();
        for entry in entries.iter_mut().filter(|entry| is_waiting(entry)) {
            let can_resend = unseen.get(&TxId::new(entry.asset.chain(), entry.txid.clone()));
            entry.is_unseen = can_resend.is_some();
            entry.can_resend = can_resend == Some(&true);
        }
    }
}
