use std::collections::HashSet;

use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, TxId, TxRetraction,
    WalletEvent,
};
use solana_pubkey::Pubkey;

use crate::broadcast::Attempt;
use crate::client::{Holdings, SolanaClient, Source, Tip};
use crate::config::{CHAIN, NATIVE, SolanaConfig};
use crate::cursor::{PageRequest, Walk};
use crate::error::SolanaError;
use crate::pending::{self, Tracked, Verdict};
use crate::rpc::SignatureRow;
use crate::state::States;
use crate::token::SolanaToken;
use crate::watched::Watched;
use crate::{broadcast, record};

const TARGET: &str = "jelly::solana::sync";

/// About ten minutes of slots. A node missing an older transaction has pruned it.
const UNROOTED_SLOTS: u64 = 1_500;

/// The official endpoint, the only free one with the whole ledger, refuses about the tenth call of
/// a method within ten seconds. A pass starts every eight.
const ARCHIVE_READS_PER_PASS: usize = 5;

#[derive(Debug, Clone, Copy)]
pub(crate) struct PassInputs<'a> {
    pub(crate) client: &'a SolanaClient,
    pub(crate) config: &'a SolanaConfig,
    pub(crate) states: &'a States,
    pub(crate) tokens: &'a [SolanaToken],
    pub(crate) clock: &'a dyn Clock,
}

pub(crate) async fn run(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, SolanaError> {
    inputs.states.persist_dirty().await?;
    let tip = inputs.client.tip().await?;
    if watched.is_empty() {
        return Ok(progress(inputs, watched, tip));
    }

    let holdings = emit_balances(inputs, watched, events).await?;
    events.try_emit(WalletEvent::SyncProgress(progress(inputs, watched, tip)));

    if !deadline.is_expired(inputs.clock) {
        follow_up(inputs, tip, events).await?;
    }
    if !deadline.is_expired(inputs.clock) {
        walk(inputs, watched, &holdings, tip, deadline, events).await?;
    }
    Ok(progress(inputs, watched, tip))
}

fn progress(inputs: &PassInputs<'_>, watched: &[Watched], tip: Tip) -> ChainSyncProgress {
    let is_synced =
        watched.iter().all(|entry| inputs.states.is_complete(entry.address_id, inputs.tokens));
    ChainSyncProgress::at_tip(CHAIN, tip.slot, is_synced)
}

async fn emit_balances(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    events: &dyn EventSink,
) -> Result<Vec<Holdings>, SolanaError> {
    let owners: Vec<Pubkey> = watched.iter().map(|entry| entry.owner).collect();
    let holdings_by_owner = inputs.client.holdings(&owners, inputs.tokens).await?;
    for (entry, holdings) in watched.iter().zip(&holdings_by_owner) {
        events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: entry.address_id,
            asset: NATIVE,
            balance: Amount::from(holdings.lamports),
        }));
        for holding in &holdings.tokens {
            events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
                address_id: entry.address_id,
                asset: holding.token.asset(),
                balance: Amount::from(holding.balance.unwrap_or(0)),
            }));
        }
    }
    Ok(holdings_by_owner)
}

async fn follow_up(
    inputs: &PassInputs<'_>,
    tip: Tip,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    let (sent, unsent): (Vec<Tracked>, Vec<Tracked>) =
        inputs.states.pending().into_iter().partition(|entry| entry.is_sent);
    for entry in unsent.iter().filter(|entry| tip.block_height > entry.expiry_height) {
        tracing::debug!(
            target: TARGET,
            signature = %entry.signature,
            "a built transaction was never sent and its blockhash has aged out"
        );
        inputs.states.forget_unsent(|held| held.signature == entry.signature);
    }

    let mut touched: Vec<i64> = Vec::new();
    if !sent.is_empty() {
        let signatures: Vec<&str> = sent.iter().map(|entry| entry.signature.as_str()).collect();
        let readings = inputs.client.statuses(&signatures).await?;
        for (entry, reading) in sent.iter().zip(readings) {
            let status = reading.status.as_ref();
            let verdict = pending::verdict(status, reading.block_height, entry.expiry_height);
            if let Some(address_id) = settle(inputs, entry, verdict, tip, events).await {
                touched.push(address_id);
            }
            if let Some(status) = status.filter(|status| status.err.is_some()) {
                tracing::info!(
                    target: TARGET,
                    signature = %entry.signature,
                    reason = broadcast::refusal_of(status.err.as_ref()).as_str(),
                    "a transaction this wallet sent landed and failed"
                );
            }
        }
    }

    touched.sort_unstable();
    touched.dedup();
    for address_id in touched {
        inputs.states.persist_sends(address_id).await?;
    }
    Ok(())
}

async fn settle(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    verdict: Verdict,
    tip: Tip,
    events: &dyn EventSink,
) -> Option<i64> {
    match verdict {
        Verdict::Landed { is_settled: false, .. } => None,
        Verdict::Landed { slot, is_failed, is_settled: true } => {
            events
                .emit(WalletEvent::TxDetected(entry.landed_record(slot, tip.slot, is_failed)))
                .await;
            if is_failed && let Some(record) = entry.failed_token_record(slot, tip.slot) {
                events.emit(WalletEvent::TxDetected(record)).await;
            }
            inputs.states.forget(&entry.signature)
        }
        Verdict::InFlight => {
            resend(inputs, entry).await;
            None
        }
        Verdict::Expired => {
            let seen_at = match inputs.clock.now_secs() {
                Ok(secs) => Some(secs),
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        %error,
                        signature = %entry.signature,
                        "the system clock is unreadable, so this record is left for the store to \
                         time"
                    );
                    None
                }
            };
            events.emit(WalletEvent::TxDetected(entry.expired_record(seen_at))).await;
            tracing::info!(
                target: TARGET,
                signature = %entry.signature,
                "a transaction this wallet sent expired without landing"
            );
            inputs.states.forget(&entry.signature)
        }
    }
}

/// Skips preflight, because a node that has seen the transaction would refuse one that's
/// doing fine.
async fn resend(inputs: &PassInputs<'_>, entry: &Tracked) {
    let Some(raw) = entry.raw_bytes() else {
        tracing::warn!(
            target: TARGET,
            signature = %entry.signature,
            "a tracked send's bytes are unreadable and cannot be resent"
        );
        return;
    };
    match broadcast::deliver(inputs.client, &raw, &entry.signature, Attempt::Rebroadcast).await {
        Ok(_) => tracing::debug!(
            target: TARGET,
            signature = %entry.signature,
            "resent a transaction that has not landed yet"
        ),
        Err(error) => tracing::debug!(
            target: TARGET,
            signature = %entry.signature,
            %error,
            "a resend was not accepted; the next pass tries again"
        ),
    }
}

struct Target<'a> {
    entry: &'a Watched,
    token: Option<SolanaToken>,
    account: String,
}

/// A node lists a signature only under the accounts its transaction names, so token
/// accounts are walked beside the owner.
///
/// One the owner doesn't hold is skipped once read through, since the instruction that
/// creates it names the owner.
fn targets<'a>(
    inputs: &PassInputs<'_>,
    watched: &'a [Watched],
    holdings: &[Holdings],
) -> Vec<Target<'a>> {
    let mut targets = Vec::new();
    for (entry, holdings) in watched.iter().zip(holdings) {
        for (token, account) in entry.accounts(inputs.tokens) {
            let should_walk = token.is_none_or(|token| {
                let is_held = holdings
                    .tokens
                    .iter()
                    .any(|holding| holding.token == token && holding.balance.is_some());
                is_held || !inputs.states.scan(entry.address_id, Some(token)).is_complete()
            });
            if should_walk {
                targets.push(Target { entry, token, account: account.to_string() });
            }
        }
    }
    targets
}

async fn walk(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    holdings: &[Holdings],
    tip: Tip,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    let targets = targets(inputs, watched, holdings);
    let mut walks: Vec<Walk> = targets
        .iter()
        .map(|target| {
            let cursor = inputs.states.scan(target.entry.address_id, target.token);
            Walk::new(cursor, inputs.config, tip.slot)
        })
        .collect();
    let mut can_ask_archive = inputs.states.can_ask_archive(inputs.clock);

    loop {
        let (asking, requests) = next_pages(&targets, &mut walks, Source::Any);
        let mut has_asked = !requests.is_empty();
        if has_asked {
            let pages = inputs.client.signature_pages(&requests, Source::Any).await?;
            for (walk, page) in asking.into_iter().zip(pages) {
                walk.accept(page);
            }
        }

        // Once a pass, after the ordinary pages, so a walk that just ran off a pruned ledger goes
        // on in the same round. Together the pages list no more rows than `emit_records` reads.
        let (asking, mut requests) = next_pages(&targets, &mut walks, Source::Archive);
        if can_ask_archive && !requests.is_empty() {
            can_ask_archive = false;
            has_asked = true;
            requests.truncate(ARCHIVE_READS_PER_PASS);
            let asked = requests.len();
            for (index, (_, page)) in requests.iter_mut().enumerate() {
                let share = ARCHIVE_READS_PER_PASS / asked
                    + usize::from(index < ARCHIVE_READS_PER_PASS % asked);
                let share = u32::try_from(share).expect("a share is at most the read budget");
                page.limit = page.limit.min(share);
            }
            match inputs.client.signature_pages(&requests, Source::Archive).await {
                Ok(pages) => {
                    for (walk, page) in asking.into_iter().zip(pages) {
                        walk.accept(page);
                    }
                }
                Err(error) => pause_archive(inputs, &error),
            }
        }
        if !has_asked {
            break;
        }
        events.try_emit(WalletEvent::SyncProgress(progress(inputs, watched, tip)));
        if deadline.is_expired(inputs.clock) {
            break;
        }
    }

    let found = interleave(&walks);
    let is_archived = |signature: &str| walks.iter().any(|walk| walk.is_archived(signature));
    let Emitted { dealt_with, unserved } =
        emit_records(inputs, watched, &found, is_archived, tip, deadline, events).await?;

    // An address's targets are adjacent, so `dedup` leaves one write per address.
    let mut moved: Vec<i64> = Vec::new();
    for (target, walk) in targets.iter().zip(walks) {
        let rows = walk.rows();
        let count =
            rows.iter().take_while(|row| dealt_with.contains(row.signature.as_str())).count();
        let is_next_unserved =
            rows.get(count).is_some_and(|row| unserved.contains(row.signature.as_str()));
        let cursor = walk.finish(count, is_next_unserved);
        let address_id = target.entry.address_id;
        if inputs.states.scan(address_id, target.token) != cursor {
            inputs.states.set_scan(address_id, target.token, cursor);
            moved.push(address_id);
        }
    }
    moved.dedup();
    for address_id in moved {
        inputs.states.persist_scan(address_id).await?;
    }
    Ok(())
}

fn next_pages<'t, 'w>(
    targets: &'t [Target<'_>],
    walks: &'w mut [Walk],
    source: Source,
) -> (Vec<&'w mut Walk>, Vec<(&'t str, PageRequest)>) {
    let mut asking = Vec::new();
    let mut requests = Vec::new();
    for (target, walk) in targets.iter().zip(walks) {
        if let Some(page) = walk.next_page().filter(|page| page.source == source) {
            requests.push((target.account.as_str(), page));
            asking.push(walk);
        }
    }
    (asking, requests)
}

fn pause_archive(inputs: &PassInputs<'_>, error: &SolanaError) {
    tracing::debug!(
        target: TARGET,
        %error,
        "no archive node answered, so older history waits"
    );
    inputs.states.pause_archive(inputs.clock);
}

/// Round-robin, so a pass that runs out of time still moves every walk.
fn interleave(walks: &[Walk]) -> Vec<SignatureRow> {
    let deepest = walks.iter().map(|walk| walk.rows().len()).max().unwrap_or(0);
    let mut seen: HashSet<&str> = HashSet::new();
    let mut found: Vec<SignatureRow> = Vec::new();
    for depth in 0..deepest {
        for walk in walks {
            if let Some(row) = walk.rows().get(depth)
                && seen.insert(row.signature.as_str())
            {
                found.push(row.clone());
            }
        }
    }
    found
}

#[derive(Debug)]
struct Emitted<'a> {
    dealt_with: HashSet<&'a str>,
    /// Listed by an ordinary node, though none has the transaction and no archive read got it.
    unserved: HashSet<&'a str>,
}

/// A missing transaction counts as dealt with only once an archive node lacks it too. A new one
/// may just not be rooted on the node that answered, and an old one is past most nodes' ledgers.
///
/// A transaction past the version cap fails the pass, so no cursor moves past history this
/// build can't read.
async fn emit_records<'a>(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    rows: &'a [SignatureRow],
    is_archived: impl Fn(&str) -> bool,
    tip: Tip,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<Emitted<'a>, SolanaError> {
    let mut dealt_with = HashSet::with_capacity(rows.len());
    let mut unserved = HashSet::new();
    let mut archive_reads = 0;
    for row in rows {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let signature = row.signature.as_str();
        let is_archive_row = is_archived(signature);
        let is_recent = tip.slot.saturating_sub(row.slot) <= UNROOTED_SLOTS;
        let mut found = if is_archive_row {
            None
        } else {
            inputs.client.transaction(signature, Source::Any).await?
        };
        if found.is_none() && (is_archive_row || !is_recent) {
            let archived = if archive_reads < ARCHIVE_READS_PER_PASS
                && inputs.states.can_ask_archive(inputs.clock)
            {
                archive_reads += 1;
                inputs
                    .client
                    .transaction(signature, Source::Archive)
                    .await
                    .inspect_err(|error| pause_archive(inputs, error))
                    .ok()
            } else {
                None
            };
            let Some(archived) = archived else {
                if !is_archive_row {
                    unserved.insert(signature);
                }
                continue;
            };
            found = archived;
        }
        if found.is_none() && is_recent {
            tracing::debug!(
                target: TARGET,
                %signature,
                "the endpoint has not rooted this transaction yet; the next pass asks again"
            );
            continue;
        }
        if let Some(transaction) = found {
            for entry in watched {
                let records = record::of_transaction(
                    &transaction,
                    signature,
                    &entry.address,
                    entry.address_id,
                    inputs.tokens,
                    tip.slot,
                );
                let is_token_only =
                    !records.is_empty() && records.iter().all(|record| record.asset != NATIVE);
                for record in records {
                    events.emit(WalletEvent::TxDetected(record)).await;
                }
                if is_token_only {
                    let txid = TxId::new(CHAIN, signature);
                    let retraction = TxRetraction { address_id: entry.address_id, txid };
                    events.emit(WalletEvent::TxRetracted(retraction)).await;
                }
            }
        } else {
            tracing::debug!(
                target: TARGET,
                %signature,
                "no endpoint keeps this transaction, so it cannot be recorded"
            );
        }
        dealt_with.insert(signature);
    }
    Ok(Emitted { dealt_with, unserved })
}
