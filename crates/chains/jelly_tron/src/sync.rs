use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EndpointLabel, EventSink,
    HeldReason, HeldSend, SendStage, SignedTx, TxId, WalletEvent,
};

use crate::broadcast::{self, BroadcastReply};
use crate::client::TronClient;
use crate::config::{CHAIN, TRX, TronConfig};
use crate::error::TronError;
use crate::gate::Gate;
use crate::pending::{self, Tracked, Verdict, millis_to_secs};
use crate::rpc::{BlockRef, Head};
use crate::state::States;
use crate::token::TokenTable;
use crate::walk;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::sync";

/// How long after a send expired one endpoint's word is enough if no other answers.
const LONE_WORD_MILLIS: i64 = 3_600_000;

#[derive(Debug, Clone, Copy)]
pub(crate) struct PassInputs<'a> {
    pub(crate) client: &'a TronClient,
    pub(crate) config: &'a TronConfig,
    pub(crate) states: &'a States,
    pub(crate) tokens: &'a TokenTable,
    pub(crate) clock: &'a dyn Clock,
}

pub(crate) async fn run(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    gates: &mut HashMap<i64, Gate>,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, TronError> {
    let head = inputs.client.newest_head(inputs.clock, None).await?;
    let tip = head.block;
    gates.retain(|address_id, _| watched.iter().any(|entry| entry.address_id == *address_id));
    if watched.is_empty() {
        return Ok(progress(inputs, watched, tip));
    }

    let reported_sends = if deadline.is_expired(inputs.clock) {
        HashSet::new()
    } else {
        follow_up(inputs, &head, events).await?
    };

    let States { next_balance, next_history, .. } = inputs.states;
    let start = next_balance.fetch_add(1, Ordering::Relaxed) % watched.len();
    let (left_out, reached) = watched.split_at(start);
    let mut failure = None;
    // Those of a few hundred addresses would use up the time for their histories.
    let balances_until = inputs.clock.deadline_in(deadline.remaining(inputs.clock) / 2);
    for (offset, entry) in reached.iter().chain(left_out).enumerate() {
        if balances_until.is_expired(inputs.clock) {
            next_balance.store(start + offset, Ordering::Relaxed);
            break;
        }
        match balances(inputs, entry, balances_until, events).await {
            Ok(balances) => {
                gates.entry(entry.address_id).or_default().observe(&balances, inputs.clock);
            }
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    let mut is_behind = false;
    let start = next_history.load(Ordering::Relaxed) % watched.len();
    let (left_out, reached) = watched.split_at(start);
    for (offset, entry) in reached.iter().chain(left_out).enumerate() {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        // Before the read, so an address that uses up a pass can't hold up the others.
        next_history.store(start + offset + 1, Ordering::Relaxed);
        let gate = gates.entry(entry.address_id).or_default();
        let has_own_send = reported_sends.contains(&entry.address_id);
        is_behind |= walk::run(inputs, entry, &head, deadline, events, gate, has_own_send).await;
        events.try_emit(WalletEvent::SyncProgress(progress(inputs, watched, tip)));
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(ChainSyncProgress { is_behind, ..progress(inputs, watched, tip) })
}

fn progress(inputs: &PassInputs<'_>, watched: &[Watched], tip: BlockRef) -> ChainSyncProgress {
    let is_synced = watched.iter().all(|entry| inputs.states.is_complete(entry.address_id));
    ChainSyncProgress::at_tip(CHAIN, tip.number, is_synced)
}

async fn balances(
    inputs: &PassInputs<'_>,
    entry: &Watched,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<Vec<(AssetId, Amount)>, TronError> {
    let account = match inputs.client.account(&entry.address).await {
        Ok(account) => account,
        Err(error) => {
            tracing::warn!(
                target: TARGET,
                address_id = entry.address_id,
                %error,
                "no endpoint reported this address's TRX balance this pass"
            );
            return Err(error);
        }
    };
    let staked = account.staked_sun();
    // With the stake, so one that starts or ends is no news.
    let trx_balance = Amount::from_base_units(u128::from(account.balance_sun()) + staked);
    events.try_emit(WalletEvent::BalanceChanged(
        BalanceUpdate::new(entry.address_id, TRX, trx_balance)
            .holding(HeldReason::Staked, Amount::from_base_units(staked)),
    ));
    let mut balances = vec![(TRX, trx_balance)];
    for token in inputs.tokens.all() {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let asset = AssetId::Token(token);
        match inputs.client.token_balance(&entry.body, token).await {
            Ok(balance) => {
                events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
                    entry.address_id,
                    asset,
                    balance,
                )));
                balances.push((asset, balance));
            }
            Err(error) => tracing::debug!(
                target: TARGET,
                address_id = entry.address_id,
                contract = token.contract(),
                %error,
                "no endpoint reported this token balance this pass"
            ),
        }
    }
    Ok(balances)
}

async fn follow_up(
    inputs: &PassInputs<'_>,
    head: &Head,
    events: &dyn EventSink,
) -> Result<HashSet<i64>, TronError> {
    let sends = &inputs.states.sends;
    sends.release_unsent(|held| pending::has_expired(&head.block, held.payment.expiration_millis));
    let mut reported_ids = HashSet::new();
    for HeldSend { payment: entry, stage } in sends.followed() {
        let SendStage::Sent(signed) = stage else { continue };
        match follow_up_send(inputs, &entry, &signed, head, events).await {
            Ok(FollowedUp::Waiting) => {}
            Ok(FollowedUp::Reported) => {
                reported_ids.insert(entry.address_id);
            }
            Err(error @ TronError::Cursor(_)) => return Err(error),
            Err(error) => tracing::warn!(
                target: TARGET,
                txid = %entry.txid,
                %error,
                "a send this wallet made could not be followed up this pass"
            ),
        }
    }
    Ok(reported_ids)
}

#[derive(Debug, Clone, Copy)]
enum FollowedUp {
    Waiting,
    Reported,
}

#[derive(Debug)]
struct Judged {
    tip: BlockRef,
    verdict: Verdict,
    has_lost_block: bool,
    /// The one whose word the verdict is.
    endpoint: EndpointLabel,
}

async fn judge(client: &TronClient, entry: &Tracked, head: &Head) -> Result<Judged, TronError> {
    let tip = head.block;
    let mined_millis = entry.expiration_millis;
    // Until the last block it can be in solidifies, a node a few blocks behind can miss it, or a
    // fork can put it there. Bytes that can't be read can't be told dead either.
    let is_over = pending::has_expired(&tip, mined_millis)
        && entry.header().is_ok_and(|header| tip.has_settled(pending::last_height(&header, &tip)));
    let receipt = if is_over {
        client.receipt_everywhere(&entry.txid, mined_millis, head).await?
    } else {
        client.receipt(&entry.txid, mined_millis, head).await?
    };
    let has_landed = receipt.row.height().is_some();
    let is_missing = !has_landed && receipt.is_conclusive;
    let has_lost_block = is_missing && entry.height.is_some_and(|height| tip.has_settled(height));
    let is_held = !is_missing
        || !is_over
        || client.holds_transaction(&entry.txid, mined_millis, head).await?;
    Ok(Judged {
        tip,
        verdict: pending::verdict(&receipt.row, is_held, &tip),
        has_lost_block,
        endpoint: if has_landed { receipt.endpoint } else { head.endpoint.clone() },
    })
}

async fn follow_up_send(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    signed: &SignedTx,
    head: &Head,
    events: &dyn EventSink,
) -> Result<FollowedUp, TronError> {
    let sends = &inputs.states.sends;
    // The app may have closed before the submission recorded it.
    events.emit(WalletEvent::TxDetected(entry.sent_record())).await;
    let mut judged = judge(inputs.client, entry, head).await?;
    if judged.verdict.has_failed() {
        // A user told that a payment failed pays again, so it takes a second endpoint to say so.
        let second = async {
            let head = inputs.client.newest_head(inputs.clock, Some(&judged.endpoint)).await?;
            judge(inputs.client, entry, &head).await
        };
        match second.await {
            Ok(second) => judged = second,
            // One that never answers would keep the send pending for good.
            Err(_) if head.block.timestamp_millis > entry.expiration_millis + LONE_WORD_MILLIS => {}
            Err(error) => return Err(error),
        }
    }
    let Judged { tip, verdict, has_lost_block, .. } = judged;
    if has_lost_block {
        events.emit(WalletEvent::TxDropped(TxId::new(CHAIN, &entry.txid))).await;
        let seen = Tracked { height: None, ..entry.clone() };
        sends.update(&signed.txid, seen).await.map_err(TronError::Cursor)?;
    }
    match verdict {
        Verdict::Landed { landed, is_settled } => {
            events.emit(WalletEvent::TxDetected(entry.landed_record(&landed, tip.number))).await;
            if !landed.result.is_success() {
                tracing::info!(
                    target: TARGET,
                    txid = %entry.txid,
                    reason = landed.result.as_str(),
                    "a transaction this wallet sent landed and failed"
                );
            }
            if is_settled {
                sends.settle(&signed.txid).await.map_err(TronError::Cursor)?;
            } else if entry.height != Some(landed.height) {
                let seen = Tracked { height: Some(landed.height), ..entry.clone() };
                sends.update(&signed.txid, seen).await.map_err(TronError::Cursor)?;
            }
        }
        Verdict::InFlight => {
            if !pending::has_expired(&tip, entry.expiration_millis) {
                resend(inputs, signed).await;
            }
            if !has_lost_block {
                return Ok(FollowedUp::Waiting);
            }
        }
        Verdict::Expired => {
            events
                .emit(WalletEvent::TxDetected(
                    entry.expired_record(millis_to_secs(tip.timestamp_millis)),
                ))
                .await;
            tracing::info!(
                target: TARGET,
                txid = %entry.txid,
                "a transaction this wallet sent expired without landing"
            );
            sends.settle(&signed.txid).await.map_err(TronError::Cursor)?;
        }
    }
    Ok(FollowedUp::Reported)
}

/// Safe to repeat, since the network answers `DUP_TRANSACTION_ERROR` for a transaction it holds.
async fn resend(inputs: &PassInputs<'_>, signed: &SignedTx) {
    match broadcast::deliver(inputs.client, signed.raw.as_bytes()).await {
        Ok(BroadcastReply::Accepted { .. }) => tracing::debug!(
            target: TARGET,
            txid = signed.txid.value(),
            "resent a transaction that has not landed yet"
        ),
        Ok(BroadcastReply::Refused(rejection)) => tracing::debug!(
            target: TARGET,
            txid = signed.txid.value(),
            kind = rejection.kind.as_str(),
            "a node refused a resend; the next pass asks about the transaction again"
        ),
        Err(error) => tracing::debug!(
            target: TARGET,
            txid = signed.txid.value(),
            %error,
            "a resend reached no node; the next pass tries again"
        ),
    }
}
