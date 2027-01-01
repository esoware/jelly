use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, HeldReason, HeldSend,
    SendStage, TxDirection, TxOutcome, TxRecord, WalletEvent,
};

use crate::client::{AccountRoot, DELETION_SEQUENCE_GAP, Ledger, TxLookup, XrpClient};
use crate::config::{CHAIN, XRP};
use crate::cursor::Cursor;
use crate::error::XrpError;
use crate::record::{self, ledger_index};
use crate::state::States;
use crate::watched::Watched;

const PAGES_PER_PASS: usize = 3;

struct Pass<'a> {
    client: &'a XrpClient,
    states: &'a States,
    ledger: Ledger,
    clock: &'a dyn Clock,
    deadline: Deadline,
    events: &'a dyn EventSink,
    is_behind: bool,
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
    let mut pass = Pass { client, states, ledger, clock, deadline, events, is_behind: false };
    let start = states.begin_pass().checked_rem(watched.len()).unwrap_or(0);
    let (left_out, reached) = watched.split_at(start);
    // Every balance comes before the histories, which can take many passes.
    let half = clock.deadline_in(deadline.remaining(clock) / 2);
    let mut accounts = Vec::new();
    let mut failure = None;
    for entry in reached.iter().chain(left_out) {
        if half.is_expired(clock) || failure.as_ref().is_some_and(is_down) {
            break;
        }
        match pass.account(entry).await {
            Ok(account) => accounts.push((entry, account)),
            Err(error) => failure = Some(error),
        }
    }
    let mut is_complete = accounts.len() == watched.len();
    let address_ids: Vec<i64> = accounts.iter().map(|(entry, _)| entry.address_id).collect();
    let mut cursors = match states.cursors(&address_ids).await {
        Ok(cursors) => cursors,
        Err(error) => return Err(failure.unwrap_or(error)),
    };
    for (entry, account) in accounts {
        let cursor = cursors.remove(&entry.address_id).unwrap_or_default();
        match pass.sync_address(entry, account, cursor).await {
            Ok(is_read) => is_complete &= is_read,
            Err(error) if is_down(&error) => return Err(failure.unwrap_or(error)),
            Err(error) => failure = failure.or(Some(error)),
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let is_behind = pass.is_behind;
    Ok(ChainSyncProgress { is_behind, ..ChainSyncProgress::at_tip(CHAIN, tip, is_complete) })
}

/// No server answered, so asking about another address can only take as long again.
fn is_down(error: &XrpError) -> bool {
    matches!(error, XrpError::Net(error) if !error.has_answer())
}

impl Pass<'_> {
    async fn account(&self, entry: &Watched) -> Result<Option<AccountRoot>, XrpError> {
        let Self { client, states, ref ledger, clock, events, .. } = *self;
        let account = client.account(&entry.address, ledger).await?;
        let (balance_drops, reserve_drops) = match &account {
            Some(account) => (account.balance_drops()?, account.reserve_drops(ledger)?),
            None => (0, 0),
        };
        if states.admit_balance(entry.address_id, ledger, clock.now_secs()?) {
            let balance = BalanceUpdate::new(entry.address_id, XRP, Amount::from(balance_drops))
                .holding(HeldReason::Reserve, Amount::from(reserve_drops));
            events.try_emit(WalletEvent::BalanceChanged(balance));
        }
        Ok(account)
    }

    async fn sync_address(
        &mut self,
        entry: &Watched,
        account: Option<AccountRoot>,
        mut cursor: Cursor,
    ) -> Result<bool, XrpError> {
        let Self { client, states, ref ledger, clock, deadline, events, .. } = *self;
        if cursor.is_disproved_by(ledger.seq) {
            cursor = Cursor::default();
        }
        let followed_up = self.follow_up(entry, account.as_ref()).await;
        let is_absent = account.is_none();
        let last_change = if let Some(account) = account {
            states.absent.lock().remove(&entry.address_id);
            account.previous_txn_lgr_seq
        } else {
            // A new account's sequence is its ledger's, so it can't be deleted for 256 ledgers.
            let absent_at = states.absent.lock().get(&entry.address_id).copied();
            absent_at.filter(|seq| ledger.seq.saturating_sub(*seq) < DELETION_SEQUENCE_GAP)
        };
        if last_change.is_some_and(|last_change| cursor.has_read_through(last_change)) {
            return followed_up.map(|()| true);
        }
        let start = *cursor.range(ledger.seq).start();
        let mut has_start = true;
        for _ in 0..PAGES_PER_PASS {
            if deadline.is_expired(clock) || cursor.is_past(ledger.seq) {
                break;
            }
            let (first_ledger, last_ledger) = cursor.range(ledger.seq).into_inner();
            let page =
                client.history(&entry.address, first_ledger, last_ledger, cursor.marker()).await?;
            if page.first_ledger > first_ledger {
                // The stored cursor stays where it is, for a server that keeps the ledgers before.
                let recent = states.recent.lock();
                cursor = recent
                    .get(&entry.address_id)
                    .filter(|recent| *recent.range(ledger.seq).start() >= page.first_ledger)
                    .map_or_else(|| Cursor::from_ledger(page.first_ledger), Cursor::clone);
                has_start = false;
                continue;
            }
            let reached_ledger = page.rows.last().map(ledger_index).transpose()?;
            cursor.mark_read(page.marker, reached_ledger, ledger.seq)?;
            for row in &page.rows {
                let Some(record) = record::of_transaction(row, entry, ledger.seq)? else {
                    continue;
                };
                let txid = record.txid.clone();
                events.emit(WalletEvent::TxDetected(record)).await;
                if let Some(HeldSend { payment, .. }) = states.sends.find(&txid) {
                    client.mark_reached(ledger_index(row)?.min(payment.last_ledger));
                    states.sends.settle(&txid).await?;
                }
            }
            if has_start {
                states.advance(entry.address_id, &cursor).await?;
            } else {
                states.recent.lock().insert(entry.address_id, cursor.clone());
            }
            if cursor.has_read_through(ledger.seq) {
                break;
            }
        }
        followed_up?;
        let is_read = has_start && cursor.has_read_through(ledger.seq);
        // Or passes would spin on a server that keeps no older ledgers or repeats its markers.
        if has_start && !is_read && *cursor.range(ledger.seq).start() > start {
            self.is_behind = true;
        }
        if is_absent && is_read {
            states.absent.lock().insert(entry.address_id, ledger.seq);
        }
        Ok(is_read)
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
        // The app may have closed before it recorded the payment.
        let sent = record(TxOutcome::Unknown, Amount::from(payment.fee_drops));
        events.emit(WalletEvent::TxDetected(sent.build())).await;
        let hash = signed.txid.value();
        let lookup = if !has_expired {
            client.tx(hash).await?
        } else if account.is_some_and(|account| account.sequence <= payment.sequence) {
            // Applying uses up the sequence, even with a tec result.
            TxLookup::NotFound
        } else {
            client.applied_row(&payment, hash).await?
        };
        match lookup {
            TxLookup::Validated(row) => {
                // It can land in a ledger validated after this pass read its tip.
                let height = ledger_index(&row)?.min(payment.last_ledger);
                let record = record::of_transaction(&row, entry, tip.max(height))?
                    .ok_or(XrpError::Protocol)?;
                client.mark_reached(height);
                events.emit(WalletEvent::TxDetected(record)).await;
            }
            TxLookup::NotFound if has_expired => {
                let failed = record(TxOutcome::Failed, Amount::ZERO).build();
                events.emit(WalletEvent::TxDetected(failed)).await;
            }
            // The history says how it ended, once a server that keeps those ledgers is asked.
            TxLookup::Unknown if has_expired => client.mark_reached(payment.last_ledger),
            TxLookup::NotFound => {
                let _ = client.submit(&signed.raw, payment.kind).await;
                return Ok(());
            }
            TxLookup::Unknown => return Ok(()),
        }
        states.sends.settle(&signed.txid).await?;
        Ok(())
    }
}
