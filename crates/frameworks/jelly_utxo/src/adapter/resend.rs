use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::{OutPoint, Txid};
use jelly_core::{ChainError, Deadline, HeldSend, Resender, SignedTx, TxDirection, TxId, UnseenTx};

use crate::adapter::UtxoAdapter;
use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::unsettled::Unsettled;

/// Far longer than a payment takes to reach every server, so an ordinary one is never called lost.
const UNSEEN_AFTER: Duration = Duration::from_mins(10);

impl UtxoAdapter {
    pub(super) fn unseen_at(&self) -> Deadline {
        self.clock.deadline_in(UNSEEN_AFTER)
    }

    /// The blocks count too, since only they outlast a restart.
    fn is_unseen(&self, tx: &CursorPending) -> bool {
        let Some(unlisted) = tx.unlisted.filter(|_| tx.direction != TxDirection::Incoming) else {
            return false;
        };
        let interval = Duration::from_secs(self.params.block_interval_seconds.into());
        interval.saturating_mul(unlisted.blocks) >= UNSEEN_AFTER
            || self.state.read().is_unseen(&tx.txid, self.clock.as_ref())
    }

    /// Of what `spends` builds on, the oldest payment that no server shows. None takes anything that
    /// spends its outputs before it has that one.
    pub(super) fn unseen_parent(&self, unsettled: &Unsettled, spends: &[OutPoint]) -> Option<Txid> {
        let unseen = |spends: &[OutPoint]| {
            let ancestors = unsettled.ancestors(spends).into_iter();
            ancestors.filter(|tx| self.is_unseen(tx)).collect::<Vec<_>>()
        };
        unseen(spends).into_iter().find(|tx| unseen(&tx.spends).is_empty()).map(|tx| tx.txid)
    }

    /// The newest payment that the wallet sent with a coin of `txid`, after that.
    fn successor(&self, txid: Txid) -> Option<Txid> {
        let mut sent = self.sent().skip_while(|sent| sent.txid() != txid);
        let spends = BTreeSet::from_iter(sent.next()?.pending().spends);
        sent.filter(|later| later.pending().spends.iter().any(|spent| spends.contains(spent)))
            .last()
            .map(|later| later.txid())
    }

    fn own_copy(&self, txid: &TxId) -> Result<SignedTx, UtxoError> {
        self.ensure_readable()?;
        let parsed = txid.value().parse::<Txid>().map_err(|_| UtxoError::NotATxid)?;
        if self.state.read().confirmations(&parsed) > 0 {
            return Err(UtxoError::AlreadyConfirmed { txid: parsed });
        }
        let held = self.sends.find(txid).filter(HeldSend::is_sent);
        let sent = held.ok_or(UtxoError::NoCopy { txid: parsed })?.payment;
        if let Some(later) = self.successor(parsed) {
            return Err(UtxoError::Superseded { txid: parsed, later });
        }
        if let Some(parent) = self.unseen_parent(&self.unsettled(), &sent.pending().spends) {
            return Err(UtxoError::UnseenParent { parent });
        }
        Ok(sent.signed())
    }
}

#[async_trait]
impl Resender for UtxoAdapter {
    fn unseen(&self) -> Vec<UnseenTx> {
        let sent: BTreeSet<Txid> = self.sent().map(|sent| sent.txid()).collect();
        let unsettled = self.unsettled();
        let unseen = unsettled.iter().filter(|tx| self.is_unseen(tx));
        unseen
            .map(|tx| UnseenTx {
                txid: self.params.txid(tx.txid),
                can_resend: sent.contains(&tx.txid) && self.successor(tx.txid).is_none(),
            })
            .collect()
    }

    async fn resend(&self, txid: &TxId) -> Result<(), ChainError> {
        let signed =
            self.own_copy(txid).map_err(|error| error.into_chain_error(self.params.chain))?;
        self.sends.submit(&signed, async |sent| self.deliver(&sent.decoded.tx).await).await
    }
}
