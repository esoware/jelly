use std::collections::BTreeMap;
use std::fmt;

use jelly_core::{Amount, TxDirection, TxId, TxOutcome, TxRecord, TxSource, WalletEvent};
use monero_wallet::transaction::{Pruned, Transaction};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::broadcast::BroadcastReply;
use crate::error::MoneroError;
use crate::node::{Answered, NodeChoice, broadcast_through_ring};
use crate::params::{ASSET, MEMPOOL_BLOCKS};
use crate::pool::scan_unmined;
use crate::record::Scanned;
use crate::sign::parse_signed;
use crate::state::ScanState;
use crate::subaddress::Subaddress;
use crate::sync::{Carried, Pass};
use crate::tx_key::TxKey;

const TARGET: &str = "jelly::monero::pending";

/// An hour in which only the ring node learns that the wallet cares about a send.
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
    pub amount_piconero: u64,
    pub recipient: String,
    pub subaddress: Subaddress,
    /// `None` for one that release 0.5.0 or an earlier one sent.
    pub tx_key: Option<TxKey>,
    /// The ring node's URL, which can carry credentials.
    pub endpoint: String,
    /// When a node other than the ring node may have read it. The budget for giving up covers
    /// every offer while resends go on, so of those only the first is noted.
    pub offered_at_height: Option<u64>,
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

    const fn age_at(&self, tip_height: u64) -> u64 {
        tip_height.saturating_sub(self.sent_at_height)
    }

    /// Monero transactions never expire, so only a budget can turn a run of "not held"
    /// answers into giving up.
    ///
    /// A node that is behind denies a send mined past its tip, so the scan must have passed
    /// every block it could be in.
    ///
    /// A pool holds what a reorganization returned to it for longer than what was sent to it, and
    /// an offer to another node starts its time in a pool again.
    fn is_dead(&self, state: &ScanState, budget_blocks: u64) -> bool {
        let tip = state.tip_height();
        let is_offer_over = self
            .offered_at_height
            .is_none_or(|offered| tip.saturating_sub(offered) >= MEMPOOL_BLOCKS);
        self.age_at(tip) >= budget_blocks
            && is_offer_over
            && state.has_scanned(self.sent_at_height.saturating_add(1), tip)
            && !state.has_orphaned_spend(&self.txid)
    }

    /// Whether a block has a spend of one of its coins, by this send or by another transaction.
    pub(crate) fn has_settled(&self, state: &ScanState) -> bool {
        self.settled(state).is_some()
    }

    pub(crate) fn has_landed(&self, state: &ScanState) -> bool {
        matches!(self.settled(state), Some(Settled::Landed { .. }))
    }
}

/// Kept only to replay its record until a committed scan covers it.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub(crate) struct TerminalSend {
    pub txid: [u8; 32],
    pub subaddress: Subaddress,
    pub amount_piconero: u64,
    pub recipient: String,
    pub tx_key: Option<TxKey>,
    pub checkpoint: u64,
    pub is_failed: bool,
}

/// What is kept of a send for good.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Sender {
    pub subaddress: Subaddress,
    pub tx_key: Option<TxKey>,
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
        .outcome(TxOutcome::Failed);
        if let Some(seen_at) = seen_at {
            builder = builder.seen_at(seen_at);
        }
        builder.build()
    }
}

/// Its submission may never have got to record it.
async fn report_sent(pass: &Pass<'_>, send: &InFlight) {
    let Some(address_id) = pass.watched.attribute(send.subaddress) else { return };
    let Subaddress { major, minor } = send.subaddress;
    let is_self = pass.account.address(major, minor) == send.recipient;
    let record = TxRecord::builder(
        ASSET,
        address_id,
        TxId::new(ASSET.chain(), hex::encode(send.txid)),
        if is_self { TxDirection::SelfTransfer } else { TxDirection::Outgoing },
        Amount::from(send.amount_piconero),
    );
    let record = record
        .counterparty(send.recipient.clone())
        .outcome(TxOutcome::Unknown)
        .source(TxSource::Broadcast)
        .build();
    pass.events.emit(WalletEvent::TxDetected(record)).await;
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
                let mut state = pass.state.lock();
                if state.is_buried(height) {
                    state.retire_landed(&send.txid);
                    tracing::info!(target: TARGET, height, "a monero send landed");
                }
                continue;
            }
            Some(Settled::Displaced) => {
                pass.state.lock().retire_failed(&send.txid);
                continue;
            }
            None => report_sent(pass, &send).await,
        }

        let asked = match pass.node.is_known(NodeChoice::Only(&send.endpoint), send.txid).await {
            Ok(Answered { value, .. }) => Ok((value, Some(send.endpoint.as_str()))),
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "the ring node did not answer for a monero send, so another node is asked"
                );
                let asked = pass.node.is_known(NodeChoice::Any, send.txid).await;
                asked.map(|Answered { value, .. }| (value, None))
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
            doubt_ring_node(pass, &send).await?;
            continue;
        }
        let should_resend = {
            let mut state = pass.state.lock();
            if send.is_dead(&state, pass.config.abandon_after_blocks) {
                state.retire_failed(&send.txid);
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
        state.release_spends_of_failed_sends();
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

/// Asks another node once a block, and offers it the bytes it lacks.
///
/// A ring node can keep a send to itself, or be stuck on a fork that mined it, and claim it for as
/// long as it's asked.
async fn doubt_ring_node(pass: &Pass<'_>, send: &InFlight) -> Result<(), MoneroError> {
    let tip = {
        let mut state = pass.state.lock();
        let tip = state.tip_height();
        if send.age_at(tip) < SECOND_OPINION_BLOCKS
            || !state.sends_mut().claim_resend(send.txid, tip)
        {
            return Ok(());
        }
        tip
    };
    let other = NodeChoice::AnyBut(&send.endpoint);
    let endpoint = match pass.node.is_known(other, send.txid).await {
        Ok(Answered { value: true, .. }) => return Ok(()),
        Ok(Answered { value: false, endpoint }) => endpoint,
        Err(error) => {
            tracing::debug!(
                target: TARGET,
                %error,
                "no other node could say whether it holds a monero send"
            );
            return Ok(());
        }
    };
    let has_no_offer = send.offered_at_height.is_none();
    let is_past_resends = send.age_at(tip) > pass.config.resend_blocks();
    {
        let mut state = pass.state.lock();
        // A ring node that withheld a send no other one was offered could still have it mined.
        if !has_no_offer && send.is_dead(&state, pass.config.abandon_after_blocks) {
            state.retire_failed(&send.txid);
            return Ok(());
        }
        if !has_no_offer && is_past_resends && !state.sends().is_offer_open(&send.txid) {
            return Ok(());
        }
    }
    let Some(transaction) = stored_transaction(send) else { return Ok(()) };
    if has_no_offer || is_past_resends {
        store_offer(pass, &send.txid, Some(tip)).await?;
    }
    match pass.node.broadcast(Some(&endpoint), &transaction).await {
        Ok(_) => pass.state.lock().sends_mut().close_offer(&send.txid),
        Err(error) => {
            tracing::debug!(
                target: TARGET,
                %error,
                "another node did not answer when it was offered a monero send"
            );
            if error.is_unsent() {
                store_offer(pass, &send.txid, send.offered_at_height).await?;
            }
        }
    }
    Ok(())
}

/// Must finish before the bytes leave. After a crash or a lost answer, nothing else says that a
/// pool may hold them.
async fn store_offer(
    pass: &Pass<'_>,
    txid: &[u8; 32],
    offered_at_height: Option<u64>,
) -> Result<(), MoneroError> {
    let before = pass.state.lock().sends_mut().open_offer(txid, offered_at_height);
    let stored = pass.blobs.write_sends(pass.state).await;
    if stored.is_err() {
        pass.state.lock().sends_mut().open_offer(txid, before);
    }
    stored
}

fn stored_transaction(send: &InFlight) -> Option<Transaction> {
    let transaction = parse_signed(&send.raw).ok();
    if transaction.is_none() {
        tracing::warn!(
            target: TARGET,
            "a stored monero transaction does not decode, so it cannot be resent"
        );
    }
    transaction
}

/// Resending the identical bytes is safe because the network deduplicates by txid.
///
/// A refusal settles nothing, because a node may hold the bytes from an earlier attempt.
async fn resend(pass: &Pass<'_>, send: &InFlight, via: Option<&str>) {
    let Some(transaction) = stored_transaction(send) else { return };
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

/// Reads what the sends in flight pay the wallet itself from their signed bytes.
pub(crate) async fn read_returns(
    pass: &Pass<'_>,
    carried: &mut Carried,
    tip: u64,
) -> Result<(), MoneroError> {
    let unread: Vec<([u8; 32], Transaction<Pruned>)> = pass
        .state
        .lock()
        .sends()
        .without_returns()
        .filter_map(|send| Some((send.txid, parse_signed(&send.raw).ok()?.into())))
        .collect();
    if unread.is_empty() {
        return Ok(());
    }
    let scanned = scan_unmined(pass, carried, unread, tip).await?;
    let mut state = pass.state.lock();
    for (txid, Scanned { outputs, .. }) in scanned {
        let mut returns = BTreeMap::new();
        for output in outputs {
            *returns.entry(output.subaddress()).or_default() += output.amount();
        }
        state.sends_mut().note_returns(txid, returns);
    }
    Ok(())
}

async fn report_failed(pass: &Pass<'_>, send: &TerminalSend) {
    let Some(address_id) = pass.watched.attribute(send.subaddress) else { return };
    let seen_at = pass.clock.now_secs().ok();
    pass.events.emit(WalletEvent::TxDetected(send.failed_record(address_id, seen_at))).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{PUBLIC_SPEND, in_flight};

    fn terminal() -> TerminalSend {
        TerminalSend {
            txid: [0xaa; 32],
            subaddress: Subaddress::PRIMARY,
            amount_piconero: 500,
            recipient: "4AAA".to_owned(),
            tx_key: None,
            checkpoint: 1,
            is_failed: true,
        }
    }

    #[test]
    fn a_terminal_send_debug_line_carries_no_recipient() {
        let terminal = terminal();
        assert!(!format!("{terminal:?}").contains("4AAA"));
    }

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
        let state = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        assert_eq!(in_flight([0xaa; 32], vec![[1; 32]]).settled(&state), None);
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
