use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{ChainError, HeldSend, Resender, SignedTx, TxDirection, TxId, UnseenTx};

use crate::adapter::UtxoAdapter;
use crate::error::UtxoError;
use crate::sent::SentTx;

/// Far longer than a payment takes to reach every server, so an ordinary one is never called lost.
const UNSEEN_AFTER: Duration = Duration::from_mins(10);

/// `None` without a copy of it, and once the wallet sent another payment with one of its coins,
/// since sending the first one again could undo a cancel.
fn resendable<'a>(sends: &'a [HeldSend<SentTx>], txid: &TxId) -> Option<&'a SignedTx> {
    let sent = sends.iter().filter(|held| held.is_sent());
    let mut from_it =
        sent.skip_while(|held| held.signed().is_none_or(|signed| signed.txid != *txid));
    let found = from_it.next()?;
    let spends = found.payment.spends();
    let mut later = from_it.flat_map(|later| later.payment.spends());
    if later.any(|spent| spends.contains(&spent)) { None } else { found.signed() }
}

#[async_trait]
impl Resender for UtxoAdapter {
    fn unseen(&self) -> Vec<UnseenTx> {
        let tip_height = self.state.read().tip().unwrap_or(0);
        let interval = Duration::from_secs(self.params.block_interval_seconds.into());
        let sends = self.sends.all();
        self.unsettled()
            .iter()
            .filter(|tx| tx.direction != TxDirection::Incoming)
            .filter(|tx| interval * tx.blocks_unlisted(tip_height) >= UNSEEN_AFTER)
            .map(|tx| {
                let txid = self.params.txid(tx.txid);
                UnseenTx { can_resend: resendable(&sends, &txid).is_some(), txid }
            })
            .collect()
    }

    async fn resend(&self, txid: &TxId) -> Result<(), ChainError> {
        let sends = self.sends.all();
        let tx = resendable(&sends, txid).ok_or_else(|| {
            UtxoError::CannotResend { txid: txid.clone() }.into_chain_error(self.params.chain)
        })?;
        self.sends.submit(tx, async |sent| self.deliver(&sent.tx).await).await.map(|_| ())
    }
}
