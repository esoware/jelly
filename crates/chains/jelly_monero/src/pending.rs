use std::fmt;

use jelly_core::{Amount, TxDetection, TxDirection, TxId, TxOutcome, TxRecord, WalletEvent};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::broadcast::BroadcastReply;
use crate::error::MoneroError;
use crate::node::broadcast_through_ring;
use crate::params::ASSET;
use crate::sign::parse_signed;
use crate::state::ScanState;
use crate::subaddress::Subaddress;
use crate::sync::Pass;

const TARGET: &str = "jelly::monero::pending";

/// Its inputs stay reserved until a key image lands on chain. Otherwise a rebuild could
/// spend different outputs and land alongside it, paying twice.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub(crate) struct InFlight {
    pub txid: [u8; 32],
    pub key_images: Vec<[u8; 32]>,
    pub raw: Vec<u8>,
    pub sent_at_height: u64,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// The scan has already reported it with its real height and fee.
    Landed {
        height: u64,
    },
    Displaced,
}

impl InFlight {
    fn settled(&self, state: &ScanState) -> Option<Settled> {
        let mut landed = None;
        for image in &self.key_images {
            let Some(spend) = state.spend_of(image) else { continue };
            if spend.txid == self.txid {
                landed = Some(landed.map_or(spend.height, |height: u64| height.min(spend.height)));
            } else {
                return Some(Settled::Displaced);
            }
        }
        landed.map(|height| Settled::Landed { height })
    }

    /// Monero transactions never expire, so only a budget can turn a run of "not held"
    /// answers into giving up.
    const fn is_out_of_budget(&self, tip_height: u64, budget_blocks: u64) -> bool {
        self.age_at(tip_height) >= budget_blocks
    }

    const fn age_at(&self, tip_height: u64) -> u64 {
        tip_height.saturating_sub(self.sent_at_height)
    }

    /// A node that is behind says it doesn't hold a transaction in a block it hasn't
    /// read, so the scan has to have passed every block the send could be in.
    const fn is_dead(&self, state: &ScanState, budget_blocks: u64) -> bool {
        let tip = state.tip_height();
        self.is_out_of_budget(tip, budget_blocks)
            && state.has_scanned(self.sent_at_height.saturating_add(1), tip)
    }
}

/// Kept only to replay its record until a committed scan covers it.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub(crate) struct TerminalSend {
    pub txid: [u8; 32],
    pub subaddress: Subaddress,
    pub amount_piconero: u64,
    pub recipient: String,
    pub checkpoint: u64,
    pub is_failed: bool,
}

impl fmt::Debug for TerminalSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalSend")
            .field("txid", &hex::encode(self.txid))
            .field("checkpoint", &self.checkpoint)
            .field("is_failed", &self.is_failed)
            .finish_non_exhaustive()
    }
}

impl TerminalSend {
    fn failed_record(&self, address_id: i64, seen_at: Option<i64>) -> TxRecord {
        let mut builder = TxRecord::builder(
            ASSET,
            address_id,
            TxId::new(ASSET.chain(), hex::encode(self.txid)),
            TxDirection::Outgoing,
            Amount::from(self.amount_piconero),
        )
        .fee(Amount::ZERO)
        .counterparty(self.recipient.clone())
        .outcome(TxOutcome::Failed)
        .detection(TxDetection::Full);
        if let Some(seen_at) = seen_at {
            builder = builder.seen_at(seen_at);
        }
        builder.build()
    }
}

/// The terminal sends must be durable before `settled_through` moves past them.
pub(crate) async fn follow_up(pass: &Pass<'_>, has_acknowledged: bool) -> Result<(), MoneroError> {
    let waiting_sends: Vec<InFlight> = pass.state.lock().sends().to_follow_up().cloned().collect();
    for send in waiting_sends {
        // A guard in the match scrutinee would live through the arms, which lock the
        // state again.
        let verdict = send.settled(&pass.state.lock());
        match verdict {
            Some(Settled::Landed { height }) => {
                pass.state.lock().retire_landed(&send.txid)?;
                tracing::info!(target: TARGET, height, "a monero send landed");
                continue;
            }
            Some(Settled::Displaced) => {
                pass.state.lock().retire_failed(&send.txid)?;
                continue;
            }
            None => {}
        }

        let ring = Some(send.endpoint.as_str());
        let asked = match pass.node.is_known(ring, send.txid).await {
            Ok(is_known) => Ok((is_known, ring)),
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "the ring node did not answer for a monero send, so another node is asked"
                );
                pass.node.is_known(None, send.txid).await.map(|is_known| (is_known, None))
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
        let should_resend = {
            let mut state = pass.state.lock();
            if send.is_dead(&state, pass.config.abandon_after_blocks) {
                state.retire_failed(&send.txid)?;
                continue;
            }
            let tip = state.tip_height();
            send.age_at(tip) <= pass.config.resend_blocks()
                && state.sends_mut().claim_resend(send.txid, tip)
        };
        if should_resend {
            resend(pass, &send, via).await;
        }
    }
    let terminal = {
        let mut state = pass.state.lock();
        state.mark_landed_terminal_sends();
        state.sends().terminal().to_vec()
    };
    let has_pruned = pass.state.lock().prune_rings();
    if has_acknowledged || has_pruned || !terminal.is_empty() {
        pass.blobs.write_sends(pass.state).await?;
    }
    for send in &terminal {
        if send.is_failed {
            report_failed(pass, send).await;
        }
    }
    let mut state = pass.state.lock();
    for send in &terminal {
        state.settle_through(send.checkpoint);
    }
    Ok(())
}

/// Resending the identical bytes is safe because the network deduplicates by txid.
///
/// A refusal settles nothing, because it proves nothing about an earlier attempt. If a
/// conflicting transaction caused it, the scan sees that one once it's mined.
async fn resend(pass: &Pass<'_>, send: &InFlight, via: Option<&str>) {
    let Ok(transaction) = parse_signed(&send.raw) else {
        tracing::warn!(
            target: TARGET,
            "a stored monero transaction does not decode, so it cannot be resent"
        );
        return;
    };
    let reply = match via {
        Some(endpoint) => broadcast_through_ring(pass.node.as_ref(), endpoint, &transaction)
            .await
            .map(|delivery| delivery.reply),
        None => pass.node.broadcast(None, &transaction).await,
    };
    match reply {
        Ok(BroadcastReply::Accepted) => {}
        Ok(BroadcastReply::Refused(rejection)) => tracing::debug!(
            target: TARGET,
            detail = %rejection.detail,
            "a monero resend was refused"
        ),
        Err(error) => tracing::debug!(
            target: TARGET,
            %error,
            "a monero resend did not reach a node"
        ),
    }
}

async fn report_failed(pass: &Pass<'_>, send: &TerminalSend) {
    let Some(address_id) = pass.watched.attribute(send.subaddress) else { return };
    let seen_at = match pass.clock.now_secs() {
        Ok(secs) => Some(secs),
        Err(error) => {
            tracing::warn!(
                target: TARGET,
                %error,
                "the system clock is unreadable, so this record is left for the store to time"
            );
            None
        }
    };
    pass.events.emit(WalletEvent::TxDetected(send.failed_record(address_id, seen_at))).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::PUBLIC_SPEND;

    fn send(images: Vec<[u8; 32]>) -> InFlight {
        InFlight {
            txid: [0xaa; 32],
            key_images: images,
            raw: Vec::new(),
            sent_at_height: 1_000,
            amount_piconero: 500,
            recipient: "4AAA".to_owned(),
            subaddress: Subaddress::PRIMARY,
            endpoint: "https://user:secret@node.invalid:18081".to_owned(),
        }
    }

    fn terminal() -> TerminalSend {
        TerminalSend {
            txid: [0xaa; 32],
            subaddress: Subaddress::PRIMARY,
            amount_piconero: 500,
            recipient: "4AAA".to_owned(),
            checkpoint: 1,
            is_failed: true,
        }
    }

    #[test]
    fn a_terminal_send_debug_line_carries_no_recipient_and_zeroizing_clears_it() {
        let mut terminal = terminal();
        assert!(!format!("{terminal:?}").contains("4AAA"));
        terminal.zeroize();
        assert!(terminal.recipient.is_empty());
        assert_eq!(terminal.txid, [0; 32]);
        assert_eq!(terminal.amount_piconero, 0);
        assert_eq!(terminal.checkpoint, 0);
    }

    #[test]
    fn a_debug_line_names_the_txid_and_carries_no_key_image_or_signed_byte() {
        let key_image = [0x5eu8; 32];
        let mut send = send(vec![key_image]);
        send.raw = vec![0xab; 64];
        let rendered = format!("{send:?}");
        assert!(rendered.contains(&hex::encode([0xaa; 32])), "{rendered}");
        assert!(!rendered.contains(&hex::encode(key_image)), "{rendered}");
        assert!(!rendered.contains("94, 94"), "{rendered}");
        assert!(!rendered.contains("171, 171"), "{rendered}");
        assert!(!rendered.contains("secret"), "{rendered}");
    }

    #[test]
    fn a_budget_is_measured_from_the_height_it_was_sent_at() {
        let send = send(vec![[1; 32]]);
        assert!(!send.is_out_of_budget(1_000, 720));
        assert!(!send.is_out_of_budget(1_719, 720));
        assert!(send.is_out_of_budget(1_720, 720));
    }

    #[test]
    fn a_send_with_nothing_observed_is_not_settled() {
        let state = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        assert_eq!(send(vec![[1; 32]]).settled(&state), None);
    }

    #[test]
    fn a_failed_record_charges_no_fee_and_names_the_recipient() {
        let record = terminal().failed_record(42, Some(1_700_000_500));
        assert_eq!(record.outcome, TxOutcome::Failed);
        assert_eq!(record.fee, Some(Amount::ZERO));
        assert_eq!(record.address_id, 42);
        assert_eq!(record.counterparty.as_deref(), Some("4AAA"));
        assert_eq!(record.txid.value(), hex::encode([0xaa; 32]));
        assert_eq!(record.timestamp, Some(1_700_000_500));
    }

    #[test]
    fn a_failed_record_with_no_clock_reading_carries_no_timestamp() {
        let record = terminal().failed_record(42, None);
        assert_eq!(record.timestamp, None);
        assert_eq!(record.fee, Some(Amount::ZERO));
        assert_eq!(record.outcome, TxOutcome::Failed);
    }
}
