use jelly_core::{Amount, AssetId, EventSink, TxDirection, TxId, TxOutcome, TxRecord, WalletEvent};

use crate::client::{TxLookup, XrpClient};
use crate::config::CHAIN;
use crate::error::XrpError;
use crate::record::record;
use crate::state::{Stage, States};
use crate::watched::Watched;

pub(crate) async fn follow(
    client: &XrpClient,
    states: &States,
    entry: &Watched,
    tip: u32,
    events: &dyn EventSink,
) -> Result<(), XrpError> {
    let Some(pending) = states.held(entry.address_id) else {
        return Ok(());
    };
    let last_ledger = pending.payment.last_ledger;
    if let Stage::Sent(signed) = &pending.stage {
        let hash = &signed.hash;
        match client.tx(hash, pending.payment.first_ledger, last_ledger).await? {
            TxLookup::Validated(result) => {
                let record = record(&result, entry, tip)?.ok_or(XrpError::Protocol)?;
                events.emit(WalletEvent::TxDetected(record)).await;
                states.settle(entry.address_id).await?;
            }
            // Past LastLedgerSequence no later ledger can include it, and `searched_all` rules
            // out a gap, so it never applied and charged no fee.
            TxLookup::NotFound { has_searched_all: true } if tip > last_ledger => {
                let record = TxRecord::builder(
                    AssetId::Native(CHAIN),
                    entry.address_id,
                    TxId::new(CHAIN, hash),
                    TxDirection::Outgoing,
                    Amount::ZERO,
                )
                .counterparty(&pending.payment.to)
                .outcome(TxOutcome::Failed)
                .fee(Amount::ZERO)
                .build();
                events.emit(WalletEvent::TxDetected(record)).await;
                states.settle(entry.address_id).await?;
            }
            TxLookup::NotFound { .. } if tip <= last_ledger => {
                states.persist_sent(entry.address_id, &pending.payment, signed).await?;
                let _ = client.submit(&signed.blob).await;
            }
            TxLookup::NotFound { .. } | TxLookup::Unvalidated => {}
        }
    } else if tip > last_ledger {
        states.release(entry.address_id);
    }
    Ok(())
}
