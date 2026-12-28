use std::collections::{HashMap, HashSet};

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EndpointLabel, EventSink,
    HeldReason, HeldSend, SendStage, SignedTx, TxId, TxOutcome, WalletEvent,
};

use crate::address;
use crate::broadcast::{self, BroadcastReply};
use crate::client::TronClient;
use crate::config::{CHAIN, TRX, TronConfig};
use crate::error::TronError;
use crate::gate::Gate;
use crate::pending::{self, Tracked, Verdict, millis_to_secs};
use crate::rpc::{Account, BlockRef, ContractResult, Head};
use crate::state::States;
use crate::token::TokenTable;
use crate::walk;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::sync";

const LONG_OVER_MILLIS: i64 = 3_600_000;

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
    let now_millis = inputs.clock.now_millis().ok().and_then(|now| i64::try_from(now).ok());
    let head = inputs.client.newest_head(now_millis).await?;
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

    let mut failure = None;
    let mut can_read_tokens = true;
    let mut sheets = HashMap::with_capacity(watched.len());
    // Balances first, since a history can take many passes. They get half of the pass, since those of
    // a few hundred addresses would take all of every one.
    let balances_until = inputs.clock.deadline_in(deadline.remaining(inputs.clock) / 2);
    for index in inputs.states.balance_turn.order(watched) {
        let entry = &watched[index];
        if balances_until.is_expired(inputs.clock) {
            inputs.states.balance_turn.pass_to(entry);
            break;
        }
        let mut balances = Vec::new();
        match inputs.client.account_and_endpoint(&entry.address, &head).await {
            Ok((account, endpoint)) => {
                let staked = Amount::from_base_units(account.staked_sun());
                // A stake that starts or ends moves nothing in or out, so it is no news either.
                let balance = Amount::from_base_units(
                    u128::from(account.balance_sun()) + staked.base_units(),
                );
                let update = BalanceUpdate::new(entry.address_id, TRX, balance);
                events.try_emit(WalletEvent::BalanceChanged(
                    update.holding(HeldReason::Staked, staked),
                ));
                balances.push((TRX, balance));
                observe_control(inputs, watched, entry, &account, &endpoint, events).await;
            }
            Err(error) if error.has_answer() => {
                tracing::warn!(
                    target: TARGET,
                    address_id = entry.address_id,
                    %error,
                    "no endpoint reported this address's TRX balance this pass"
                );
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
        for &token in inputs.tokens.all() {
            if !can_read_tokens || balances_until.is_expired(inputs.clock) {
                break;
            }
            match inputs.client.token_balance(&entry.body, token, &head).await {
                Ok(balance) => {
                    emit_balance(events, entry.address_id, AssetId::Token(token), balance);
                    balances.push((AssetId::Token(token), balance));
                }
                Err(error) => {
                    tracing::debug!(
                        target: TARGET,
                        address_id = entry.address_id,
                        contract = token.contract(),
                        %error,
                        "no endpoint reported this token balance this pass"
                    );
                    if !error.has_answer() {
                        // Each further try can take 45 seconds, and the endpoints still serve TRX.
                        can_read_tokens = false;
                    }
                }
            }
        }
        sheets.insert(index, balances);
    }

    for index in inputs.states.history_turn.order(watched) {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let entry = &watched[index];
        // Moved on before the read, so an address that uses up a pass can't starve the others.
        inputs.states.history_turn.pass_to(&watched[(index + 1) % watched.len()]);
        let gate = gates.entry(entry.address_id).or_default();
        // Not before its history can be read, since news is read again only for a minute.
        if let Some(balances) = sheets.get(&index) {
            gate.observe(balances, inputs.clock);
        }
        let has_own_send = reported_sends.contains(&entry.address_id);
        let is_reachable =
            walk::run(inputs, entry, &head, deadline, events, gate, has_own_send).await;
        events.try_emit(WalletEvent::SyncProgress(progress(inputs, watched, tip)));
        if !is_reachable {
            break;
        }
    }
    failure.map_or_else(|| Ok(progress(inputs, watched, tip)), Err)
}

async fn observe_control(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    entry: &Watched,
    account: &Account,
    first: &EndpointLabel,
    events: &dyn EventSink,
) {
    let PassInputs { client, states, clock, .. } = *inputs;
    let is_own = |key: &address::Body| watched.iter().any(|own| own.body == *key);
    let second = async {
        let account = client
            .account_from_another(&entry.address, first)
            .await
            .inspect_err(|error| {
                tracing::debug!(
                    target: TARGET,
                    address_id = entry.address_id,
                    %error,
                    "no second endpoint said whose keys an account has"
                );
            })
            .ok()??;
        // A node that never synced that far has no such account either.
        account.is_activated().then(|| account.control(&entry.body, is_own))
    };
    let seen = account.control(&entry.body, is_own);
    states.control.observe(entry.address_id, seen, second, clock, events).await;
}

fn progress(inputs: &PassInputs<'_>, watched: &[Watched], tip: BlockRef) -> ChainSyncProgress {
    let is_synced = watched.iter().all(|entry| inputs.states.is_complete(entry.address_id));
    ChainSyncProgress::at_tip(CHAIN, tip.number, is_synced)
}

fn emit_balance(events: &dyn EventSink, address_id: i64, asset: AssetId, balance: Amount) {
    events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(address_id, asset, balance)));
}

async fn follow_up(
    inputs: &PassInputs<'_>,
    head: &Head,
    events: &dyn EventSink,
) -> Result<HashSet<i64>, TronError> {
    let sends = &inputs.states.sends;
    let mut reported_ids = HashSet::new();
    for HeldSend { payment: entry, stage } in sends.followed() {
        let SendStage::Sent(signed) = stage else {
            if pending::has_expired(&head.block, entry.expiration_millis) {
                sends.release_unsent(|held| held.payment == entry);
            }
            continue;
        };
        match follow_up_send(inputs, &entry, &signed, head, events).await {
            Ok(FollowedUp::Waiting) => {}
            Ok(FollowedUp::Reported) => {
                reported_ids.insert(entry.address_id);
            }
            Ok(FollowedUp::Ended) => {
                reported_ids.insert(entry.address_id);
                sends.settle(&signed.txid).await?;
            }
            Err(error) => tracing::warn!(
                target: TARGET,
                txid = %entry.txid,
                %error,
                "a send this wallet made could not be followed up this pass"
            ),
        }
    }
    sends.save().await?;
    Ok(reported_ids)
}

#[derive(Debug, Clone, Copy)]
enum FollowedUp {
    Waiting,
    Reported,
    Ended,
}

async fn follow_up_send(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    signed: &SignedTx,
    head: &Head,
    events: &dyn EventSink,
) -> Result<FollowedUp, TronError> {
    let tip = head.block;
    let set_height = |height: Option<u64>| {
        inputs.states.sends.edit(|held| {
            let has_moved = held.txid == entry.txid && held.height != height;
            if has_moved {
                held.height = height;
            }
            has_moved
        });
    };
    events.emit(WalletEvent::TxDetected(entry.sent_record())).await;
    let mined_millis = entry.expiration_millis;
    let has_expired = pending::has_expired(&tip, mined_millis);
    // The head comes from one endpoint, which can make up its time.
    let now_millis = inputs.clock.now_millis().ok().and_then(|now| i64::try_from(now).ok());
    let is_past_clock = now_millis.is_some_and(|now| now >= mined_millis);
    // Bytes that can't be read can't be told dead either.
    let last_height = entry.header().map_or(u64::MAX, |header| pending::last_height(&header, &tip));
    // Until the last block it can be in solidifies, a node a few blocks behind can miss it, or a
    // fork can put it there.
    let is_over = has_expired && is_past_clock && tip.has_settled(last_height);
    let receipt = if is_over {
        inputs.client.receipt_everywhere(&entry.txid, mined_millis, head).await?
    } else {
        inputs.client.receipt(&entry.txid, Some(mined_millis), head).await?
    };
    let is_call = entry.is_call();
    let has_failed =
        receipt.row.height().is_some() && receipt.row.outcome(is_call) == TxOutcome::Failed;
    let receipt = if has_failed {
        // A user told that a payment failed pays again, so it takes a second endpoint to say so.
        let first = &receipt.endpoint;
        let second =
            inputs.client.receipt_from_another(&entry.txid, mined_millis, head, first).await;
        // Nobody else may ever have the block, as once the other full nodes dropped it. By then one
        // endpoint's word is enough, since a payment the others don't know can't land anymore either.
        let is_long_over = is_over
            && now_millis.is_some_and(|now| now - mined_millis >= LONG_OVER_MILLIS)
            && receipt.row.height().is_some_and(|height| tip.has_settled(height));
        match second {
            Ok(second) if second.row.height().is_some() => second,
            Ok(_) | Err(_) if is_long_over => receipt,
            Ok(_) => return Ok(FollowedUp::Waiting),
            Err(error) => return Err(error),
        }
    } else {
        receipt
    };
    let is_missing = receipt.row.height().is_none() && receipt.is_conclusive;
    let has_lost_block = is_missing && entry.height.is_some_and(|height| tip.has_settled(height));
    if has_lost_block {
        events.emit(WalletEvent::TxDropped(TxId::new(CHAIN, &entry.txid))).await;
    }
    let is_held = !is_missing
        || !is_over
        || inputs.client.holds_transaction(&entry.txid, mined_millis, head).await?;
    match pending::verdict(&receipt.row, is_call, is_held, &tip) {
        Verdict::Landed { landed, is_settled } => {
            events.emit(WalletEvent::TxDetected(entry.landed_record(&landed, tip.number))).await;
            if landed.outcome == TxOutcome::Failed {
                tracing::info!(
                    target: TARGET,
                    txid = %entry.txid,
                    reason = receipt.row.result().map(ContractResult::as_str),
                    "a transaction this wallet sent landed and failed"
                );
            }
            if is_settled {
                return Ok(FollowedUp::Ended);
            }
            set_height(Some(landed.height));
            Ok(FollowedUp::Reported)
        }
        Verdict::InFlight => {
            if !has_expired {
                resend(inputs, signed).await;
            }
            if !has_lost_block {
                return Ok(FollowedUp::Waiting);
            }
            set_height(None);
            Ok(FollowedUp::Reported)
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
            Ok(FollowedUp::Ended)
        }
    }
}

/// Safe to repeat, since the network answers `DUP_TRANSACTION_ERROR` for a transaction it holds.
async fn resend(inputs: &PassInputs<'_>, signed: &SignedTx) {
    match broadcast::deliver(inputs.client, signed.raw.as_bytes()).await {
        Ok(BroadcastReply::Accepted { .. }) => tracing::debug!(
            target: TARGET,
            txid = signed.txid.value(),
            "resent a transaction that has not landed yet"
        ),
        Ok(BroadcastReply::Refused { rejection, .. }) => tracing::debug!(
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
