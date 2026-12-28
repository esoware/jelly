use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, FailureKind, HeldSend,
    SendStage, TxDirection, TxOutcome, TxRecord, WalletEvent,
};
use jelly_net::NetError;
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
    let pass = Pass { client, states, ledger, clock, deadline, events };
    let mut is_complete = true;
    let mut failure = None;
    let start = states.begin_pass().checked_rem(watched.len()).unwrap_or(0);
    let (left_out, reached) = watched.split_at(start);
    for entry in reached.iter().chain(left_out) {
        if deadline.is_expired(clock) {
            is_complete = false;
            break;
        }
        match pass.sync_address(entry).await {
            Ok(is_read) => is_complete &= is_read,
            Err(error) => {
                // An endpoint that only lacks this history can still serve the other addresses.
                let has_answered = matches!(
                    &error,
                    XrpError::Net(NetError::AllFailed { attempts, .. })
                        if attempts.iter().any(|attempt| attempt.kind == FailureKind::MissingData)
                );
                let is_unreached =
                    !has_answered && matches!(&error, XrpError::Net(net) if net.is_unsent());
                failure = failure.or(Some(error));
                if is_unreached {
                    break;
                }
            }
        }
    }
    failure.map_or_else(|| Ok(ChainSyncProgress::at_tip(CHAIN, tip, is_complete)), Err)
}

impl Pass<'_> {
    async fn sync_address(&self, entry: &Watched) -> Result<bool, XrpError> {
        let Self { client, states, ref ledger, clock, events, .. } = *self;
        let account = client.account(&entry.address, ledger).await?;
        let balance_drops =
            account.as_ref().map(AccountRoot::balance_drops).transpose()?.unwrap_or(0);
        if states.admit_balance(entry.address_id, ledger, clock.now_secs()?) {
            events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
                address_id: entry.address_id,
                asset: XRP,
                balance: Amount::from(balance_drops),
            }));
        }
        let mut cursor = states.cursor(entry.address_id).await?;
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
            .filter(|cursor| cursor.range(ledger.seq).0 >= page.first_ledger)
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
                states.release(entry.address_id);
            }
            return Ok(());
        };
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
        let expired = TxRecord::builder(
            XRP,
            entry.address_id,
            signed.txid,
            TxDirection::Outgoing,
            Amount::from(payment.amount_drops),
        )
        .counterparty(&payment.to)
        .outcome(TxOutcome::Failed)
        .fee(Amount::ZERO)
        .build();
        events.emit(WalletEvent::TxDetected(expired)).await;
        states.settle(entry.address_id).await
    }
}
