use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, TxDirection, TxId,
    TxOutcome, TxRecord, WalletEvent,
};

use crate::client::{AccountRoot, TxLookup, XrpClient};
use crate::config::{CHAIN, XRP};
use crate::error::XrpError;
use crate::pending::{Pending, Stage};
use crate::record::{self, ledger_index};
use crate::state::States;
use crate::watched::Watched;

const PAGES_PER_PASS: usize = 3;

pub(crate) async fn run(
    client: &XrpClient,
    states: &States,
    watched: &[Watched],
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, XrpError> {
    states.ensure_readable()?;
    let ledger = client.ledger().await?;
    let mut is_complete = true;
    for entry in watched {
        if deadline.is_expired(clock) {
            is_complete = false;
            break;
        }
        let account = client.account(&entry.address, &ledger).await?;
        let balance_drops =
            account.as_ref().map(AccountRoot::balance_drops).transpose()?.unwrap_or(0);
        events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: entry.address_id,
            asset: XRP,
            balance: Amount::from(balance_drops),
        }));
        // Read first, so an unreadable cursor blocks spending before anything is resubmitted.
        let mut cursor = states.cursor(entry.address_id).await?;
        follow_up(client, states, entry, ledger.seq, events).await?;
        for _ in 0..PAGES_PER_PASS {
            if deadline.is_expired(clock) {
                is_complete = false;
                break;
            }
            if cursor.is_past(ledger.seq) {
                break;
            }
            let (first_ledger, last_ledger) = cursor.range(ledger.seq);
            let page =
                client.history(&entry.address, first_ledger, last_ledger, cursor.marker()).await?;
            let reached_ledger = page.rows.last().map(ledger_index).transpose()?;
            cursor.mark_read(page.marker, reached_ledger, ledger.seq)?;
            for row in &page.rows {
                if let Some(record) = record::of_transaction(row, entry, ledger.seq)? {
                    events.emit(WalletEvent::TxDetected(record)).await;
                }
            }
            states.advance(entry.address_id, &cursor).await?;
            if cursor.has_read_through(ledger.seq) {
                break;
            }
        }
        if !cursor.has_read_through(ledger.seq) {
            is_complete = false;
        }
    }
    let tip = u64::from(ledger.seq);
    Ok(ChainSyncProgress {
        chain: CHAIN,
        synced_height: is_complete.then_some(tip),
        tip_height: Some(tip),
        is_history_complete: is_complete,
    })
}

async fn follow_up(
    client: &XrpClient,
    states: &States,
    entry: &Watched,
    tip: u32,
    events: &dyn EventSink,
) -> Result<(), XrpError> {
    let Some(Pending { payment, stage }) = states.held(entry.address_id) else {
        return Ok(());
    };
    let Stage::Sent(signed) = stage else {
        if tip > payment.last_ledger {
            states.release(entry.address_id);
        }
        return Ok(());
    };
    match client.tx(&signed.hash, payment.first_ledger, payment.last_ledger).await? {
        TxLookup::Validated(result) => {
            let record = record::of_transaction(&result, entry, tip)?.ok_or(XrpError::Protocol)?;
            events.emit(WalletEvent::TxDetected(record)).await;
            states.settle(entry.address_id).await?;
        }
        // Past LastLedgerSequence no later ledger can include it, and `searched_all` rules
        // out a gap, so it never applied and charged no fee.
        TxLookup::NotFound { has_searched_all: true } if tip > payment.last_ledger => {
            let record = TxRecord::builder(
                XRP,
                entry.address_id,
                TxId::new(CHAIN, &signed.hash),
                TxDirection::Outgoing,
                Amount::ZERO,
            )
            .counterparty(&payment.to)
            .outcome(TxOutcome::Failed)
            .fee(Amount::ZERO)
            .build();
            events.emit(WalletEvent::TxDetected(record)).await;
            states.settle(entry.address_id).await?;
        }
        TxLookup::NotFound { .. } if tip <= payment.last_ledger => {
            states.persist_sent(entry.address_id, &payment, &signed).await?;
            let _ = client.submit(&signed.blob).await;
        }
        TxLookup::NotFound { .. } | TxLookup::Unvalidated => {}
    }
    Ok(())
}
