use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, FailureKind, HeldSend,
    SendStage, TxDirection, TxOutcome, TxRecord, WalletEvent,
};
use jelly_net::NetError;

use crate::client::{AccountRoot, Ledger, TxLookup, XrpClient};
use crate::config::{CHAIN, XRP};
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
        let Self { client, states, ref ledger, clock, deadline, events } = *self;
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
        let followed_up = self.follow_up(entry).await;
        for _ in 0..PAGES_PER_PASS {
            if deadline.is_expired(clock) || cursor.is_past(ledger.seq) {
                break;
            }
            let (first_ledger, last_ledger) = cursor.range(ledger.seq);
            let page =
                client.history(&entry.address, first_ledger, last_ledger, cursor.marker()).await?;
            let reached_ledger = page.rows.last().map(ledger_index).transpose()?;
            cursor.mark_read(page.marker, reached_ledger, ledger.seq)?;
            for row in &page.rows {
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
            states.advance(entry.address_id, &cursor).await?;
            if cursor.has_read_through(ledger.seq) {
                break;
            }
        }
        followed_up?;
        Ok(cursor.has_read_through(ledger.seq))
    }

    async fn follow_up(&self, entry: &Watched) -> Result<(), XrpError> {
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
        let applied = match client
            .tx(signed.txid.value(), payment.first_ledger, payment.last_ledger)
            .await?
        {
            TxLookup::Validated(row) => Some(row),
            // rippled answers `tx` from its cache first, so an unvalidated copy proves nothing.
            TxLookup::NotFound { has_searched_all: true } | TxLookup::Unvalidated
                if has_expired =>
            {
                client.applied_row(&payment, signed.txid.value()).await?
            }
            TxLookup::NotFound { .. } if !has_expired => {
                states.persist_sent(entry.address_id, &payment, &signed).await?;
                let _ = client.submit(&signed.raw).await;
                return Ok(());
            }
            TxLookup::NotFound { .. } | TxLookup::Unvalidated => return Ok(()),
        };
        if let Some(row) = applied {
            // It can land in a ledger validated after this pass read its tip.
            let height = ledger_index(&row)?.min(payment.last_ledger);
            let record =
                record::of_transaction(&row, entry, tip.max(height))?.ok_or(XrpError::Protocol)?;
            client.mark_reached(height);
            events.emit(WalletEvent::TxDetected(record)).await;
            return states.settle_landed(entry.address_id, signed.txid.value()).await;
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
