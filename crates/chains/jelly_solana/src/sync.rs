use std::cmp::Reverse;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EndpointLabel, EventSink,
    HeldReason, HeldSend, TxId, TxRetraction, WalletEvent,
};
use solana_pubkey::Pubkey;
use tokio::time::timeout;

use crate::broadcast::Attempt;
use crate::client::{Holdings, READ_COMMITMENT, SolanaClient, Source, Tip};
use crate::config::{CHAIN, NATIVE, SolanaConfig};
use crate::cursor::{PageRequest, TIP_LAG_SLOTS, Walk};
use crate::error::SolanaError;
use crate::pending::{self, BLOCKHASH_BLOCKS, Tracked, Verdict};
use crate::rpc::{SignatureRow, TransactionRow};
use crate::state::{States, TokenAccountSeen};
use crate::token::SolanaToken;
use crate::watched::Watched;
use crate::{broadcast, record};

const TARGET: &str = "jelly::solana::sync";

/// About ten minutes of slots. A node missing an older transaction has pruned it.
const UNROOTED_SLOTS: u64 = 1_500;

/// The official endpoint, the only free one with the whole ledger, refuses about the tenth call of
/// a method within ten seconds. A pass starts every eight.
const ARCHIVE_READS_PER_PASS: usize = 5;

/// Two nodes behind one name don't share a tip.
const STATE_LAG_SLOTS: u64 = 32;

const STALLED_AFTER_MILLIS: u64 = 60_000;

/// About an hour past the last block that could take a send.
const LONE_WORD_BLOCKS: u64 = 9_000;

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
    let now_millis = inputs.clock.elapsed_millis();
    // Without an answer the next pass takes any tip, since the last one can have been wrong.
    let last_tip = inputs.states.last_tip.lock().take();
    // A node far behind the last tip is behind the network, and so is one whose tip stands still.
    let least_slot = last_tip.map_or(0, |(slot, since_millis)| {
        let has_stalled = now_millis.saturating_sub(since_millis) >= STALLED_AFTER_MILLIS;
        if has_stalled { slot.saturating_add(1) } else { slot.saturating_sub(STATE_LAG_SLOTS) }
    });
    let tip = inputs.client.tip(READ_COMMITMENT, least_slot, None).await?;
    let same_tip = last_tip.filter(|(slot, _)| *slot == tip.slot);
    *inputs.states.last_tip.lock() = same_tip.or(Some((tip.slot, now_millis)));
    inputs.states.set_block_height(tip.block_height);

    let asked = inputs.states.balances_asked.load(Ordering::Relaxed);
    let (later, first) = watched.split_at(asked % watched.len().max(1));
    let watched = [first, later].concat();
    let mut holdings = Vec::with_capacity(watched.len());
    // Its failure waits, since an endpoint that has had enough balance reads still answers others.
    let read = emit_balances(inputs, &watched, tip, &mut holdings, events).await;
    events.try_emit(WalletEvent::SyncProgress(progress(inputs, &watched, tip)));

    if !deadline.is_expired(inputs.clock) {
        // Not under the tip of a node that stopped, which would end a payment that can still land.
        let has_moved = last_tip.is_some_and(|(slot, _)| slot < tip.slot);
        follow_up(inputs, tip, has_moved, events).await?;
    }
    let is_read_through = !deadline.is_expired(inputs.clock)
        && walk(inputs, &watched, &holdings, tip, deadline, events).await?;
    read?;
    Ok(if is_read_through {
        progress(inputs, &watched, tip)
    } else {
        ChainSyncProgress::at_tip(CHAIN, tip.slot, false)
    })
}

fn progress(inputs: &PassInputs<'_>, watched: &[Watched], tip: Tip) -> ChainSyncProgress {
    let is_synced =
        watched.iter().all(|entry| inputs.states.is_complete(entry.address_id, inputs.tokens));
    ChainSyncProgress::at_tip(CHAIN, tip.slot, is_synced)
}

/// Reports each batch as it arrives, so one refused later doesn't cost the balances before it.
async fn emit_balances(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    tip: Tip,
    holdings_by_owner: &mut Vec<Holdings>,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    let least_slot = tip.slot.saturating_sub(STATE_LAG_SLOTS);
    for entries in watched.chunks(inputs.client.owners_per_batch(inputs.tokens)) {
        // Before it asks, so a batch that fails on every pass can't hold up the ones after it.
        inputs.states.balances_asked.fetch_add(entries.len(), Ordering::Relaxed);
        let owners: Vec<Pubkey> = entries.iter().map(|entry| entry.owner).collect();
        let read = inputs.client.holdings(&owners, inputs.tokens, least_slot).await?;
        for (entry, holdings) in entries.iter().zip(&read) {
            events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
                entry.address_id,
                NATIVE,
                Amount::from(holdings.lamports),
            )));
            let others = inputs.states.other_accounts(entry.address_id, inputs.tokens);
            let addresses: Vec<Pubkey> = others.iter().map(|(_, account)| *account).collect();
            let accounts = inputs.client.accounts(&addresses, Some(least_slot)).await?;
            for holding in &holdings.tokens {
                let elsewhere = others
                    .iter()
                    .zip(&accounts)
                    .filter(|((token, _), _)| *token == holding.token)
                    .map(|((token, _), held)| token.balance_elsewhere(&entry.owner, held.as_ref()))
                    .map(u128::from)
                    .sum::<u128>();
                let balance = u128::from(holding.balance.unwrap_or(0)) + elsewhere;
                let asset = holding.token.asset();
                let update =
                    BalanceUpdate::new(entry.address_id, asset, Amount::from_base_units(balance));
                events.try_emit(WalletEvent::BalanceChanged(
                    update.holding(HeldReason::OtherAccount, Amount::from_base_units(elsewhere)),
                ));
            }
        }
        holdings_by_owner.extend(read);
    }
    Ok(())
}

async fn follow_up(
    inputs: &PassInputs<'_>,
    tip: Tip,
    can_cap_expiry: bool,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    let sends = &inputs.states.sends;
    sends.release_unsent(|held| tip.block_height > held.payment.expiry_height);
    let mut sent: Vec<Tracked> =
        sends.followed().into_iter().filter(HeldSend::is_sent).map(|held| held.payment).collect();
    // No blockhash lasts longer, so the endpoint that gave a later one was wrong.
    let latest = tip.block_height.saturating_add(BLOCKHASH_BLOCKS + LONE_WORD_BLOCKS);
    for entry in sent.iter_mut().filter(|entry| can_cap_expiry && entry.expiry_height > latest) {
        entry.expiry_height = latest;
        let txid = TxId::new(CHAIN, &entry.signature);
        sends.update(&txid, entry.clone()).await.map_err(SolanaError::Cursor)?;
    }
    for entry in &sent {
        events.emit(WalletEvent::TxDetected(entry.sent_record())).await;
    }

    let signatures: Vec<&str> = sent.iter().map(|entry| entry.signature.as_str()).collect();
    let readings = inputs.client.statuses(&signatures, tip, None).await?;
    for (entry, reading) in sent.iter().zip(readings) {
        let status = reading.status.as_ref();
        let verdict = match pending::verdict(status, reading.block_height, entry.expiry_height) {
            Verdict::Expired | Verdict::Landed { is_failed: true, is_settled: true, .. } => {
                let mut judged = judge(inputs, entry, tip, Some(&reading.endpoint)).await;
                // One that never answers would keep the send pending for good.
                if judged.is_err()
                    && reading.block_height > entry.expiry_height.saturating_add(LONE_WORD_BLOCKS)
                {
                    judged = judge(inputs, entry, tip, None).await;
                }
                judged.unwrap_or_else(|error| {
                    tracing::debug!(
                        target: TARGET,
                        signature = %entry.signature,
                        %error,
                        "no second endpoint said what became of a send"
                    );
                    None
                })
            }
            verdict @ (Verdict::Landed { .. } | Verdict::InFlight) => Some(verdict),
        };
        if let Some(verdict) = verdict {
            settle(inputs, entry, verdict, tip, events).await?;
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
    Ok(())
}

/// `None` keeps the send followed. A user told that a payment failed pays again, so an endpoint
/// other than `first` has to say so too. An error means that none could.
async fn judge(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    tip: Tip,
    first: Option<&EndpointLabel>,
) -> Result<Option<Verdict>, SolanaError> {
    let second = inputs.client.statuses(&[&entry.signature], tip, first).await?;
    if let Some(status) = second.into_iter().find_map(|reading| reading.status) {
        return Ok(Some(pending::verdict(Some(&status), 0, 0)));
    }
    let listing = inputs.client.listing(entry, tip, Source::Any, first).await;
    let verdict = listing.map(|listing| listing.verdict(entry));
    if matches!(verdict, Ok(Some(_))) || !inputs.states.can_ask_archive(inputs.clock) {
        return verdict;
    }
    // No pause after an error. The only archive can be `first`, and the walks may still ask it.
    let listing = inputs.client.listing(entry, tip, Source::Archive, first).await?;
    Ok(listing.verdict(entry))
}

async fn settle(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    verdict: Verdict,
    tip: Tip,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    match verdict {
        Verdict::Landed { is_settled: false, .. } => return Ok(()),
        Verdict::Landed { slot, is_failed, is_settled: true } => {
            events
                .emit(WalletEvent::TxDetected(entry.landed_record(slot, tip.slot, is_failed)))
                .await;
            if is_failed && let Some(record) = entry.failed_token_record(slot, tip.slot) {
                events.emit(WalletEvent::TxDetected(record)).await;
            }
        }
        Verdict::InFlight => {
            resend(inputs, entry).await;
            return Ok(());
        }
        Verdict::Expired => {
            let seen_at = inputs.clock.now_secs().ok();
            events.emit(WalletEvent::TxDetected(entry.expired_record(seen_at))).await;
            tracing::info!(
                target: TARGET,
                signature = %entry.signature,
                "a transaction this wallet sent expired without landing"
            );
        }
    }
    let settled = inputs.states.sends.settle(&TxId::new(CHAIN, &entry.signature)).await;
    settled.map_err(SolanaError::Cursor)?;
    Ok(())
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
    is_held: bool,
}

/// A node lists a signature only under the accounts its transaction names, so token
/// accounts are walked beside the owner.
///
/// One the owner doesn't hold is walked only if it was ever open. One that was open until lately is
/// still walked once read through, because a transfer into it named only the account.
fn targets<'a>(
    inputs: &PassInputs<'_>,
    watched: &'a [Watched],
    holdings: &[Holdings],
) -> Vec<Target<'a>> {
    let mut targets = Vec::new();
    for (entry, holdings) in watched.iter().zip(holdings) {
        for (token, account) in entry.accounts(inputs.tokens) {
            let is_held = token.is_none_or(|token| {
                holdings
                    .tokens
                    .iter()
                    .any(|holding| holding.token == token && holding.balance.is_some())
            });
            let has_unread = token.is_some_and(|token| {
                inputs.states.token_account(entry.address_id, token.asset()).is_some()
                    || inputs.states.is_token_unread(entry.address_id, token)
            });
            if is_held || has_unread {
                targets.push(Target { entry, token, account: account.to_string(), is_held });
            }
        }
    }
    targets
}

/// Answers whether every account was read through, by this pass or by the last one that got to it.
async fn walk(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    holdings: &[Holdings],
    tip: Tip,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<bool, SolanaError> {
    let mut targets = targets(inputs, watched, holdings);
    let first = inputs.states.first_listed();
    let start = targets.iter().position(|target| Some(&target.account) == first.as_ref());
    targets.rotate_left(start.unwrap_or_default());
    let mut walks: Vec<Walk> = targets
        .iter()
        .map(|target| {
            let cursor = inputs.states.scan(target.entry.address_id, target.token);
            Walk::new(cursor, inputs.config, tip.slot)
        })
        .collect();
    let listed = list(inputs, &targets, &mut walks, tip, deadline).await;

    let found = interleave(&walks);
    let Emitted { dealt_with, unserved, moved, failure } =
        emit_records(inputs, watched, &walks, &found, tip, deadline, events).await;
    if dealt_with.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }

    let read_before = inputs.states.read_through();
    let mut read_through = BTreeSet::new();
    for (target, walk) in targets.iter().zip(walks) {
        let rows = walk.rows();
        let count =
            rows.iter().take_while(|row| dealt_with.contains(row.signature.as_str())).count();
        let is_next_unserved =
            rows.get(count).is_some_and(|row| unserved.contains(row.signature.as_str()));
        let has_looked = walk.has_looked();
        let has_dealt_with_all = has_looked && count == rows.len();
        let cursor = walk.finish(count, is_next_unserved);
        let is_done = has_dealt_with_all && cursor.is_complete();
        if is_done || (!has_looked && read_before.contains(&target.account)) {
            read_through.insert(target.account.clone());
        }
        let address_id = target.entry.address_id;
        if let Some(asset) = target.token.map(SolanaToken::asset) {
            let before = inputs.states.token_account(address_id, asset);
            let after = match before {
                _ if target.is_held => Some(TokenAccountSeen::Open),
                Some(TokenAccountSeen::Open) => Some(TokenAccountSeen::ClosedAt(tip.slot)),
                Some(TokenAccountSeen::ClosedAt(slot))
                    if is_done && tip.slot.saturating_sub(slot) > UNROOTED_SLOTS =>
                {
                    None
                }
                before => before,
            };
            if after != before {
                inputs.states.set_token_account(address_id, asset, after);
            }
        }
        if inputs.states.scan(address_id, target.token) != cursor {
            inputs.states.set_scan(address_id, target.token, cursor);
        }
    }
    let mut is_read_through = read_through.len() == targets.len();
    inputs.states.set_read_through(read_through);
    // An account opened and closed since the last pass shows only in what the owner signed.
    for (address_id, asset) in moved {
        let is_walked = targets.iter().any(|target| {
            target.entry.address_id == address_id
                && target.token.is_some_and(|token| token.asset() == asset)
        });
        if !is_walked {
            let seen = Some(TokenAccountSeen::ClosedAt(tip.slot));
            inputs.states.set_token_account(address_id, asset, seen);
            is_read_through = false;
        }
    }
    inputs.states.persist_dirty().await?;
    listed?;
    failure.map_or(Ok(is_read_through), Err)
}

/// Takes at most half of what the pass has left, so the rows it finds still get recorded.
async fn list(
    inputs: &PassInputs<'_>,
    targets: &[Target<'_>],
    walks: &mut [Walk],
    tip: Tip,
    deadline: Deadline,
) -> Result<(), SolanaError> {
    let least_slot = tip.slot.saturating_sub(TIP_LAG_SLOTS);
    let deadline = inputs.clock.deadline_in(deadline.remaining(inputs.clock) / 2);
    let mut can_ask_archive = inputs.states.can_ask_archive(inputs.clock);
    loop {
        let (mut asking, requests) = next_pages(targets, walks, Source::Any);
        let mut has_asked = !requests.is_empty();
        let batch_size = inputs.client.batch_size();
        let batches = asking.chunks_mut(batch_size).zip(requests.chunks(batch_size));
        for (index, (walks, batch)) in batches.enumerate() {
            if deadline.is_expired(inputs.clock) {
                inputs.states.set_first_listed(Some(batch[0].0));
                return Ok(());
            }
            // Before it asks, so a batch that fails on every pass can't hold up the ones after it.
            let (next, _) = requests.get((index + 1) * batch_size).unwrap_or(&requests[0]);
            inputs.states.set_first_listed(Some(next));
            let pages = inputs.client.signature_pages(batch, least_slot, Source::Any).await?;
            for (walk, page) in walks.iter_mut().zip(pages) {
                walk.accept(page);
            }
        }

        // Once a pass, after the ordinary pages, so a walk that just ran off a pruned ledger goes
        // on in the same round. Together the pages list no more rows than `emit_records` reads.
        let (asking, mut requests) = next_pages(targets, walks, Source::Archive);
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
            match inputs.client.signature_pages(&requests, least_slot, Source::Archive).await {
                Ok(pages) => {
                    for (walk, page) in asking.into_iter().zip(pages) {
                        walk.accept(page);
                    }
                }
                Err(error) => pause_archive(inputs, &error),
            }
        }
        if !has_asked {
            inputs.states.set_first_listed(None);
            return Ok(());
        }
    }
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
        let mut round: Vec<&SignatureRow> = walks
            .iter()
            .filter_map(|walk| walk.rows().get(depth))
            .filter(|row| seen.insert(row.signature.as_str()))
            .collect();
        round.sort_by_key(|row| Reverse(row.slot));
        found.extend(round.into_iter().cloned());
    }
    found
}

#[derive(Debug, Default)]
struct Emitted<'a> {
    dealt_with: HashSet<&'a str>,
    /// Listed by an ordinary node, though none has the transaction and no archive read got it.
    unserved: HashSet<&'a str>,
    moved: Vec<(i64, AssetId)>,
    failure: Option<SolanaError>,
}

enum Served {
    Transaction(Box<TransactionRow>),
    Nowhere,
    NotYet,
    Unanswered,
}

/// A missing transaction counts as dealt with only once an archive node keeps lacking it too. A
/// new one may just not be rooted on the node that answered, and an old one is past most nodes'
/// ledgers.
///
/// A failed read stops its walks there, so no cursor moves past history this build can't read. A
/// second one looks like an outage and stops the pass.
async fn emit_records<'a>(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    walks: &[Walk],
    rows: &'a [SignatureRow],
    tip: Tip,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Emitted<'a> {
    let mut emitted = Emitted::default();
    let mut stopped: HashSet<&str> = HashSet::new();
    let mut archive_reads = 0;
    for row in rows {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let signature = row.signature.as_str();
        if stopped.contains(signature) {
            continue;
        }
        let is_archive_row = walks.iter().any(|walk| walk.is_archived(signature));
        let read = read_transaction(inputs, row, is_archive_row, tip, &mut archive_reads);
        // One that outlasts the pass's grace would cost the progress of the rows before it.
        let Ok(served) = timeout(deadline.remaining(inputs.clock), read).await else { break };
        match served {
            // The follow-up says so once a second endpoint does.
            Ok(Served::Transaction(transaction))
                if transaction.meta.as_ref().is_some_and(|metadata| metadata.err.is_some())
                    && inputs.states.sends.find(&TxId::new(CHAIN, signature)).is_some() => {}
            Ok(Served::Transaction(transaction)) => {
                let moved = emit(inputs, watched, signature, &transaction, tip, events).await;
                emitted.moved.extend(moved);
            }
            Ok(Served::Nowhere) => tracing::debug!(
                target: TARGET,
                %signature,
                "no endpoint keeps this transaction, so it cannot be recorded"
            ),
            Ok(Served::NotYet) => {
                tracing::debug!(
                    target: TARGET,
                    %signature,
                    "the endpoint has not rooted this transaction yet; the next pass asks again"
                );
                continue;
            }
            Ok(Served::Unanswered) => {
                if !is_archive_row {
                    emitted.unserved.insert(signature);
                }
                continue;
            }
            Err(error) if emitted.failure.is_none() => {
                emitted.failure = Some(error);
                let has_row =
                    |walk: &&Walk| walk.rows().iter().any(|row| row.signature == signature);
                let left = walks.iter().filter(has_row).flat_map(Walk::rows);
                stopped.extend(left.map(|row| row.signature.as_str()));
                continue;
            }
            Err(_) => break,
        }
        emitted.dealt_with.insert(signature);
    }
    emitted
}

async fn read_transaction(
    inputs: &PassInputs<'_>,
    row: &SignatureRow,
    is_archive_row: bool,
    tip: Tip,
    archive_reads: &mut usize,
) -> Result<Served, SolanaError> {
    let signature = row.signature.as_str();
    let is_recent = tip.slot.saturating_sub(row.slot) <= UNROOTED_SLOTS;
    if !is_archive_row {
        if let Some(found) = inputs.client.transaction(row, Source::Any).await? {
            return Ok(Served::Transaction(Box::new(found)));
        }
        if is_recent {
            return Ok(Served::NotYet);
        }
    }
    if *archive_reads >= ARCHIVE_READS_PER_PASS || !inputs.states.can_ask_archive(inputs.clock) {
        return Ok(Served::Unanswered);
    }
    *archive_reads += 1;
    Ok(match inputs.client.transaction(row, Source::Archive).await {
        Ok(Some(found)) => Served::Transaction(Box::new(found)),
        Ok(None) if is_recent => Served::NotYet,
        Ok(None) if inputs.states.is_gone(signature, inputs.clock) => Served::Nowhere,
        Ok(None) => Served::Unanswered,
        Err(error) => {
            pause_archive(inputs, &error);
            Served::Unanswered
        }
    })
}

async fn emit(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    signature: &str,
    transaction: &TransactionRow,
    tip: Tip,
    events: &dyn EventSink,
) -> Vec<(i64, AssetId)> {
    let mut moved = Vec::new();
    for entry in watched {
        // No public endpoint lists the token accounts of an owner.
        for (account, mint) in record::opened_token_accounts(transaction, &entry.address) {
            let token = inputs.tokens.iter().find(|token| token.mint().to_string() == mint);
            if let Some(token) = token
                && token.account_of(&entry.owner).to_string() != account
            {
                inputs.states.add_other_account(entry.address_id, *token, account);
            }
        }
        let records = record::of_transaction(
            transaction,
            signature,
            &entry.address,
            entry.address_id,
            inputs.tokens,
            tip.slot,
        );
        let is_token_only =
            !records.is_empty() && records.iter().all(|record| record.asset != NATIVE);
        for record in records {
            if record.asset != NATIVE {
                moved.push((entry.address_id, record.asset));
            }
            events.emit(WalletEvent::TxDetected(record)).await;
        }
        if is_token_only {
            let txid = TxId::new(CHAIN, signature);
            let retraction = TxRetraction { address_id: entry.address_id, txid };
            events.emit(WalletEvent::TxRetracted(retraction)).await;
        }
    }
    moved
}
