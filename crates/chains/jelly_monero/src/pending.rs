use std::fmt;

use jelly_core::{Amount, TxDirection, TxId, TxOutcome, TxRecord, WalletEvent};
use jelly_net::NetError;
use monero_wallet::transaction::{Pruned, Transaction};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::broadcast::BroadcastReply;
use crate::error::MoneroError;
use crate::node::{NodeChoice, broadcast_through_ring};
use crate::params::{ASSET, REORG_WINDOW};
use crate::record::pruned_fee_of;
use crate::sign::parse_signed;
use crate::state::{ScanState, Spend};
use crate::subaddress::Subaddress;
use crate::sync::{Pass, TRUSTED_REORG_BLOCKS};

const TARGET: &str = "jelly::monero::pending";

/// An hour in which only the ring node learns that the wallet cares about a send. A ring node can
/// keep one to itself and claim it for as long as it's asked, so after that others are.
const SECOND_OPINION_BLOCKS: u64 = 30;

/// Its inputs stay reserved until a key image lands on chain or no node can still hold it.
/// Otherwise a rebuild could spend different outputs and land alongside it, paying twice.
///
/// It's kept until its block is too deep for a reorganization to remove.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub(crate) struct InFlight {
    pub txid: [u8; 32],
    pub key_images: Vec<[u8; 32]>,
    pub raw: Vec<u8>,
    pub sent_at_height: u64,
    /// From the preview. A Monero transaction hides its amounts, so a send that never
    /// lands is reported with this.
    pub amount_piconero: u64,
    pub recipient: String,
    pub subaddress: Subaddress,
    /// The ring node's URL, which can carry credentials.
    pub endpoint: String,
}

impl fmt::Debug for InFlight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InFlight")
            .field("txid", &hex::encode(self.txid))
            .field("key_images", &self.key_images.len())
            .field("raw_bytes", &self.raw.len())
            .field("sent_at_height", &self.sent_at_height)
            .finish_non_exhaustive()
    }
}

impl InFlight {
    /// The spend of one of its coins in a block, another transaction's if there is one.
    fn settled(&self, state: &ScanState) -> Option<Spend> {
        let spends = self.key_images.iter().filter_map(|image| state.spend_of(image));
        spends.max_by_key(|spend| spend.txid != self.txid)
    }

    const fn age_at(&self, tip_height: u64) -> u64 {
        tip_height.saturating_sub(self.sent_at_height)
    }

    /// Monero transactions never expire, so only a budget can turn a run of "not held"
    /// answers into giving up.
    ///
    /// A node that is behind denies a send mined past its tip, so the scan must have passed
    /// every block it could be in.
    ///
    /// A pool holds what a reorganization returned to it for longer than what was sent to it.
    fn is_dead(&self, state: &ScanState, budget_blocks: u64) -> bool {
        let tip = state.tip_height();
        self.age_at(tip) >= budget_blocks
            && state.has_scanned(self.sent_at_height.saturating_add(1), tip)
            && !state.has_orphaned_spend(&self.txid)
    }

    /// The payment and its fee.
    pub(crate) fn cost_piconero(&self) -> u64 {
        let fee = Transaction::<Pruned>::read(&mut self.raw.as_slice())
            .map_or(0, |transaction| pruned_fee_of(&transaction));
        self.amount_piconero.saturating_add(fee)
    }

    /// The engine may never have got to store the row of its submission.
    fn record(&self, pass: &Pass<'_>) -> Option<TxRecord> {
        let address_id = pass.watched.attribute(self.subaddress)?;
        let Subaddress { major, minor } = self.subaddress;
        let is_self = pass.account.address(major, minor) == self.recipient;
        let record = TxRecord::builder(
            ASSET,
            address_id,
            TxId::new(ASSET.chain(), hex::encode(self.txid)),
            if is_self { TxDirection::SelfTransfer } else { TxDirection::Outgoing },
            Amount::from(self.amount_piconero),
        )
        .counterparty(self.recipient.clone())
        .outcome(TxOutcome::Unknown)
        .build();
        Some(record)
    }
}

pub(crate) async fn follow_up(pass: &Pass<'_>) -> Result<(), MoneroError> {
    let (mut ended, mut failed) = (Vec::new(), Vec::new());
    let waiting_sends: Vec<InFlight> = pass.state.lock().sends().to_follow_up().cloned().collect();
    for mut send in waiting_sends {
        let (tip, settled) = {
            let state = pass.state.lock();
            (state.tip_height(), send.settled(&state))
        };
        if let Some(Spend { txid, height, .. }) = settled {
            let depth = tip.saturating_sub(height);
            if txid == send.txid {
                if depth >= REORG_WINDOW {
                    tracing::info!(target: TARGET, height, "a monero send landed");
                    ended.push(send);
                }
            } else if depth >= TRUSTED_REORG_BLOCKS {
                // One node can make the blocks up, and a payment made again would land beside this
                // one. A user may run just one node.
                let other = NodeChoice::AnyBut(&send.endpoint);
                if let Ok(true) | Err(MoneroError::Net(NetError::NoEndpoints { .. })) =
                    pass.node.is_known(other, txid).await
                {
                    failed.push(send);
                }
            }
            continue;
        }
        if let Some(record) = send.record(pass) {
            pass.events.emit(WalletEvent::TxDetected(record)).await;
        }

        let choice = if send.age_at(tip) < SECOND_OPINION_BLOCKS {
            NodeChoice::Only(&send.endpoint)
        } else {
            NodeChoice::AnyBut(&send.endpoint)
        };
        let asked = match pass.node.is_known(choice, send.txid).await {
            Ok(is_known) => Ok((is_known, choice)),
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "a node did not answer for a monero send, so another one is asked"
                );
                let is_known = pass.node.is_known(NodeChoice::Any, send.txid).await;
                is_known.map(|is_known| (is_known, NodeChoice::Any))
            }
        };
        let (is_known, via) = match asked {
            Ok(asked) => asked,
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "no node could say whether a monero send is still in flight"
                );
                continue;
            }
        };
        if is_known {
            continue;
        }
        if send.is_dead(&pass.state.lock(), pass.config.abandon_after_blocks) {
            let ring = NodeChoice::Only(&send.endpoint);
            if !matches!(pass.node.is_known(ring, send.txid).await, Ok(false)) {
                // The ring node may have kept it to itself. Another one that takes it now can hold
                // it for three more days.
                send.sent_at_height = tip;
                pass.state.lock().sends_mut().track(send.clone());
                pass.blobs.write_sends(pass.state).await?;
                if !resend(pass, &send, NodeChoice::AnyBut(&send.endpoint)).await {
                    continue;
                }
            }
            failed.push(send);
        } else if send.age_at(tip) <= pass.config.resend_blocks()
            && pass.state.lock().sends_mut().claim_resend(send.txid, tip)
        {
            resend(pass, &send, via).await;
        }
    }
    for send in &failed {
        if let Some(mut record) = send.record(pass) {
            record.outcome = TxOutcome::Failed;
            record.fee = Some(Amount::ZERO);
            record.timestamp = pass.clock.now_secs().ok();
            pass.events.emit(WalletEvent::TxDetected(record)).await;
        }
        pass.state.lock().release_orphaned_spends_of(&send.txid);
    }
    if !failed.is_empty() {
        // If the app stops after the sends forget them, an older scan holds their coins for a week.
        pass.blobs.write_scan(pass.state).await?;
    }
    ended.append(&mut failed);
    let has_pruned = pass.state.lock().prune_rings();
    if has_pruned || !ended.is_empty() {
        let writer = pass.blobs.sends_writer().await;
        writer.change(pass.state, |sends| sends.settle(&ended)).await?;
    }
    Ok(())
}

/// Resending the identical bytes is safe because the network deduplicates by txid.
///
/// Returns whether the node refused it. That alone settles nothing, because another one may hold
/// the bytes from an earlier attempt.
async fn resend(pass: &Pass<'_>, send: &InFlight, via: NodeChoice<'_>) -> bool {
    let Ok(transaction) = parse_signed(&send.raw) else {
        tracing::warn!(
            target: TARGET,
            "a stored monero transaction does not decode, so it cannot be resent"
        );
        return false;
    };
    let reply = match via {
        NodeChoice::Only(ring) => broadcast_through_ring(pass.node.as_ref(), ring, &transaction)
            .await
            .map(|delivery| delivery.reply),
        NodeChoice::Any | NodeChoice::AnyBut(_) => pass.node.broadcast(via, &transaction).await,
    };
    match reply {
        Ok(BroadcastReply::Accepted) => false,
        Ok(BroadcastReply::Refused(rejection)) => {
            tracing::debug!(
                target: TARGET,
                detail = %rejection.detail,
                "a monero resend was refused"
            );
            true
        }
        Err(error) => {
            tracing::debug!(target: TARGET, %error, "a monero resend did not reach a node");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{PUBLIC_SPEND, in_flight};
    use crate::subaddress::Lookahead;

    #[test]
    fn a_debug_line_names_the_txid_and_carries_no_key_image_or_signed_byte() {
        let key_image = [0x5eu8; 32];
        let mut send = in_flight([0xaa; 32], vec![key_image]);
        send.raw = vec![0xab; 64];
        let rendered = format!("{send:?}");
        assert!(rendered.contains(&hex::encode([0xaa; 32])), "{rendered}");
        assert!(!rendered.contains(&hex::encode(key_image)), "{rendered}");
        assert!(!rendered.contains("94, 94"), "{rendered}");
        assert!(!rendered.contains("171, 171"), "{rendered}");
        assert!(!rendered.contains("secret"), "{rendered}");
    }

    #[test]
    fn an_age_is_measured_from_the_height_it_was_sent_at() {
        let send = in_flight([0xaa; 32], vec![[1; 32]]);
        assert_eq!(send.age_at(999), 0);
        assert_eq!(send.age_at(1_000), 0);
        assert_eq!(send.age_at(1_720), 720);
    }

    #[test]
    fn a_send_with_nothing_observed_is_not_settled() {
        let state = ScanState::new(PUBLIC_SPEND, 0, Lookahead::new(1, 1));
        assert_eq!(in_flight([0xaa; 32], vec![[1; 32]]).settled(&state), None);
    }
}
