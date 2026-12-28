use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EndpointLabel, EventSink, HeldSend,
    TxId, TxRetraction, WalletEvent,
};
use jelly_net::NetError;
use solana_pubkey::Pubkey;
use tokio::time::timeout;

use crate::broadcast::{Attempt, Delivery};
use crate::client::{Holdings, SolanaClient, Source, Tip};
use crate::config::{CHAIN, NATIVE, SolanaConfig};
use crate::cursor::{PageRequest, TIP_LAG_SLOTS, Walk};
use crate::error::SolanaError;
use crate::pending::{self, Tracked, Verdict};
use crate::rpc::{SignatureRow, SignatureStatus, TransactionRow};
use crate::state::{States, TokenAccountSeen, Walked};
use crate::token::SolanaToken;
use crate::watched::Watched;
use crate::{broadcast, record};

const TARGET: &str = "jelly::solana::sync";

/// A node missing an older transaction has pruned it.
const UNROOTED_SLOTS: u64 = 1_500;

/// Two nodes behind one name don't share a tip.
const STATE_LAG_SLOTS: u64 = 32;

/// The official endpoint, the only free one with the whole ledger, refuses about the tenth call of
/// a method within ten seconds. A pass starts every eight.
const ARCHIVE_READS_PER_PASS: usize = 5;

const STALLED_AFTER_MILLIS: u64 = 60_000;

/// What one pass leaves for the next.
#[derive(Debug, Default)]
pub(crate) struct PassMemory {
    /// The last tip's slot, and when it was first read.
    tip_slot: Option<(u64, u64)>,
    /// The address to start reading balances at.
    next_balance_id: Option<i64>,
    /// As last read, since a history is walked under the token accounts its owner holds.
    holdings: HashMap<i64, Holdings>,
    /// Where to start listing.
    first_listed: Option<String>,
    read_through: BTreeSet<String>,
}

impl PassMemory {
    /// A node behind the last pass's tip is behind the network, and so is one whose tip has stood
    /// still since.
    fn least_slot(&self, clock: &dyn Clock) -> u64 {
        self.tip_slot.map_or(0, |(slot, since_millis)| {
            let has_stalled =
                clock.elapsed_millis().saturating_sub(since_millis) >= STALLED_AFTER_MILLIS;
            slot.saturating_add(u64::from(has_stalled))
        })
    }

    fn accept(&mut self, tip: Tip, clock: &dyn Clock) {
        if self.tip_slot.is_none_or(|(slot, _)| slot != tip.slot) {
            self.tip_slot = Some((tip.slot, clock.elapsed_millis()));
        }
    }
}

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
    memory: &mut PassMemory,
    watched: &[Watched],
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, SolanaError> {
    inputs.states.persist_dirty().await?;
    let least_slot = memory.least_slot(inputs.clock);
    let tip = inputs.client.tip(least_slot).await?;
    memory.accept(tip, inputs.clock);
    inputs.states.set_block_height(tip.block_height);
    if let Ok(now_secs) = inputs.clock.now_secs() {
        inputs.states.date_sends(tip.block_height, now_secs);
        // The pool settles for a lower one when no endpoint is past the last.
        if tip.slot >= least_slot {
            inputs.states.cap_expiries(tip.block_height, now_secs);
        }
    }

    // Before the balances, which can take several passes. Its failure still leaves them readable.
    let followed_up = if deadline.is_expired(inputs.clock) {
        Ok(())
    } else {
        follow_up(inputs, tip, events).await
    };
    emit_balances(inputs, memory, watched, tip, deadline, events).await?;
    events.try_emit(WalletEvent::SyncProgress(progress(inputs, watched, tip)));
    followed_up?;

    if deadline.is_expired(inputs.clock)
        || !walk(inputs, memory, watched, tip, deadline, events).await?
    {
        return Ok(ChainSyncProgress::at_tip(CHAIN, tip.slot, false));
    }
    Ok(progress(inputs, watched, tip))
}

fn progress(inputs: &PassInputs<'_>, watched: &[Watched], tip: Tip) -> ChainSyncProgress {
    let is_synced =
        watched.iter().all(|entry| inputs.states.is_complete(entry.address_id, inputs.tokens));
    ChainSyncProgress::at_tip(CHAIN, tip.slot, is_synced)
}

/// Reports each batch as it arrives, so one refused later doesn't cost the balances before it.
///
/// Stops at half of the pass, since an endpoint that refuses batches takes thirteen calls an address,
/// and goes on from there in the next.
async fn emit_balances(
    inputs: &PassInputs<'_>,
    memory: &mut PassMemory,
    watched: &[Watched],
    tip: Tip,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    let least_slot = tip.slot.saturating_sub(STATE_LAG_SLOTS);
    let until = inputs.clock.deadline_in(deadline.remaining(inputs.clock) / 2);
    memory.holdings.retain(|id, _| watched.iter().any(|entry| entry.address_id == *id));
    let start = watched.iter().position(|entry| Some(entry.address_id) == memory.next_balance_id);
    let (left_out, reached) = watched.split_at(start.unwrap_or_default());
    let order: Vec<&Watched> = reached.iter().chain(left_out).collect();
    let batch_size = inputs.client.owners_per_batch(inputs.tokens);
    for (index, entries) in order.chunks(batch_size).enumerate() {
        if index > 0 && until.is_expired(inputs.clock) {
            break;
        }
        // Before it reads, so a batch that fails on every pass can't hold up the ones after it.
        let next = order.get((index + 1) * batch_size).unwrap_or(&order[0]);
        memory.next_balance_id = Some(next.address_id);
        let owners: Vec<Pubkey> = entries.iter().map(|entry| entry.owner).collect();
        let mut read = inputs.client.holdings(&owners, inputs.tokens, least_slot).await?;
        for (entry, holdings) in entries.iter().zip(&mut read) {
            let others = inputs.states.other_accounts(entry.address_id, inputs.tokens);
            holdings.others =
                inputs.client.other_holdings(&entry.owner, others, least_slot).await?;
        }
        for (entry, holdings) in entries.iter().zip(read) {
            events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
                entry.address_id,
                NATIVE,
                Amount::from(holdings.lamports),
            )));
            observe_control(inputs, entry, &holdings, least_slot, events).await;
            for holding in &holdings.tokens {
                events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
                    entry.address_id,
                    holding.token.asset(),
                    Amount::from(holdings.total(holding)),
                )));
            }
            memory.holdings.insert(entry.address_id, holdings);
        }
    }
    Ok(())
}

async fn observe_control(
    inputs: &PassInputs<'_>,
    entry: &Watched,
    holdings: &Holdings,
    least_slot: u64,
    events: &dyn EventSink,
) {
    let PassInputs { client, states, clock, .. } = *inputs;
    let second = async {
        client
            .control_from_another(&entry.owner, least_slot, &holdings.endpoint)
            .await
            .inspect_err(|error| {
                tracing::debug!(
                    target: TARGET,
                    address_id = entry.address_id,
                    %error,
                    "no second endpoint said which program owns an account"
                );
            })
            .ok()?
    };
    states.control.observe(entry.address_id, holdings.control, second, clock, events).await;
}

async fn follow_up(
    inputs: &PassInputs<'_>,
    tip: Tip,
    events: &dyn EventSink,
) -> Result<(), SolanaError> {
    let sends = &inputs.states.sends;
    let (sent, unsent): (Vec<HeldSend<Tracked>>, Vec<HeldSend<Tracked>>) =
        sends.followed().into_iter().partition(HeldSend::is_sent);
    let sent: Vec<Tracked> = sent.into_iter().map(|held| held.payment).collect();
    let unsent = unsent.iter().map(|held| &held.payment);
    for entry in unsent.filter(|entry| tip.block_height > entry.expiry_height) {
        tracing::debug!(
            target: TARGET,
            signature = %entry.signature,
            "a built transaction was never sent and its blockhash has aged out"
        );
        sends.release_unsent(|held| held.payment.signature == entry.signature);
    }

    for entry in &sent {
        events.emit(WalletEvent::TxDetected(entry.sent_record())).await;
    }
    let signatures: Vec<&str> = sent.iter().map(|entry| entry.signature.as_str()).collect();
    let least_slot = tip.slot.saturating_sub(STATE_LAG_SLOTS);
    let now_secs = inputs.clock.now_secs().ok();
    // Nobody else may ever answer. By then one endpoint's finalized word is enough, since a payment
    // the others don't know can't land anymore either.
    let is_long_closed = |entry: &Tracked| {
        tip.block_height > entry.expiry_height
            && now_secs.is_some_and(|now_secs| entry.is_long_closed(now_secs))
    };
    let readings = inputs.client.statuses(&signatures, least_slot).await?;
    for (entry, reading) in sent.iter().zip(readings) {
        let status = reading.status.as_ref();
        let verdict = pending::verdict(&reading, tip, entry.expiry_height);
        let verdict = match verdict {
            Verdict::Expired => {
                let first = Some(&reading.endpoint);
                match judge_expired(inputs, entry, least_slot, first).await {
                    None if is_long_closed(entry) => {
                        judge_expired(inputs, entry, least_slot, None).await
                    }
                    judged => judged,
                }
            }
            Verdict::Landed { is_failed: true, is_settled: true, .. } => {
                let second = confirm_failure(inputs, entry, least_slot, &reading.endpoint).await;
                let is_final = status.is_some_and(SignatureStatus::is_final);
                second.or_else(|| (is_final && is_long_closed(entry)).then_some(verdict))
            }
            Verdict::Landed { .. } | Verdict::InFlight => Some(verdict),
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

/// `None` when no second endpoint can say. A user told that a payment failed pays again, so it takes
/// one to say so.
async fn confirm_failure(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    least_slot: u64,
    first: &EndpointLabel,
) -> Option<Verdict> {
    let second = inputs.client.status_from_another(&entry.signature, least_slot, first).await;
    let status = second
        .inspect_err(|error| {
            tracing::debug!(
                target: TARGET,
                signature = %entry.signature,
                %error,
                "no second endpoint said whether a payment failed"
            );
        })
        .ok()??;
    Some(pending::landed(&status))
}

/// Like [`confirm_failure`], for a send without a status past its window, and without `first` by the
/// word of any one endpoint.
async fn judge_expired(
    inputs: &PassInputs<'_>,
    entry: &Tracked,
    least_slot: u64,
    first: Option<&EndpointLabel>,
) -> Option<Verdict> {
    let log = |error: &SolanaError| {
        tracing::debug!(
            target: TARGET,
            signature = %entry.signature,
            %error,
            "no endpoint listed the payer's signatures for a send past its window"
        );
    };
    let tip = inputs.client.finalized_tip(least_slot, first).await.inspect_err(log).ok()?;
    let through_slot = tip.slot_past(entry.expiry_height)?;
    let listing = inputs.client.listing(entry, tip, through_slot, Source::Any, first).await;
    let verdict = listing.inspect_err(log).ok().and_then(|listing| listing.verdict(entry));
    if verdict.is_some() || !inputs.states.can_ask_archive(inputs.clock) {
        return verdict;
    }
    inputs
        .client
        .listing(entry, tip, through_slot, Source::Archive, first)
        .await
        .inspect_err(|error| {
            // The only archive may be the endpoint left out here, and the walks can still ask it.
            if !matches!(error, SolanaError::Net(NetError::NoEndpoints { .. })) {
                pause_archive(inputs, error);
            }
        })
        .ok()?
        .verdict(entry)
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
    inputs.states.sends.settle(&TxId::new(CHAIN, &entry.signature)).await?;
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
    let attempt = Attempt::Rebroadcast { had_by: &entry.had_by };
    match broadcast::deliver(inputs.client, &raw, &entry.signature, attempt).await {
        Ok(delivery) => {
            if let Delivery::Accepted { endpoint } = delivery {
                inputs.states.set_had_by(&entry.signature, &endpoint);
            }
            tracing::debug!(
                target: TARGET,
                signature = %entry.signature,
                "resent a transaction that has not landed yet"
            );
        }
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
    is_associated: bool,
    is_held: bool,
}

impl Target<'_> {
    fn walked(&self) -> Walked<'_> {
        match self.token {
            None => Walked::Owner,
            Some(token) if self.is_associated => Walked::Associated(token),
            Some(_) => Walked::Other(&self.account),
        }
    }
}

/// A node lists a signature only under the accounts its transaction names, so token
/// accounts are walked beside the owner.
///
/// One the owner doesn't hold is walked only if it was ever open. One that was open until lately is
/// still walked once read through, because a transfer into it named only the account.
fn targets<'a>(
    inputs: &PassInputs<'_>,
    watched: &'a [Watched],
    known: &HashMap<i64, Holdings>,
) -> Vec<Target<'a>> {
    let mut targets = Vec::new();
    for entry in watched {
        // Not held and not read yet look alike, and an account that isn't held counts as closed.
        let Some(holdings) = known.get(&entry.address_id) else { continue };
        for (token, account) in entry.accounts(inputs.tokens) {
            let is_held = token.is_none_or(|token| {
                holdings
                    .tokens
                    .iter()
                    .any(|holding| holding.token == token && holding.balance.is_some())
            });
            let has_unread =
                token.is_some_and(|token| inputs.states.has_unread(entry.address_id, token));
            if is_held || has_unread {
                let account = account.to_string();
                targets.push(Target { entry, token, account, is_associated: true, is_held });
            }
        }
        for other in &holdings.others {
            let is_held = other.balance.is_some();
            let walked = Walked::Other(&other.account);
            if is_held || !inputs.states.scan(entry.address_id, walked).is_complete() {
                let (token, account) = (Some(other.token), other.account.clone());
                targets.push(Target { entry, token, account, is_associated: false, is_held });
            }
        }
    }
    targets
}

/// Answers whether every account was read through, by this pass or by the last one that got to it.
async fn walk(
    inputs: &PassInputs<'_>,
    memory: &mut PassMemory,
    watched: &[Watched],
    tip: Tip,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<bool, SolanaError> {
    for entry in watched {
        inputs.states.set_carried(entry.address_id, inputs.tokens);
    }
    let mut targets = targets(inputs, watched, &memory.holdings);
    let first = memory.first_listed.as_ref();
    let start = targets.iter().position(|target| Some(&target.account) == first);
    targets.rotate_left(start.unwrap_or_default());
    let mut walks: Vec<Walk> = targets
        .iter()
        .map(|target| {
            let cursor = inputs.states.scan(target.entry.address_id, target.walked());
            Walk::new(cursor, inputs.config, tip.slot)
        })
        .collect();
    let listed = list(inputs, memory, &targets, &mut walks, tip, deadline).await;

    let found = interleave(&walks);
    let Emitted { dealt_with, unserved, gone, named, failure } =
        emit_records(inputs, watched, &walks, &found, tip, deadline, events).await;
    if dealt_with.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }

    let mut read_through = BTreeSet::new();
    for (target, walk) in targets.iter().zip(walks) {
        let rows = walk.rows();
        let count =
            rows.iter().take_while(|row| dealt_with.contains(row.signature.as_str())).count();
        let is_next_unserved =
            rows.get(count).is_some_and(|row| unserved.contains(row.signature.as_str()));
        if target.token.is_none()
            && rows[..count].iter().any(|row| gone.contains(row.signature.as_str()))
        {
            inputs.states.uncover(target.entry.address_id);
        }
        let has_looked = walk.has_looked();
        let has_dealt_with_all = has_looked && count == rows.len();
        let cursor = walk.finish(count, is_next_unserved);
        let is_done = has_dealt_with_all && cursor.is_complete();
        if is_done || (!has_looked && memory.read_through.contains(&target.account)) {
            read_through.insert(target.account.clone());
        }
        let address_id = target.entry.address_id;
        if let Some(asset) = target.token.filter(|_| target.is_associated).map(SolanaToken::asset) {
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
        inputs.states.set_scan(address_id, target.walked(), cursor);
    }
    let mut is_read_through =
        read_through.len() == targets.len() && memory.holdings.len() == watched.len();
    memory.read_through = read_through;
    // An account the owner no longer holds shows only in what its transactions name.
    for Named { address_id, token, other } in named {
        let is_new = if let Some(account) = other {
            inputs.states.add_other_account(address_id, token, account)
        } else {
            let is_walked = targets.iter().any(|target| {
                target.entry.address_id == address_id
                    && target.is_associated
                    && target.token == Some(token)
            });
            if !is_walked {
                let seen = Some(TokenAccountSeen::ClosedAt(tip.slot));
                inputs.states.set_token_account(address_id, token.asset(), seen);
            }
            !is_walked
        };
        is_read_through &= !is_new;
    }
    inputs.states.persist_dirty().await?;
    listed?;
    failure.map_or(Ok(is_read_through), Err)
}

/// Takes at most half of what the pass has left, so the rows it finds still get recorded.
///
/// Each batch goes on until its walks are done, since a pass that ran out of time after everyone's
/// first page would never get to a second one.
async fn list(
    inputs: &PassInputs<'_>,
    memory: &mut PassMemory,
    targets: &[Target<'_>],
    walks: &mut [Walk],
    tip: Tip,
    deadline: Deadline,
) -> Result<(), SolanaError> {
    let least_slot = tip.slot.saturating_sub(TIP_LAG_SLOTS);
    let deadline = inputs.clock.deadline_in(deadline.remaining(inputs.clock) / 2);
    let mut can_ask_archive = inputs.states.can_ask_archive(inputs.clock);
    let batch_size = inputs.client.batch_size();
    let mut asked_pages = 0;
    loop {
        let mut has_asked = false;
        for start in (0..targets.len()).step_by(batch_size) {
            let end = targets.len().min(start + batch_size);
            let next = targets.get(end).unwrap_or(&targets[0]).account.as_str();
            let mut asked_here = 0;
            loop {
                let (asking, requests) =
                    next_pages(&targets[start..end], &mut walks[start..end], Source::Any);
                let Some((first, _)) = requests.first() else { break };
                if deadline.is_expired(inputs.clock) {
                    // One page only shows what is new. A batch that got no further than that goes
                    // first in the next pass, unless this one had no time for another.
                    let is_cut_short = asked_here == 0 || (asked_here == 1 && asked_pages > 1);
                    memory.first_listed = Some(if is_cut_short { first } else { next }.to_owned());
                    return Ok(());
                }
                // Before it asks, so a batch that fails on every pass can't hold up the ones after
                // it.
                memory.first_listed = Some(next.to_owned());
                let pages =
                    inputs.client.signature_pages(&requests, least_slot, Source::Any).await?;
                for (walk, page) in asking.into_iter().zip(pages) {
                    walk.accept(page);
                }
                asked_here += 1;
                asked_pages += 1;
                has_asked = true;
            }
        }

        // Once a pass, after the ordinary pages, so a walk that just ran off a pruned ledger goes
        // on in the same round. Together the pages list no more rows than `emit_records` reads.
        let (asking, requests) = next_pages(targets, walks, Source::Archive);
        let (asking, mut requests): (Vec<_>, Vec<_>) = asking
            .into_iter()
            .zip(requests)
            .filter(|(_, (_, page))| {
                let anchor = page.before.as_deref();
                anchor.is_none_or(|anchor| inputs.states.can_ask_for(anchor, inputs.clock))
            })
            .unzip();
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
                    for ((walk, (_, request)), page) in asking.into_iter().zip(&requests).zip(pages)
                    {
                        // One node behind the archive's name can lack what the others have.
                        let is_doubtful = page.has_false_anchor()
                            && request.before.as_deref().is_none_or(|anchor| {
                                !inputs.states.is_null_final(anchor, inputs.clock)
                            });
                        if !is_doubtful {
                            walk.accept(page);
                        }
                    }
                }
                Err(error) => pause_archive(inputs, &error),
            }
        }
        if !has_asked {
            memory.first_listed = None;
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
    /// Dealt with, but only because nobody keeps them.
    gone: HashSet<&'a str>,
    named: Vec<Named>,
    failure: Option<SolanaError>,
}

/// A token account of a watched address, `other` unless it is the associated one.
#[derive(Debug)]
struct Named {
    address_id: i64,
    token: SolanaToken,
    other: Option<String>,
}

enum Served {
    Transaction(Box<TransactionRow>),
    Nowhere,
    NotYet,
    Unanswered,
}

/// A missing transaction counts as dealt with only once an archive node keeps lacking it too. A new
/// one may just not be rooted on the node that answered, and an old one is past most nodes' ledgers.
///
/// No cursor moves past a row that wasn't dealt with, so the rest of its walk waits. A row that can't
/// be read is no reason to stop the other walks, unless one of theirs can't be either, which is what
/// an outage looks like.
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
    let mut waiting: HashSet<&str> = HashSet::new();
    let mut archive_reads = 0;
    for row in rows {
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let signature = row.signature.as_str();
        if waiting.contains(signature) {
            continue;
        }
        let its_walks = || walks.iter().filter(|walk| walk.has_row(signature)).flat_map(Walk::rows);
        let is_archive_row = walks.iter().any(|walk| walk.is_archived(signature));
        let read = read_transaction(inputs, row, is_archive_row, tip, &mut archive_reads);
        // One that outlasts the pass's grace would cost the progress of the rows before it.
        let Ok(served) = timeout(deadline.remaining(inputs.clock), read).await else { break };
        match served {
            // The follow-up says so once a second endpoint does.
            Ok(Served::Transaction(transaction))
                if transaction.has_failed()
                    && inputs.states.sends.is_sent(&TxId::new(CHAIN, signature)) => {}
            Ok(Served::Transaction(transaction)) => {
                emit(inputs, watched, signature, &transaction, tip, events).await;
                emitted.named.extend(named_accounts(inputs, watched, &transaction));
            }
            Ok(Served::Nowhere) => {
                emitted.gone.insert(signature);
                tracing::debug!(
                    target: TARGET,
                    %signature,
                    "no endpoint keeps this transaction, so it cannot be recorded"
                );
            }
            Ok(Served::NotYet) => {
                tracing::debug!(
                    target: TARGET,
                    %signature,
                    "the endpoint has not rooted this transaction yet; the next pass asks again"
                );
                continue;
            }
            Ok(Served::Unanswered) => {
                if is_archive_row {
                    waiting.extend(its_walks().map(|row| row.signature.as_str()));
                } else {
                    emitted.unserved.insert(signature);
                }
                continue;
            }
            Err(error) => {
                if emitted.failure.is_some() {
                    break;
                }
                emitted.failure = Some(error);
                waiting.extend(its_walks().map(|row| row.signature.as_str()));
                continue;
            }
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
    let is_recent = tip.slot.saturating_sub(row.slot) <= UNROOTED_SLOTS;
    if !is_archive_row {
        if let Some(found) = inputs.client.transaction(row, Source::Any).await? {
            return Ok(Served::Transaction(Box::new(found)));
        }
        if is_recent {
            return Ok(Served::NotYet);
        }
    }
    let signature = row.signature.as_str();
    if *archive_reads >= ARCHIVE_READS_PER_PASS
        || !inputs.states.can_ask_archive(inputs.clock)
        || !inputs.states.can_ask_for(signature, inputs.clock)
    {
        return Ok(Served::Unanswered);
    }
    *archive_reads += 1;
    Ok(match inputs.client.transaction(row, Source::Archive).await {
        Ok(Some(found)) => Served::Transaction(Box::new(found)),
        Ok(None) if is_recent => Served::NotYet,
        Ok(None) if inputs.states.is_null_final(signature, inputs.clock) => Served::Nowhere,
        Ok(None) => Served::Unanswered,
        Err(error) => {
            pause_archive(inputs, &error);
            Served::Unanswered
        }
    })
}

/// By address and not by balance, since a transaction can close an account it opened, and an old one's
/// balances leave their owners out.
fn named_accounts(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    transaction: &TransactionRow,
) -> Vec<Named> {
    let keys = &transaction.transaction.message.account_keys;
    let mut named = Vec::new();
    for entry in watched {
        let address_id = entry.address_id;
        for (token, account) in entry.accounts(inputs.tokens) {
            let account = account.to_string();
            if let Some(token) = token
                && keys.iter().any(|key| key.pubkey == account)
            {
                named.push(Named { address_id, token, other: None });
            }
        }
        for (account, mint) in record::owned_token_accounts(transaction, &entry.address) {
            let token = inputs.tokens.iter().find(|token| token.mint().to_string() == mint);
            if let Some(token) = token.copied()
                && token.account_of(&entry.owner).to_string() != account
            {
                named.push(Named { address_id, token, other: Some(account.to_owned()) });
            }
        }
    }
    named
}

async fn emit(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    signature: &str,
    transaction: &TransactionRow,
    tip: Tip,
    events: &dyn EventSink,
) {
    for entry in watched {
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
            events.emit(WalletEvent::TxDetected(record)).await;
        }
        if is_token_only {
            let txid = TxId::new(CHAIN, signature);
            let retraction = TxRetraction { address_id: entry.address_id, txid };
            events.emit(WalletEvent::TxRetracted(retraction)).await;
        }
    }
}
