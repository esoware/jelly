use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};

use futures_util::FutureExt as _;
use jelly_core::{
    AssetId, BalanceUpdate, ChainId, ChainSyncProgress, CoreError, CursorBytes, CursorScope,
    ScanAdvance, ScanStream, WalletEvent,
};
use jelly_store::{StoreError, TxWrite, Writer};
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
    scans: BTreeMap<(CursorScope, ScanStream), ScanAdvance>,
    /// Vault cursors can't join the `SQLite` transaction, so they're written after it.
    secrets: SecretScans,
    waiters: Vec<oneshot::Sender<()>>,
}

impl Flush {
    /// Coalescing kinds keep only the latest value, which for a cursor is the furthest.
    fn absorb(&mut self, item: Inbound) {
        let emitted = match item {
            Inbound::Advance { advance, .. } => {
                self.scans.insert((advance.scope, advance.stream), advance);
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

    /// A confirmation is only announced.
    fn has_writes(&self) -> bool {
        let is_write = |emitted: &Emitted| !matches!(emitted.event, WalletEvent::TxConfirmed(_));
        self.lossless.iter().any(is_write) || !self.balances.is_empty() || !self.scans.is_empty()
    }

    fn address_ids(&self) -> BTreeSet<i64> {
        self.lossless
            .iter()
            .filter_map(|emitted| match emitted.event {
                WalletEvent::TxDetected(ref record) | WalletEvent::TxUpdated(ref record) => {
                    Some(record.address_id)
                }
                WalletEvent::TxRetracted(ref retraction) => Some(retraction.address_id),
                WalletEvent::BalanceChanged(_)
                | WalletEvent::TxConfirmed(_)
                | WalletEvent::TxDropped(_)
                | WalletEvent::SyncProgress(_) => None,
            })
            .chain(self.balances.keys().map(|&(address_id, _)| address_id))
            .chain(self.scans.keys().filter_map(|(scope, _)| scope.address_id()))
            .collect()
    }

    /// A dropped block or a retraction changes rows already stored, so each event lands in arrival
    /// order.
    fn write(&self, writer: &Writer<'_>) -> Result<Written, StoreError> {
        let mut written = Written::default();
        for address_id in self.address_ids() {
            if writer.is_address_deleted(address_id)? {
                written.deleted.insert(address_id);
            }
        }
        for Emitted { wallet_id, event } in &self.lossless {
            match event {
                WalletEvent::TxDetected(record) | WalletEvent::TxUpdated(record) => {
                    if !written.deleted.contains(&record.address_id) {
                        written.writes.push(writer.put_tx(record)?);
                    }
                }
                // A record without a height keeps the one its row holds.
                WalletEvent::TxDropped(txid) => writer.clear_tx_inclusion(*wallet_id, txid)?,
                WalletEvent::TxRetracted(retraction) => {
                    written.retractions.push(writer.retract_native_tx(retraction)?);
                }
                WalletEvent::BalanceChanged(_)
                | WalletEvent::TxConfirmed(_)
                | WalletEvent::SyncProgress(_) => {}
            }
        }
        for update in self.balances.values() {
            if !written.deleted.contains(&update.address_id) && writer.put_balance(update)? {
                written.balances.push(update.clone());
            }
        }
        for advance in self.scans.values() {
            let address_id = advance.scope.address_id();
            if address_id.is_none_or(|address_id| !written.deleted.contains(&address_id)) {
                writer.put_scan(advance)?;
            }
        }
        tracing::debug!(
            target: TARGET,
            events = self.lossless.len(),
            balances = self.balances.len(),
            scans = self.scans.len(),
            "a window of sync results was written"
        );
        Ok(written)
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

        let window = Arc::new(self);
        let mut attempts = 0;
        let written = loop {
            if !window.has_writes() {
                break Written::default();
            }
            let rows = Arc::clone(&window);
            let written = inner.store.transact(move |writer| rows.write(writer)).await;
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
                    events = window.lossless.len(),
                    "giving up on a window of sync results the database refused"
                );
                return false;
            }
            // Pace the retry so an unusable database isn't hammered.
            cancel.run_until_cancelled(sleep(inner.config.retry_delay)).await;
        };
        let window = Arc::into_inner(window).expect("the transaction let go of the window");
        rebroadcast(inner, window.lossless, written);
        write_secrets(inner, window.secrets).await;
        true
    }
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
        while buffer.len() < capacity
            && !buffer[checked..].iter().any(|item| matches!(item, Inbound::Settle(_)))
        {
            checked = buffer.len();
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = &mut window => break,
                received = receiver.recv_many(&mut buffer, capacity - checked) => {
                    if received == 0 {
                        break;
                    }
                }
            }
        }
        while buffer.len() < capacity
            && let Ok(item) = receiver.try_recv()
        {
            buffer.push(item);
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
    use jelly_core::{Amount, TxDirection, TxId, TxRecord};
    use jelly_store::TxFilter;

    use super::*;
    use crate::fixtures::{Harness, harness, seed_wallet};
    use crate::test_util::settled;

    fn mined(address_id: i64, txid: &str) -> WalletEvent {
        let record = TxRecord::builder(
            AssetId::Native(ChainId::Bitcoin),
            address_id,
            TxId::new(ChainId::Bitcoin, txid),
            TxDirection::Incoming,
            Amount::from_base_units(1),
        );
        WalletEvent::TxDetected(record.confirmed_at(100, None, 100).build())
    }

    /// The heights that the rows of one window end up with, by txid.
    async fn heights(
        harness: &Harness,
        wallet_id: i64,
        events: Vec<WalletEvent>,
    ) -> BTreeMap<String, Option<u64>> {
        let mut flush = Flush::default();
        for event in events {
            flush.absorb(Inbound::Event(Emitted { wallet_id, event }));
        }
        let store = &harness.engine.inner.store;
        store.transact(move |writer| flush.write(writer)).await.unwrap();
        let rows = store.list_txs(TxFilter::new(wallet_id)).await.unwrap().rows;
        rows.into_iter().map(|row| (row.txid, row.height)).collect()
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

    #[tokio::test]
    async fn a_confirmation_clears_nothing() {
        let harness = harness().await;
        let wallet = seed_wallet(&harness.engine, "confirmed").await;
        let owner = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap().id;
        let confirmed = WalletEvent::TxConfirmed(TxId::new(ChainId::Bitcoin, "one"));
        let events = vec![mined(owner, "one"), mined(owner, "two"), confirmed];
        let stored = heights(&harness, wallet.id, events).await;
        let kept = ["one", "two"].map(|txid| (txid.to_owned(), Some(100)));
        assert_eq!(stored, BTreeMap::from(kept));
    }

    #[tokio::test]
    async fn a_dropped_inclusion_lands_where_it_arrived() {
        let harness = harness().await;
        let wallet = seed_wallet(&harness.engine, "dropped").await;
        let owner = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap().id;
        let dropped = |txid: &str| WalletEvent::TxDropped(TxId::new(ChainId::Bitcoin, txid));
        let events = vec![
            mined(owner, "before"),
            dropped("before"),
            dropped("after"),
            mined(owner, "after"),
        ];
        let stored = heights(&harness, wallet.id, events).await;
        let expected = [("before", None), ("after", Some(100))];
        let expected = expected.map(|(txid, height)| (txid.to_owned(), height));
        assert_eq!(stored, BTreeMap::from(expected));
    }

    #[test]
    fn a_window_keeps_one_cursor_per_stream_and_the_newest_of_them() {
        let mut flush = Flush::default();
        flush.absorb(Inbound::Event(Emitted { wallet_id: 1, event: mined(1, "one") }));
        flush.absorb(advance(1, b"first"));
        flush.absorb(advance(1, b"second"));
        flush.absorb(advance(2, b"other"));

        let advances: Vec<&ScanAdvance> = flush.scans.values().collect();
        assert_eq!(advances.len(), 2);
        assert_eq!(
            flush.lossless.len(),
            1,
            "the rows the cursor is justified by are in the window"
        );
        let first = advances[0];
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

        assert_eq!(flush.scans.len(), 1, "only the plain cursor rides the batch");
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
