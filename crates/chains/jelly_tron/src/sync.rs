use std::collections::{BTreeSet, HashMap, HashSet};

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, WalletEvent,
};

use crate::broadcast::{self, BroadcastReply};
use crate::client::TronClient;
use crate::config::{CHAIN, TRX, TronConfig};
use crate::error::TronError;
use crate::gate::Gate;
use crate::pending::{self, Tracked, Verdict, millis_to_secs};
use crate::rpc::BlockRef;
use crate::state::States;
use crate::token::TokenTable;
use crate::walk;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::sync";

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
    let tip = inputs.client.now_block().await?;
    gates.retain(|address_id, _| watched.iter().any(|entry| entry.address_id == *address_id));
    if watched.is_empty() {
        return Ok(progress(inputs, watched, tip));
    }

    let reported_sends = if deadline.is_expired(inputs.clock) {
        HashSet::new()
    } else {
        follow_up(inputs, tip, events).await?
    };

    let start = inputs.states.begin_pass() % watched.len();
    let (left_out, reached) = watched.split_at(start);
    for entry in reached.iter().chain(left_out) {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let balances = balances(inputs, entry, deadline, events).await;
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let gate = gates.entry(entry.address_id).or_default();
        gate.observe(&balances, inputs.clock);
        let has_own_send = reported_sends.contains(&entry.address_id);
        walk::run(inputs, entry, tip, deadline, events, gate, has_own_send).await;
        events.try_emit(WalletEvent::SyncProgress(progress(inputs, watched, tip)));
    }
    Ok(progress(inputs, watched, tip))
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
) -> Vec<(AssetId, Amount)> {
    let trx_balance = match inputs.client.account(&entry.address).await {
        Ok(account) => Amount::from(account.balance_sun()),
        Err(error) => {
            tracing::warn!(
                target: TARGET,
                address_id = entry.address_id,
                %error,
                "no endpoint reported this address's TRX balance this pass"
            );
            return Vec::new();
        }
    };
    emit_balance(events, entry.address_id, TRX, trx_balance);
    let mut balances = vec![(TRX, trx_balance)];
    for &token in inputs.tokens.all() {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        match inputs.client.token_balance(&entry.body, token).await {
            Ok(balance) => {
                emit_balance(events, entry.address_id, AssetId::Token(token), balance);
                balances.push((AssetId::Token(token), balance));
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
    balances
}

fn emit_balance(events: &dyn EventSink, address_id: i64, asset: AssetId, balance: Amount) {
    events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate { address_id, asset, balance }));
}

async fn follow_up(
    inputs: &PassInputs<'_>,
    tip: BlockRef,
    events: &dyn EventSink,
) -> Result<HashSet<i64>, TronError> {
    let mut reported_ids = HashSet::new();
    let mut touched_ids = BTreeSet::new();
    for entry in inputs.states.pending() {
        match follow_up_send(inputs, &entry, tip, events).await {
            Ok(FollowedUp::Waiting) => {}
            Ok(FollowedUp::Reported { forgotten }) => {
                reported_ids.insert(entry.address_id);
                touched_ids.extend(forgotten);
            }
            Err(error) => tracing::warn!(
                target: TARGET,
                txid = %entry.txid,
                %error,
                "a send this wallet made could not be followed up this pass"
            ),
        }
    }
    for address_id in touched_ids {
        inputs.states.persist_sends(address_id).await?;
    }
    Ok(reported_ids)
}

#[derive(Debug, Clone, Copy)]
enum FollowedUp {
    Waiting,
    Reported { forgotten: Option<i64> },
}

async fn follow_up_send(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    tip: BlockRef,
    events: &dyn EventSink,
) -> Result<FollowedUp, TronError> {
    if !entry.is_sent {
        if pending::has_expired(&tip, entry.expiration_millis) {
            inputs.states.forget_unsent(&entry.txid);
        }
        return Ok(FollowedUp::Waiting);
    }
    let info = inputs.client.transaction_info(&entry.txid).await?;
    let is_held_by_network = if info.height().is_some() {
        true
    } else {
        inputs.client.holds_transaction(&entry.txid).await?
    };
    match pending::verdict(&info, is_held_by_network, &tip, entry.expiration_millis) {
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
            let forgotten = if is_settled { inputs.states.forget(&entry.txid) } else { None };
            Ok(FollowedUp::Reported { forgotten })
        }
        Verdict::InFlight => {
            resend(inputs, entry).await;
            Ok(FollowedUp::Waiting)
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
            Ok(FollowedUp::Reported { forgotten: inputs.states.forget(&entry.txid) })
        }
    }
}

/// Safe to repeat, since the network answers `DUP_TRANSACTION_ERROR` for a transaction it holds.
async fn resend(inputs: &PassInputs<'_>, entry: &Tracked) {
    let Ok(signed) = hex::decode(&entry.raw) else {
        tracing::warn!(
            target: TARGET,
            txid = %entry.txid,
            "a tracked send's bytes are unreadable and cannot be resent"
        );
        return;
    };
    match broadcast::deliver(inputs.client, &signed).await {
        Ok(BroadcastReply::Accepted { .. }) => tracing::debug!(
            target: TARGET,
            txid = %entry.txid,
            "resent a transaction that has not landed yet"
        ),
        Ok(BroadcastReply::Refused(rejection)) => tracing::debug!(
            target: TARGET,
            txid = %entry.txid,
            kind = rejection.kind.as_str(),
            "a node refused a resend; the next pass asks about the transaction again"
        ),
        Err(error) => tracing::debug!(
            target: TARGET,
            txid = %entry.txid,
            %error,
            "a resend reached no node; the next pass tries again"
        ),
    }
}
