use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, HeldSend, SendStage,
    TxDirection, TxOutcome, TxRecord, WalletEvent,
};
use serde_json::Value;

use crate::client::{AccountRoot, HistoryPage, Ledger, TxLookup, Verdict, XrpClient};
use crate::config::{CHAIN, XRP};
use crate::cursor::Cursor;
use crate::error::{XrpError, is_missing_everywhere};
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
}

pub(crate) async fn run(
    client: &XrpClient,
    states: &States,
    watched: &[Watched],
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, XrpError> {
    states.ensure_readable()?;
    let ledger = client.newest_ledger(clock).await?;
    let tip = u64::from(ledger.seq);
    let mut cursors = states.cursors(watched).await?;
    let first = watched.iter().position(|entry| states.is_next(entry.address_id)).unwrap_or(0);
    let mut failure = None;
    let mut accounts = Vec::with_capacity(watched.len());
    // Every balance first, since a history can take many passes.
    for index in (first..watched.len()).chain(0..first) {
        let entry = &watched[index];
        if deadline.is_expired(clock) {
            states.begin_next_at(entry.address_id);
            break;
        }
        let account = match client.account(&entry.address, &ledger).await {
            Ok(account) => account,
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let balance_drops =
            account.as_ref().map(AccountRoot::balance_drops).transpose()?.unwrap_or(0);
        if states.admit_balance(entry.address_id, &ledger, clock.now_secs()?) {
            events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
                address_id: entry.address_id,
                asset: XRP,
                balance: Amount::from(balance_drops),
            }));
        }
        accounts.push((index, account));
    }
    let pass = Pass { client, states, ledger, clock, deadline, events };
    let mut read_count = 0;
    for (index, account) in accounts {
        if deadline.is_expired(clock) {
            break;
        }
        let entry = &watched[index];
        // Moved on before the read, so an address that uses up a pass can't starve the others.
        states.begin_next_at(watched[(index + 1) % watched.len()].address_id);
        let cursor = cursors.remove(&entry.address_id).unwrap_or_default();
        match pass.sync_address(entry, cursor, account).await {
            Ok(is_read) => read_count += usize::from(is_read),
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    let is_complete = read_count == watched.len();
    failure.map_or_else(|| Ok(ChainSyncProgress::at_tip(CHAIN, tip, is_complete)), Err)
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
        | XrpError::Clock(_)
        | XrpError::Internal(_) => false,
    }
}

impl Pass<'_> {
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
            let hash = record.txid.value().to_owned();
            let awaited = states.awaited(entry.address_id, &hash);
            events.emit(WalletEvent::TxDetected(record)).await;
            if let Some(payment) = awaited {
                client.mark_reached(ledger_index(row)?.min(payment.last_ledger));
                states.settle_landed(entry.address_id, &hash).await?;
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
        let Some(HeldSend { payment, stage }) = states.held(entry.address_id) else {
            return Ok(());
        };
        let has_expired = tip > payment.last_ledger;
        let SendStage::Sent(signed) = stage else {
            if has_expired {
                states.release_unsent(&payment);
            }
            return Ok(());
        };
        if states.first_attempts.is_out(&signed.txid) {
            return Ok(());
        }
        let record = |outcome: TxOutcome, fee: Amount| {
            let record = TxRecord::builder(
                XRP,
                entry.address_id,
                signed.txid.clone(),
                TxDirection::Outgoing,
                Amount::from(payment.amount_drops),
            );
            let record = record.counterparty(&payment.to).outcome(outcome).fee(fee).build();
            WalletEvent::TxDetected(record)
        };
        // Its submission may never have got to record it.
        events.emit(record(TxOutcome::Unknown, Amount::from(payment.fee_drops))).await;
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
                return states.settle_landed(entry.address_id, hash).await;
            }
            // The history says how it ended, once a server that keeps those ledgers is asked.
            Verdict::Unknown => {
                client.mark_reached(payment.last_ledger);
                return states.settle(entry.address_id).await;
            }
            Verdict::NeverApplied => {}
        }
        events.emit(record(TxOutcome::Failed, Amount::ZERO)).await;
        states.settle(entry.address_id).await
    }
}
