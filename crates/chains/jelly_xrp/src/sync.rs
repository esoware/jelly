use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};

use jelly_core::{
    AddressControl, Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink,
    HeldReason, HeldSend, SendStage, TxDirection, TxOutcome, TxRecord, TxSource, WalletEvent,
};
use serde_json::Value;
use tokio::time::timeout;

use crate::client::{AccountRoot, HistoryPage, Ledger, TxLookup, Verdict, XrpClient};
use crate::config::{CHAIN, XRP};
use crate::cursor::Cursor;
use crate::error::{XrpError, is_missing_everywhere};
use crate::record::{self, ledger_index};
use crate::state::States;
use crate::watched::Watched;

const TARGET: &str = "jelly::xrp::sync";

const PAGES_PER_PASS: usize = 3;

struct Pass<'a> {
    client: &'a XrpClient,
    states: &'a States,
    watched: &'a [Watched],
    ledger: Ledger,
    clock: &'a dyn Clock,
    deadline: Deadline,
    events: &'a dyn EventSink,
}

pub(crate) async fn run(
    client: &XrpClient,
    states: &States,
    watched: &[Watched],
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, XrpError> {
    states.sends.ensure_readable()?;
    let ledger = client.newest_ledger(clock).await?;
    let tip = u64::from(ledger.seq);
    let budget = deadline.remaining(clock);
    let quarter = clock.deadline_in(budget / 4);
    let half = clock.deadline_in(budget / 2);
    let three_quarters = clock.deadline_in(budget / 4 * 3);
    let mut cursors = states.cursors(watched).await?;
    let mut pass = Pass { client, states, watched, ledger, clock, deadline: half, events };
    let mut failure = None;
    let mut read_count = 0;
    let mut done = BTreeSet::new();
    let is_shared = watched.len() > 1;
    // Payments in flight first, since they hold money. None starts after a quarter of the pass or
    // goes on after three, so a slow address can't use up every pass. A lone address needs no share.
    for index in (0..watched.len())
        .filter(|index| is_shared && states.sends.is_held(watched[*index].address_id))
    {
        if quarter.is_expired(clock) {
            break;
        }
        done.insert(index);
        let entry = &watched[index];
        let cursor = cursors.remove(&entry.address_id).unwrap_or_default();
        let reading = async {
            let account = pass.account(entry).await?;
            pass.sync_address(entry, cursor, account).await
        };
        match timeout(three_quarters.remaining(clock), reading).await {
            Ok(Ok(is_read)) => read_count += usize::from(is_read),
            Ok(Err(error)) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Ok(Err(error @ XrpError::Net(_))) => {
                failure.get_or_insert(error);
                break;
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        }
    }
    pass.deadline = deadline;
    // Then the balances until half of the pass, since a history can take many passes. Both loops
    // move on before a read, so an address that ends the pass isn't the first of the next one.
    let mut accounts = BTreeMap::new();
    for index in from_next(watched, &states.next_balance).filter(|index| !done.contains(index)) {
        if deadline.is_expired(clock) || (half.is_expired(clock) && !accounts.is_empty()) {
            break;
        }
        move_past(watched, index, &states.next_balance);
        let account = match pass.account(&watched[index]).await {
            Ok(account) => Some(account),
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
                None
            }
            Err(error @ XrpError::Net(_)) if !accounts.is_empty() => {
                failure.get_or_insert(error);
                accounts.insert(index, None);
                break;
            }
            Err(error) => return Err(error),
        };
        accounts.insert(index, account);
    }
    let mut is_first = true;
    for index in from_next(watched, &states.next_history).filter(|index| !done.contains(index)) {
        if deadline.is_expired(clock) {
            break;
        }
        move_past(watched, index, &states.next_history);
        let entry = &watched[index];
        let cursor = cursors.remove(&entry.address_id).unwrap_or_default();
        let had_its_chance = is_first && accounts.contains_key(&index);
        let account = match accounts.remove(&index) {
            Some(Some(account)) => Ok(account),
            Some(None) => continue,
            None => pass.account(entry).await,
        };
        let read = match account {
            Ok(account) => pass.sync_address(entry, cursor, account).await,
            Err(error) => Err(error),
        };
        match read {
            Ok(false) if deadline.is_expired(clock) && !had_its_chance => {
                // It started too late to get far, and could in every pass.
                states.next_history.store(entry.address_id, Ordering::Relaxed);
                if is_first {
                    states.next_balance.store(entry.address_id, Ordering::Relaxed);
                }
            }
            Ok(is_read) => read_count += usize::from(is_read),
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
        is_first = false;
    }
    let is_complete = read_count == watched.len();
    failure.map_or_else(|| Ok(ChainSyncProgress::at_tip(CHAIN, tip, is_complete)), Err)
}

fn from_next(watched: &[Watched], next: &AtomicI64) -> impl Iterator<Item = usize> + use<> {
    let next = next.load(Ordering::Relaxed);
    let first = watched.iter().position(|entry| entry.address_id == next).unwrap_or(0);
    (first..watched.len()).chain(0..first)
}

fn move_past(watched: &[Watched], index: usize, next: &AtomicI64) {
    next.store(watched[(index + 1) % watched.len()].address_id, Ordering::Relaxed);
}

/// The server answered, so it can still answer something else.
fn is_answer(error: &XrpError) -> bool {
    match error {
        XrpError::Net(error) => error.has_answer(),
        XrpError::Protocol => true,
        XrpError::Invalid(_)
        | XrpError::Expired
        | XrpError::Busy
        | XrpError::Funds { .. }
        | XrpError::Reserve { .. }
        | XrpError::FeeBelowMinimum { .. }
        | XrpError::FeeAboveMaximum
        | XrpError::Key(_)
        | XrpError::Storage(_)
        | XrpError::Sends(_)
        | XrpError::Clock(_)
        | XrpError::Internal(_) => false,
    }
}

impl Pass<'_> {
    /// `None` for an account the ledger doesn't have, whose balance is zero.
    async fn account(&self, entry: &Watched) -> Result<Option<AccountRoot>, XrpError> {
        let Self { client, states, ref ledger, clock, events, .. } = *self;
        let account = client.account(&entry.address, ledger).await?;
        let balance_drops =
            account.as_ref().map(AccountRoot::balance_drops).transpose()?.unwrap_or(0);
        if states.admit_balance(entry.address_id, ledger, clock.now_secs()?) {
            // The build refuses an account whose reserve makes no sense.
            let reserve_drops = account
                .as_ref()
                .and_then(|account| account.reserve_drops(ledger).ok())
                .unwrap_or(0);
            let balance = Amount::from(balance_drops);
            events.try_emit(WalletEvent::BalanceChanged(
                BalanceUpdate::new(entry.address_id, XRP, balance)
                    .holding(HeldReason::Reserve, Amount::from(reserve_drops)),
            ));
            self.observe_control(entry, account.as_ref()).await;
        }
        Ok(account)
    }

    async fn observe_control(&self, entry: &Watched, account: Option<&AccountRoot>) {
        let Self { client, states, watched, ref ledger, clock, events, .. } = *self;
        let is_own = |key: &str| watched.iter().any(|own| own.address == key);
        // An account is made with its own key alone.
        let control = |account: Option<&AccountRoot>| {
            account.map_or(AddressControl::Sole, |account| account.control(is_own))
        };
        let agreed = async {
            let [first, second] = client
                .account_on_two(&entry.address, ledger)
                .await
                .inspect_err(|error| {
                    tracing::debug!(
                        target: TARGET,
                        address_id = entry.address_id,
                        %error,
                        "no two servers said whose keys an account has"
                    );
                })
                .ok()??;
            let first = control(first.as_ref());
            (first == control(second.as_ref())).then_some(first)
        };
        states.control.observe(entry.address_id, control(account), agreed, clock, events).await;
    }

    async fn sync_address(
        &self,
        entry: &Watched,
        mut cursor: Cursor,
        account: Option<AccountRoot>,
    ) -> Result<bool, XrpError> {
        let Self { states, ref ledger, .. } = *self;
        if cursor.is_disproved_by(ledger.seq) {
            cursor = Cursor::default();
        }
        let followed_up = self.follow_up(entry, account.as_ref()).await;
        let previous_ledger = account.and_then(|account| account.previous_ledger);
        if cursor.skip_unchanged(previous_ledger, ledger.seq) {
            states.advance(entry.address_id, &cursor).await?;
        }
        if let Some(page) = self.walk(entry, &mut cursor, true).await? {
            self.walk_recent(entry, &page).await?;
        }
        followed_up?;
        Ok(cursor.has_read_through(ledger.seq))
    }

    /// Reads on from `cursor`, and stops at a page that begins too late to follow it.
    async fn walk(
        &self,
        entry: &Watched,
        cursor: &mut Cursor,
        is_stored: bool,
    ) -> Result<Option<HistoryPage>, XrpError> {
        let Self { client, states, ref ledger, clock, deadline, .. } = *self;
        for _ in 0..PAGES_PER_PASS {
            if deadline.is_expired(clock) || cursor.is_past(ledger.seq) {
                break;
            }
            let (first_ledger, last_ledger) = cursor.range(ledger.seq);
            let listed =
                client.history(&entry.address, first_ledger, last_ledger, cursor.marker()).await;
            let page = match listed {
                Err(XrpError::Net(error)) if is_missing_everywhere(&error) => break,
                listed => listed?,
            };
            if page.first_ledger > first_ledger {
                return Ok(Some(page));
            }
            let reached_ledger = page.rows.last().map(ledger_index).transpose()?;
            cursor.mark_read(page.marker, reached_ledger, ledger.seq)?;
            self.report(entry, &page.rows).await?;
            if is_stored {
                states.advance(entry.address_id, cursor).await?;
            }
            if cursor.has_read_through(ledger.seq) {
                break;
            }
        }
        Ok(None)
    }

    /// The stored cursor stays where it is, for a server that keeps the ledgers before `page`.
    async fn walk_recent(&self, entry: &Watched, page: &HistoryPage) -> Result<(), XrpError> {
        let Self { states, ref ledger, .. } = *self;
        let address_id = entry.address_id;
        let mut cursor = states
            .take_recent(address_id)
            .filter(|cursor| {
                cursor.range(ledger.seq).0 >= page.first_ledger
                    && !cursor.is_disproved_by(ledger.seq)
            })
            .unwrap_or_else(|| Cursor::from_ledger(page.first_ledger));
        if page.marker.is_some() {
            self.walk(entry, &mut cursor, false).await?;
        } else {
            let (first_unread, _) = cursor.range(ledger.seq);
            let mut unread = Vec::new();
            for row in &page.rows {
                if ledger_index(row)? >= first_unread {
                    unread.push(row);
                }
            }
            self.report(entry, unread).await?;
            cursor = Cursor::from_ledger(ledger.seq.checked_add(1).ok_or(XrpError::Protocol)?);
        }
        states.keep_recent(address_id, cursor);
        Ok(())
    }

    async fn report(
        &self,
        entry: &Watched,
        rows: impl IntoIterator<Item = &Value>,
    ) -> Result<(), XrpError> {
        let Self { client, states, ref ledger, events, .. } = *self;
        for row in rows {
            let Some(record) = record::of_transaction(row, entry, ledger.seq)? else {
                continue;
            };
            let txid = record.txid.clone();
            events.emit(WalletEvent::TxDetected(record)).await;
            // The account a payment goes to lists it too.
            let held = states.sends.at(entry.address_id).into_iter();
            for HeldSend { payment, stage } in held {
                if matches!(stage, SendStage::Sent(signed) if signed.txid == txid) {
                    client.mark_reached(ledger_index(row)?.min(payment.last_ledger));
                    states.sends.settle(&txid).await?;
                }
            }
        }
        Ok(())
    }

    async fn follow_up(
        &self,
        entry: &Watched,
        account: Option<&AccountRoot>,
    ) -> Result<(), XrpError> {
        let Self { client, states, ref ledger, events, .. } = *self;
        let tip = ledger.seq;
        let Some(HeldSend { payment, stage }) = states.sends.followed_at(entry.address_id).pop()
        else {
            return Ok(());
        };
        let has_expired = tip > payment.last_ledger;
        let SendStage::Sent(signed) = stage else {
            if has_expired {
                states.sends.release_unsent(|held| held.payment == payment);
            }
            return Ok(());
        };
        let record = |outcome: TxOutcome, fee: Amount| {
            TxRecord::builder(
                XRP,
                entry.address_id,
                signed.txid.clone(),
                TxDirection::Outgoing,
                Amount::from(payment.amount_drops),
            )
            .counterparty(&payment.to)
            .outcome(outcome)
            .fee(fee)
        };
        // Its submission may never have got to record it.
        let sent = record(TxOutcome::Unknown, Amount::from(payment.fee_drops));
        events.emit(WalletEvent::TxDetected(sent.source(TxSource::Broadcast).build())).await;
        let hash = signed.txid.value();
        let verdict = if !has_expired {
            match client.tx(hash).await? {
                TxLookup::Validated(row) => Verdict::Applied(row),
                TxLookup::NotFound => {
                    let _ = client.submit(&signed.raw, payment.kind).await;
                    return Ok(());
                }
                TxLookup::Unvalidated => return Ok(()),
            }
        } else if account.is_some_and(|account| account.sequence <= payment.sequence) {
            // Applying uses up the sequence, even with a tec result.
            Verdict::NeverApplied
        } else {
            client.verdict(&payment, hash).await?
        };
        match verdict {
            Verdict::Applied(row) => {
                // It can land in a ledger validated after this pass read its tip.
                let height = ledger_index(&row)?.min(payment.last_ledger);
                let record = record::of_transaction(&row, entry, tip.max(height))?
                    .ok_or(XrpError::Protocol)?;
                client.mark_reached(height);
                events.emit(WalletEvent::TxDetected(record)).await;
                states.sends.settle(&signed.txid).await?;
                return Ok(());
            }
            // The history says how it ended, once a server that keeps those ledgers is asked.
            Verdict::Unknown => {
                client.mark_reached(payment.last_ledger);
                states.sends.settle(&signed.txid).await?;
                return Ok(());
            }
            Verdict::NeverApplied => {}
        }
        let failed = record(TxOutcome::Failed, Amount::ZERO).build();
        events.emit(WalletEvent::TxDetected(failed)).await;
        states.sends.settle(&signed.txid).await?;
        Ok(())
    }
}
