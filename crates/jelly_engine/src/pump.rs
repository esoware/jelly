use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::panic::AssertUnwindSafe;
use std::sync::Weak;

use futures_util::FutureExt as _;
use jelly_core::{
    AssetId, BalanceUpdate, ChainId, ChainSyncProgress, CoreError, CursorBytes, CursorScope,
    ScanAdvance, ScanStream, TxId, TxRecord, TxRetraction, WalletEvent,
};
use jelly_store::{SyncBatch, SyncWrites, TxWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::config::EngineConfig;
use crate::engine::Inner;
use crate::events::{Emitted, Inbound, announcement};
use crate::secret_cursor::write_secret;

const TARGET: &str = "jelly::engine::events";

type SecretScans = BTreeMap<(CursorScope, ScanStream), SecretCursor>;

#[derive(Debug)]
struct SecretCursor {
    wallet_id: i64,
    cursor: CursorBytes,
}

#[derive(Debug, Default)]
struct Flush {
    balances: BTreeMap<(i64, AssetId), BalanceUpdate>,
    progress: BTreeMap<ChainId, ChainSyncProgress>,
    lossless: Vec<Emitted>,
    scans: BTreeMap<(CursorScope, ScanStream), CursorBytes>,
    secrets: SecretScans,
    waiters: Vec<oneshot::Sender<()>>,
}

impl Flush {
    /// Coalescing kinds keep only the latest value, which for a cursor is the furthest.
    fn absorb(&mut self, item: Inbound) {
        let emitted = match item {
            Inbound::Advance { advance, .. } => {
                self.scans.insert((advance.scope, advance.stream), advance.cursor);
                return;
            }
            Inbound::SecretAdvance { wallet_id, advance, .. } => {
                let secret = SecretCursor { wallet_id, cursor: advance.cursor };
                self.secrets.insert((advance.scope, advance.stream), secret);
                return;
            }
            Inbound::Settle(waiter) => {
                self.waiters.push(waiter);
                return;
            }
            Inbound::Event(emitted) => emitted,
        };
        match emitted.event {
            WalletEvent::BalanceChanged(update) => {
                self.balances.insert((update.address_id, update.asset), update);
            }
            WalletEvent::SyncProgress(progress) => {
                self.progress.insert(progress.chain, progress);
            }
            WalletEvent::TxDetected(_)
            | WalletEvent::TxUpdated(_)
            | WalletEvent::TxConfirmed(_)
            | WalletEvent::TxDropped(_)
            | WalletEvent::TxRetracted(_) => self.lossless.push(emitted),
        }
    }

    fn txs(&self) -> (Vec<Correction>, Vec<TxRecord>) {
        let mut corrections = Vec::new();
        let mut txs = Vec::new();
        for emitted in &self.lossless {
            match emitted.event {
                WalletEvent::TxDetected(ref record) | WalletEvent::TxUpdated(ref record) => {
                    txs.push(record.clone());
                }
                WalletEvent::TxDropped(ref txid) => {
                    let wallet_id = emitted.wallet_id;
                    let fix = Fix::DroppedInclusion { wallet_id, txid: txid.clone() };
                    corrections.push(Correction { preceding: take(&mut txs), fix });
                }
                WalletEvent::TxRetracted(ref retraction) => {
                    let fix = Fix::Retraction(retraction.clone());
                    corrections.push(Correction { preceding: take(&mut txs), fix });
                }
                WalletEvent::BalanceChanged(_)
                | WalletEvent::TxConfirmed(_)
                | WalletEvent::SyncProgress(_) => {}
            }
        }
        (corrections, txs)
    }

    fn balance_updates(&self) -> Vec<BalanceUpdate> {
        self.balances.values().cloned().collect()
    }

    /// Vault cursors can't join the `SQLite` transaction, so they're written after it.
    fn advances(&self) -> Vec<ScanAdvance> {
        self.scans
            .iter()
            .map(|(&(scope, stream), cursor)| ScanAdvance { scope, stream, cursor: cursor.clone() })
            .collect()
    }

    fn address_ids(&self) -> BTreeSet<i64> {
        self.lossless
            .iter()
            .filter_map(|emitted| match emitted.event {
                WalletEvent::TxDetected(ref record) | WalletEvent::TxUpdated(ref record) => {
                    Some(record.address_id)
                }
                WalletEvent::TxRetracted(ref retraction) => Some(retraction.address_id),
                WalletEvent::BalanceChanged(ref update) => Some(update.address_id),
                WalletEvent::TxConfirmed(_)
                | WalletEvent::TxDropped(_)
                | WalletEvent::SyncProgress(_) => None,
            })
            .chain(self.balances.keys().map(|&(address_id, _)| address_id))
            .chain(self.scans.keys().filter_map(|(scope, _)| scope.address_id()))
            .collect()
    }

    /// Persists before publishing, so the interface can query the announced rows.
    async fn apply(mut self, inner: &Inner, cancel: &CancellationToken) -> bool {
        // History finds the wallet's own payments by text, and one address can have several forms.
        for Emitted { event, .. } in &mut self.lossless {
            if let WalletEvent::TxDetected(record) | WalletEvent::TxUpdated(record) = event
                && let Some(address) = &mut record.counterparty
            {
                *address = inner.table.entry(record.txid.chain()).listed_spelling(address);
            }
        }
        for &progress in self.progress.values() {
            inner.chains.status.record_progress(progress);
            inner.events.publish(WalletEvent::SyncProgress(progress));
        }

        let mut attempts = 0;
        let written = loop {
            let (corrections, txs) = self.txs();
            let mut batch =
                SyncBatch { txs, balances: self.balance_updates(), scans: self.advances() };
            if corrections.is_empty() && batch.is_empty() {
                break Written::default();
            }
            let address_ids = self.address_ids();
            let written = inner
                .store
                .transact(move |writer| {
                    let mut written = Written::default();
                    for address_id in address_ids {
                        if writer.is_address_deleted(address_id)? {
                            written.deleted.insert(address_id);
                        }
                    }
                    let is_kept = |address_id: i64| !written.deleted.contains(&address_id);
                    for Correction { mut preceding, fix } in corrections {
                        preceding.retain(|record| is_kept(record.address_id));
                        let rows = SyncBatch { txs: preceding, ..SyncBatch::default() };
                        written.writes.extend(writer.apply_sync_batch(&rows)?.txs);
                        match fix {
                            Fix::DroppedInclusion { wallet_id, txid } => {
                                writer.clear_tx_inclusion(wallet_id, &txid)?;
                            }
                            Fix::Retraction(retraction) => {
                                written.retractions.push(writer.retract_native_tx(&retraction)?);
                            }
                        }
                    }
                    batch.txs.retain(|record| is_kept(record.address_id));
                    batch.balances.retain(|update| is_kept(update.address_id));
                    batch.scans.retain(|advance| advance.scope.address_id().is_none_or(is_kept));
                    let SyncWrites { txs, balances } = writer.apply_sync_batch(&batch)?;
                    written.writes.extend(txs);
                    written.balances = balances;
                    Ok(written)
                })
                .await;
            match written {
                Ok(written) => break written,
                Err(error) => tracing::warn!(
                    target: TARGET,
                    %error,
                    "a window of sync results was not persisted"
                ),
            }
            attempts += 1;
            if attempts == inner.config.write_attempts.get() || cancel.is_cancelled() {
                tracing::error!(
                    target: TARGET,
                    attempts,
                    events = self.lossless.len(),
                    "giving up on a window of sync results the database refused"
                );
                return false;
            }
            // Pace the retry so an unusable database isn't hammered.
            cancel.run_until_cancelled(sleep(inner.config.retry_delay)).await;
        };
        rebroadcast(inner, self.lossless, written);
        write_secrets(inner, self.secrets).await;
        true
    }
}

/// A change to rows already stored, which must land at its point in arrival order.
#[derive(Debug)]
struct Correction {
    preceding: Vec<TxRecord>,
    fix: Fix,
}

#[derive(Debug)]
enum Fix {
    /// A record without a height keeps the one its row holds.
    DroppedInclusion {
        wallet_id: i64,
        txid: TxId,
    },
    Retraction(TxRetraction),
}

/// `rebroadcast` pairs `writes` and `retractions` with the events by arrival order.
#[derive(Debug, Default)]
struct Written {
    /// A pass still reports an address deleted while it runs, and the database refuses its rows.
    deleted: BTreeSet<i64>,
    writes: Vec<TxWrite>,
    retractions: Vec<bool>,
    balances: Vec<BalanceUpdate>,
}

fn rebroadcast(inner: &Inner, lossless: Vec<Emitted>, written: Written) {
    let Written { deleted, writes, retractions, balances } = written;
    let mut writes = writes.into_iter();
    let mut retractions = retractions.into_iter();
    for Emitted { event, .. } in lossless {
        let event = match event {
            WalletEvent::TxDetected(record) | WalletEvent::TxUpdated(record) => {
                if deleted.contains(&record.address_id) {
                    continue;
                }
                let write = writes.next().expect("the store answers once per record");
                let Some(event) = announcement(record, write) else {
                    continue;
                };
                event
            }
            WalletEvent::TxRetracted(_) => {
                if !retractions.next().expect("the store answers once per retraction") {
                    continue;
                }
                event
            }
            WalletEvent::BalanceChanged(_)
            | WalletEvent::TxConfirmed(_)
            | WalletEvent::TxDropped(_)
            | WalletEvent::SyncProgress(_) => event,
        };
        inner.events.publish(event);
    }
    for update in balances {
        inner.events.publish(WalletEvent::BalanceChanged(update));
    }
}

async fn write_secrets(inner: &Inner, secrets: SecretScans) {
    for ((scope, stream), secret) in secrets {
        match write_secret(inner, secret.wallet_id, scope, stream.as_str(), &secret.cursor).await {
            Ok(()) => {}
            Err(CoreError::Locked) => tracing::info!(
                target: TARGET,
                stream = stream.as_str(),
                "a secret scan cursor outlived its session; that window is scanned again"
            ),
            Err(error) => tracing::warn!(
                target: TARGET,
                %error,
                stream = stream.as_str(),
                "a secret scan cursor was not written; that window is scanned again"
            ),
        }
    }
}

/// The engine holds a sender for its whole life, so shutdown relies on the cancellation
/// arm.
pub(crate) async fn run(
    weak: Weak<Inner>,
    mut receiver: mpsc::Receiver<Inbound>,
    config: EngineConfig,
    cancel: CancellationToken,
) {
    let capacity = config.event_capacity.get();
    let mut buffer: Vec<Inbound> = Vec::with_capacity(capacity);
    loop {
        let received = tokio::select! {
            biased;
            () = cancel.cancelled() => receiver.len(),
            received = receiver.recv_many(&mut buffer, capacity) => received,
        };
        if received == 0 {
            break;
        }
        // A settle has a read waiting on it, so it ends the window early. The window still
        // flushes on cancellation, and the task ends once nothing is queued.
        let window = sleep(config.event_flush);
        tokio::pin!(window);
        let mut checked = 0;
        while !buffer[checked..].iter().any(|item| matches!(item, Inbound::Settle(_))) {
            checked = buffer.len();
            let room = capacity.saturating_sub(checked);
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = &mut window => break,
                received = receiver.recv_many(&mut buffer, room), if room > 0 => {
                    if received == 0 {
                        break;
                    }
                }
            }
        }
        while let Ok(item) = receiver.try_recv() {
            buffer.push(item);
            if buffer.len() >= capacity {
                break;
            }
        }

        let Some(inner) = weak.upgrade() else {
            break;
        };
        let losses = inner.events.losses();
        let mut flush = Flush::default();
        #[expect(clippy::iter_with_drain, reason = "the buffer is reused across flush windows")]
        for item in buffer.drain(..) {
            if item.is_stale(losses) {
                tracing::debug!(
                    target: TARGET,
                    "a scan cursor read before sync results were dropped was refused; that \
                     window is scanned again"
                );
                continue;
            }
            flush.absorb(item);
        }
        let waiters = take(&mut flush.waiters);
        let applying = AssertUnwindSafe(flush.apply(&inner, &cancel)).catch_unwind();
        let is_stored = applying.await.unwrap_or(false);
        if !is_stored {
            inner.events.record_loss();
            if cancel.is_cancelled() {
                // The next start reads it again, and a locked database could hold up the exit.
                break;
            }
        }
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{Amount, TxDirection};

    use super::*;
    use crate::fixtures::{harness, seed_wallet};
    use crate::test_util::settled;

    fn record(txid: &str) -> TxRecord {
        TxRecord::builder(
            AssetId::Native(ChainId::Bitcoin),
            1,
            TxId::new(ChainId::Bitcoin, txid),
            TxDirection::Incoming,
            Amount::from_base_units(1),
        )
        .build()
    }

    const fn emitted(event: WalletEvent) -> Emitted {
        Emitted { wallet_id: 1, event }
    }

    fn detected(txid: &str) -> Inbound {
        Inbound::Event(emitted(WalletEvent::TxDetected(record(txid))))
    }

    fn advance(address_id: i64, cursor: &[u8]) -> Inbound {
        Inbound::Advance {
            losses_seen: 0,
            advance: ScanAdvance {
                scope: CursorScope::Address(address_id),
                stream: ScanStream::BitcoinElectrumStatus,
                cursor: CursorBytes::copied(cursor),
            },
        }
    }

    fn txids(records: &[TxRecord]) -> Vec<String> {
        records.iter().map(|record| record.txid.value().to_owned()).collect()
    }

    #[test]
    fn a_confirmation_clears_nothing() {
        let mut flush = Flush::default();
        flush.absorb(detected("one"));
        flush.absorb(detected("two"));
        let confirmed = WalletEvent::TxConfirmed(TxId::new(ChainId::Bitcoin, "one"));
        flush.absorb(Inbound::Event(emitted(confirmed)));

        let (dropped, txs) = flush.txs();
        assert!(dropped.is_empty(), "a confirmation clears nothing");
        assert_eq!(txs.len(), 2);
    }

    #[test]
    fn a_dropped_inclusion_cuts_the_window_where_it_arrived() {
        let mut flush = Flush::default();
        flush.absorb(detected("before"));
        let event = WalletEvent::TxDropped(TxId::new(ChainId::Ethereum, "dropped"));
        flush.absorb(Inbound::Event(Emitted { wallet_id: 3, event }));
        flush.absorb(detected("after"));

        let (dropped, txs) = flush.txs();
        let [Correction { preceding, fix: Fix::DroppedInclusion { wallet_id: 3, txid } }] =
            dropped.as_slice()
        else {
            panic!("expected one dropped inclusion, got {dropped:?}");
        };
        assert_eq!(txids(preceding), vec!["before"]);
        assert_eq!(txid.value(), "dropped");
        assert_eq!(txids(&txs), vec!["after"]);
        assert_eq!(flush.lossless.len(), 3, "the drop is still rebroadcast");
    }

    #[test]
    fn a_window_keeps_one_cursor_per_stream_and_the_newest_of_them() {
        let mut flush = Flush::default();
        flush.absorb(detected("one"));
        flush.absorb(advance(1, b"first"));
        flush.absorb(advance(1, b"second"));
        flush.absorb(advance(2, b"other"));

        let advances = flush.advances();
        assert_eq!(advances.len(), 2);
        assert_eq!(flush.txs().1.len(), 1, "the rows the cursor is justified by are in the window");
        let first = &advances[0];
        assert_eq!(first.scope, CursorScope::Address(1));
        assert!(first.cursor.with_bytes(|bytes| bytes == b"second"));
    }

    /// A lock and a second unlock can happen before the cursor is written.
    #[test]
    fn a_secret_cursor_stays_out_of_the_batch_and_keeps_its_wallet() {
        let mut flush = Flush::default();
        flush.absorb(Inbound::SecretAdvance {
            wallet_id: 3,
            losses_seen: 0,
            advance: ScanAdvance {
                scope: CursorScope::Wallet,
                stream: ScanStream::MoneroScan,
                cursor: CursorBytes::copied(b"scan state"),
            },
        });
        flush.absorb(advance(1, b"electrum"));

        assert_eq!(flush.advances().len(), 1, "only the plain cursor rides the batch");
        assert_eq!(
            flush
                .secrets
                .get(&(CursorScope::Wallet, ScanStream::MoneroScan))
                .map(|secret| secret.wallet_id),
            Some(3)
        );
    }

    #[tokio::test]
    async fn a_scope_read_after_a_loss_commits_its_cursor_again() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = seed_wallet(engine, "reread").await;
        let added = engine.create_imported_address(ChainId::Bitcoin, None, None).await.unwrap();
        let scope = CursorScope::Address(added.id);
        let stream = ScanStream::BitcoinElectrumStatus;
        let cursors = engine.cursors(wallet.id);
        engine.inner.events.record_loss();

        cursors.advance(scope, stream, CursorBytes::copied(b"unread")).await.unwrap();
        settled(engine).await;
        let stored = engine.inner.store.load_scans(vec![scope], vec![stream]).await.unwrap();
        assert!(stored.is_empty(), "a scope not read since the loss committed its cursor");

        cursors.load_scans(&[scope], &[stream]).await.unwrap();
        cursors.advance(scope, stream, CursorBytes::copied(b"reread")).await.unwrap();
        settled(engine).await;
        let stored = engine.inner.store.load_scans(vec![scope], vec![stream]).await.unwrap();
        assert!(
            stored.first().is_some_and(|row| row.cursor.with_bytes(|bytes| bytes == b"reread")),
            "a scope read since the loss must commit its cursor"
        );
    }
}
