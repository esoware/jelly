use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::panic::AssertUnwindSafe;
use std::sync::Weak;

use futures_util::FutureExt as _;
use jelly_core::{
    AddressControl, AssetId, BalanceUpdate, ChainId, ChainSyncProgress, CoreError, CursorBytes,
    CursorScope, ScanAdvance, ScanStream, TxId, TxRecord, TxRetraction, WalletEvent,
};
use jelly_store::{Refusal, SyncBatch, SyncWrites, TxWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::WalletEngine;
use crate::address::own_spelling;
use crate::config::EngineConfig;
use crate::engine::Inner;
use crate::events::{Emitted, Events, Inbound, announcement};
use crate::secret_cursor::write_secret;

const TARGET: &str = "jelly::engine::events";

type Scans = BTreeMap<(CursorScope, ScanStream), CursorBytes>;

type SecretScans = BTreeMap<(CursorScope, ScanStream), SecretCursor>;

#[derive(Debug)]
struct SecretCursor {
    wallet_id: i64,
    cursor: CursorBytes,
}

/// Progress isn't kept, because the next pass reports it again.
#[derive(Debug, Default)]
struct Carry {
    events: Vec<Emitted>,
    balances: Vec<BalanceUpdate>,
    scans: Scans,
    secrets: SecretScans,
    refusal: Option<Refusal>,
}

impl Carry {
    fn is_empty(&self) -> bool {
        self.events.is_empty()
            && self.balances.is_empty()
            && self.scans.is_empty()
            && self.secrets.is_empty()
    }

    /// Losing an event also drops the carried cursors and counts a loss, which refuses the
    /// cursors still queued behind it, so the next pass rescans from the last committed
    /// position.
    fn bounded(mut self, capacity: usize, events: &Events) -> Self {
        let lost = drop_oldest(&mut self.events, capacity);
        drop_oldest(&mut self.balances, capacity);
        if !lost.is_empty() {
            self.scans.clear();
            self.secrets.clear();
            events.record_loss(lost.iter().filter_map(address_of));
        }
        self
    }

    /// Writes each chain's rows on their own first, so a refused row costs no other chain its own.
    ///
    /// Forgets the reconstructible scans of the lost rows' addresses so the next pass
    /// rescans them. Other streams keep their last committed checkpoint for the next pass
    /// to reconcile.
    async fn abandon(self, inner: &Inner, attempts: u32, capacity: usize) {
        let mut lost = Vec::new();
        for (chain, rows) in self.by_chain() {
            let refused = Flush::carrying(rows).apply(inner, capacity).await;
            if refused.refusal == Some(Refusal::Unwritable) {
                inner.session.while_open(|| inner.chains.status.set_lost_rows(chain, true));
            }
            lost.extend(refused.events);
        }
        tracing::error!(
            target: TARGET,
            attempts,
            events = lost.len(),
            "giving up on a window of sync results the database refused"
        );
        let address_ids: BTreeSet<i64> = lost.iter().filter_map(address_of).collect();
        let address_ids = Vec::from_iter(address_ids);
        if !lost.is_empty() {
            inner.events.record_loss(address_ids.iter().copied());
        }
        if !address_ids.is_empty()
            && let Err(error) = inner.store.forget_reconstructible_scans(address_ids).await
        {
            tracing::error!(
                target: TARGET,
                %error,
                "the scan progress of a dropped window could not be forgotten"
            );
        }
    }

    /// Leaves out the cursors, which may only commit together with every row of their window.
    fn by_chain(self) -> impl Iterator<Item = (ChainId, Self)> {
        let mut chains: BTreeMap<ChainId, Self> = BTreeMap::new();
        for emitted in self.events {
            chains.entry(chain_of(&emitted.event)).or_default().events.push(emitted);
        }
        for balance in self.balances {
            chains.entry(balance.asset.chain()).or_default().balances.push(balance);
        }
        chains.into_iter()
    }
}

const fn address_of(emitted: &Emitted) -> Option<i64> {
    match emitted.event {
        WalletEvent::TxDetected(ref record) | WalletEvent::TxUpdated(ref record) => {
            Some(record.address_id)
        }
        WalletEvent::TxRetracted(ref retraction) => Some(retraction.address_id),
        WalletEvent::BalanceChanged(ref update) => Some(update.address_id),
        WalletEvent::ControlChanged(update) => Some(update.address_id),
        WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_) | WalletEvent::SyncProgress(_) => {
            None
        }
    }
}

const fn chain_of(event: &WalletEvent) -> ChainId {
    match *event {
        WalletEvent::TxDetected(ref record) | WalletEvent::TxUpdated(ref record) => {
            record.txid.chain()
        }
        WalletEvent::TxRetracted(ref retraction) => retraction.txid.chain(),
        WalletEvent::TxConfirmed(ref txid) | WalletEvent::TxDropped(ref txid) => txid.chain(),
        WalletEvent::BalanceChanged(ref update) => update.asset.chain(),
        WalletEvent::ControlChanged(update) => update.chain,
        WalletEvent::SyncProgress(progress) => progress.chain,
    }
}

fn drop_oldest<T>(values: &mut Vec<T>, capacity: usize) -> Vec<T> {
    let over = values.len().saturating_sub(capacity);
    values.drain(..over).collect()
}

#[derive(Debug, Default)]
struct Flush {
    balances: BTreeMap<(i64, AssetId), BalanceUpdate>,
    progress: BTreeMap<ChainId, ChainSyncProgress>,
    controls: BTreeMap<i64, AddressControl>,
    lossless: Vec<Emitted>,
    scans: Scans,
    secrets: SecretScans,
    waiters: Vec<oneshot::Sender<()>>,
}

impl Flush {
    /// The carried values go in first, so anything newer overwrites them.
    fn carrying(carry: Carry) -> Self {
        let mut flush = Self::default();
        for balance in carry.balances {
            flush.balances.insert((balance.address_id, balance.asset), balance);
        }
        flush.scans = carry.scans;
        flush.secrets = carry.secrets;
        for emitted in carry.events {
            flush.absorb(Inbound::Event(emitted));
        }
        flush
    }

    fn next(inner: &Inner, carry: Carry, buffer: &mut Vec<Inbound>) -> Self {
        let losses = inner.events.losses();
        let mut flush = Self::carrying(carry);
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
        flush
    }

    fn is_empty(&self) -> bool {
        self.balances.is_empty()
            && self.progress.is_empty()
            && self.controls.is_empty()
            && self.lossless.is_empty()
            && self.scans.is_empty()
            && self.secrets.is_empty()
    }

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
            WalletEvent::ControlChanged(update) => {
                self.controls.insert(update.address_id, update.control);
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
                | WalletEvent::ControlChanged(_)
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

    /// Those with a row to write.
    fn chains(&self) -> BTreeSet<ChainId> {
        self.lossless
            .iter()
            .filter(|emitted| address_of(emitted).is_some())
            .map(|emitted| chain_of(&emitted.event))
            .chain(self.balances.keys().map(|(_, asset)| asset.chain()))
            .collect()
    }

    fn address_ids(&self) -> BTreeSet<i64> {
        self.lossless
            .iter()
            .filter_map(address_of)
            .chain(self.balances.keys().map(|&(address_id, _)| address_id))
            .chain(self.scans.keys().filter_map(|(scope, _)| scope.address_id()))
            .collect()
    }

    /// Persists before publishing, so the interface can query the announced rows.
    async fn apply(mut self, inner: &Inner, capacity: usize) -> Carry {
        if self.is_empty() {
            return Carry::default();
        }
        for Emitted { event, wallet_id } in &mut self.lossless {
            if let WalletEvent::TxDetected(record) | WalletEvent::TxUpdated(record) = event
                && let Some(named) = record.counterparty.take()
            {
                let named = own_spelling(inner, *wallet_id, record.txid.chain(), named).await;
                record.counterparty = Some(named);
            }
        }
        for progress in self.progress.values() {
            inner.chains.status.record_progress(*progress);
        }
        if !self.controls.is_empty() {
            let controls = take(&mut self.controls);
            inner.session.while_open(|| inner.chains.status.record_controls(controls));
        }

        let balances = self.balance_updates();
        let (corrections, txs) = self.txs();
        let mut batch = SyncBatch { txs, balances: balances.clone(), scans: self.advances() };
        let address_ids = self.address_ids();
        let chains = self.chains();
        let Self { progress, lossless, scans, secrets, .. } = self;
        let written = if corrections.is_empty() && batch.is_empty() {
            Ok(Written::default())
        } else {
            inner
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
                .await
        };
        let carry = match written {
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "a window of sync results was not persisted");
                // The cursors go back with their rows, so the next attempt commits both or
                // neither.
                let refusal = Some(error.refusal());
                Carry { events: lossless, balances, scans, secrets, refusal }
            }
            Ok(written) => {
                for chain in chains {
                    inner.chains.status.set_lost_rows(chain, false);
                }
                rebroadcast(inner, lossless, written);
                Carry { secrets: write_secrets(inner, secrets).await, ..Carry::default() }
            }
        };

        for &progress in progress.values() {
            inner.events.publish(WalletEvent::SyncProgress(progress));
        }
        carry.bounded(capacity, &inner.events)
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
            | WalletEvent::ControlChanged(_)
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

async fn write_secrets(inner: &Inner, secrets: SecretScans) -> SecretScans {
    let mut retries = SecretScans::new();
    for ((scope, stream), secret) in secrets {
        match write_secret(inner, secret.wallet_id, scope, stream.as_str(), &secret.cursor).await {
            Ok(()) => {}
            // The session that made this cursor is gone, so a retry could file it under the
            // wrong wallet.
            Err(CoreError::Locked) => tracing::info!(
                target: TARGET,
                stream = stream.as_str(),
                "a secret scan cursor outlived its session; that window is scanned again"
            ),
            Err(error) => {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    stream = stream.as_str(),
                    "a secret scan cursor was not written and will be retried"
                );
                retries.insert((scope, stream), secret);
            }
        }
    }
    retries
}

/// A pump that panicked isn't started again, since its receiver went with it.
pub(crate) async fn supervise(
    weak: Weak<Inner>,
    receiver: mpsc::Receiver<Inbound>,
    config: EngineConfig,
    cancel: CancellationToken,
) {
    let pump = AssertUnwindSafe(run(Weak::clone(&weak), receiver, config, cancel));
    if pump.catch_unwind().await.is_err()
        && let Some(inner) = weak.upgrade()
    {
        tracing::error!(target: TARGET, "sync results can't be stored until a restart");
        WalletEngine { inner }.lock_for_good().await;
    }
}

/// The engine holds a sender for its whole life, so shutdown relies on the cancellation
/// arm.
async fn run(
    weak: Weak<Inner>,
    mut receiver: mpsc::Receiver<Inbound>,
    config: EngineConfig,
    cancel: CancellationToken,
) {
    let capacity = config.event_capacity.get();
    let attempts = config.write_attempts.get();
    let mut buffer: Vec<Inbound> = Vec::with_capacity(capacity);
    let mut carry = Carry::default();
    let mut waiters: Vec<oneshot::Sender<()>> = Vec::new();
    let mut failures: u32 = 0;
    loop {
        if carry.is_empty() {
            let received = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                received = receiver.recv_many(&mut buffer, capacity) => received,
            };
            if received == 0 {
                break;
            }
            // A settle has a read waiting on it, so it ends the window early. The window still
            // flushes on cancellation, and the next iteration ends the task.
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
        } else {
            // Pace the retry so an unusable database isn't hammered.
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = sleep(config.retry_delay) => {}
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
        let mut flush = Flush::next(&inner, take(&mut carry), &mut buffer);
        waiters.append(&mut flush.waiters);
        carry = flush.apply(&inner, capacity).await;

        if carry.is_empty() {
            failures = 0;
        } else {
            failures += 1;
            // Every chain waits behind a retry, which a row the database never takes can't pass.
            if failures >= attempts || carry.refusal == Some(Refusal::Final) {
                take(&mut carry).abandon(&inner, failures, capacity).await;
                failures = 0;
            }
        }
        if failures == 0 {
            for waiter in take(&mut waiters) {
                let _ = waiter.send(());
            }
        }
    }

    let Some(inner) = weak.upgrade() else { return };
    receiver.close();
    loop {
        while buffer.len() < capacity
            && let Ok(item) = receiver.try_recv()
        {
            buffer.push(item);
        }
        if buffer.is_empty() && carry.is_empty() {
            break;
        }
        let is_last = buffer.is_empty();
        carry = Flush::next(&inner, carry, &mut buffer).apply(&inner, capacity).await;
        if is_last {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroUsize};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use jelly_core::{
        Amount, Clock, ClockError, EventSink as _, TxDirection, test_util::FakeClock,
    };
    use jelly_store::TxFilter;
    use tokio::sync::broadcast::{self, error::RecvError};
    use tokio::time::timeout;

    use super::*;
    use crate::fixtures::{deps, harness, password, seed_wallet};
    use crate::test_util::{BreakableClock, config};
    use crate::{EngineDeps, LockReason, LockState};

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

    fn balance(units: u128) -> Inbound {
        Inbound::Event(emitted(WalletEvent::BalanceChanged(BalanceUpdate::new(
            1,
            AssetId::Native(ChainId::Bitcoin),
            Amount::from_base_units(units),
        ))))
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

    fn detected_ids(events: &[Emitted]) -> Vec<String> {
        events
            .iter()
            .filter_map(|emitted| match emitted.event {
                WalletEvent::TxDetected(ref record) => Some(record.txid.value().to_owned()),
                WalletEvent::BalanceChanged(_)
                | WalletEvent::ControlChanged(_)
                | WalletEvent::TxUpdated(_)
                | WalletEvent::TxConfirmed(_)
                | WalletEvent::TxDropped(_)
                | WalletEvent::TxRetracted(_)
                | WalletEvent::SyncProgress(_) => None,
            })
            .collect()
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
    fn a_carried_window_is_overwritten_by_anything_newer() {
        let carry = Carry {
            events: vec![emitted(WalletEvent::TxDetected(record("carried")))],
            balances: vec![BalanceUpdate::new(
                1,
                AssetId::Native(ChainId::Bitcoin),
                Amount::from_base_units(7),
            )],
            ..Carry::default()
        };
        let mut flush = Flush::carrying(carry);
        flush.absorb(balance(9));
        flush.absorb(detected("fresh"));

        assert_eq!(
            flush.balance_updates().first().map(|update| update.balance),
            Some(Amount::from_base_units(9))
        );
        let (_, txs) = flush.txs();
        assert_eq!(txids(&txs), vec!["carried", "fresh"]);
    }

    #[test]
    fn a_bound_that_drops_a_row_drops_the_cursors_queued_behind_it() {
        let carry = Carry {
            events: (0..5)
                .map(|n| emitted(WalletEvent::TxDetected(record(&n.to_string()))))
                .collect(),
            scans: BTreeMap::from([(
                (CursorScope::Address(1), ScanStream::BitcoinElectrumStatus),
                CursorBytes::copied(b"past them"),
            )]),
            secrets: BTreeMap::from([(
                (CursorScope::Wallet, ScanStream::MoneroScan),
                SecretCursor { wallet_id: 7, cursor: CursorBytes::copied(b"past them too") },
            )]),
            ..Carry::default()
        };
        let (events, _inbound) = Events::new(1);
        let bounded = carry.bounded(2, &events);
        assert_eq!(detected_ids(&bounded.events), vec!["3", "4"]);
        assert!(bounded.scans.is_empty(), "a cursor survived the rows it was queued behind");
        assert!(bounded.secrets.is_empty());
        assert_eq!(events.losses(), 1, "the cursors still queued behind them must be refused");
    }

    #[test]
    fn a_carry_inside_its_bound_keeps_its_cursors() {
        let carry = Carry {
            events: vec![emitted(WalletEvent::TxDetected(record("one")))],
            scans: BTreeMap::from([(
                (CursorScope::Address(1), ScanStream::BitcoinElectrumStatus),
                CursorBytes::copied(b"with them"),
            )]),
            ..Carry::default()
        };
        let (events, _inbound) = Events::new(1);
        assert_eq!(carry.bounded(8, &events).scans.len(), 1);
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

        assert!(!flush.is_empty());
        assert_eq!(flush.advances().len(), 1, "only the plain cursor rides the batch");
        assert_eq!(
            flush
                .secrets
                .get(&(CursorScope::Wallet, ScanStream::MoneroScan))
                .map(|secret| secret.wallet_id),
            Some(3)
        );
    }

    #[test]
    fn a_carried_window_keeps_its_cursors_with_its_rows() {
        let mut scans = BTreeMap::new();
        scans.insert(
            (CursorScope::Address(1), ScanStream::BitcoinElectrumStatus),
            CursorBytes::copied(b"carried"),
        );
        let carry = Carry {
            events: vec![emitted(WalletEvent::TxDetected(record("carried")))],
            scans,
            ..Carry::default()
        };
        assert!(!carry.is_empty());

        let flush = Flush::carrying(carry);
        assert_eq!(flush.address_ids(), BTreeSet::from([1]));
        assert_eq!(flush.txs().1.len(), 1);
        assert_eq!(flush.advances().len(), 1);
    }

    fn progress_at(tip: u64) -> ChainSyncProgress {
        ChainSyncProgress::at_tip(ChainId::Bitcoin, tip, false)
    }

    async fn attempted(
        published: &mut broadcast::Receiver<WalletEvent>,
        marker: ChainSyncProgress,
    ) {
        loop {
            match published.recv().await {
                Ok(WalletEvent::SyncProgress(progress)) if progress == marker => return,
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the engine stopped publishing"),
            }
        }
    }

    #[tokio::test]
    async fn a_cursor_queued_after_a_lossy_retry_never_commits_past_the_rows_it_lost() {
        let directory = tempfile::tempdir().unwrap();
        let clock = Arc::new(BreakableClock::default());
        let config = EngineConfig {
            event_capacity: NonZeroUsize::new(3).unwrap(),
            event_flush: Duration::from_millis(1),
            write_attempts: NonZeroU32::MAX,
            retry_delay: Duration::from_millis(1),
            ..config()
        };
        let deps =
            EngineDeps { clock: Arc::<BreakableClock>::clone(&clock), ..deps(directory.path()) };
        let engine = WalletEngine::start(config, deps).await.unwrap().engine;
        let wallet = seed_wallet(&engine, "busy").await;
        let added = engine.create_imported_address(ChainId::Bitcoin, None, None).await.unwrap();
        let address_id = added.id;
        let sink = engine.inner.events.sink(wallet.id);
        let cursors = engine.cursors(wallet.id);
        let mut published = engine.subscribe();

        clock.set_broken(true);
        for txid in ["r0", "r1", "r2", "r3"] {
            let mut row = record(txid);
            row.address_id = address_id;
            sink.emit(WalletEvent::TxDetected(row)).await;
        }
        let refused = progress_at(1);
        sink.emit(WalletEvent::SyncProgress(refused)).await;
        attempted(&mut published, refused).await;

        let stream = ScanStream::BitcoinElectrumStatus;
        let scope = CursorScope::Address(address_id);
        cursors.advance(scope, stream, CursorBytes::copied(b"past r3")).await.unwrap();
        clock.set_broken(false);
        let recovered = progress_at(2);
        sink.emit(WalletEvent::SyncProgress(recovered)).await;
        attempted(&mut published, recovered).await;

        let stored = engine.inner.store.load_scans(vec![scope], vec![stream]).await.unwrap();
        let filter = TxFilter::new(wallet.id);
        let txids: Vec<String> = engine
            .inner
            .store
            .list_txs(filter)
            .await
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row.txid)
            .collect();
        assert!(
            stored.is_empty() || txids.iter().any(|txid| txid == "r0"),
            "a cursor past r0 must not commit unless r0 is stored, so the next pass finds it \
             again, but the cursor was committed while the history holds only {txids:?}"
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
        let sink = engine.inner.events.sink(wallet.id);
        let cursors = engine.cursors(wallet.id);
        let mut published = engine.subscribe();
        engine.inner.events.record_loss([]);

        cursors.advance(scope, stream, CursorBytes::copied(b"unread")).await.unwrap();
        let refused = progress_at(1);
        sink.emit(WalletEvent::SyncProgress(refused)).await;
        attempted(&mut published, refused).await;
        let stored = engine.inner.store.load_scans(vec![scope], vec![stream]).await.unwrap();
        assert!(stored.is_empty(), "a scope not read since the loss committed its cursor");

        cursors.load_scans(&[scope], &[stream]).await.unwrap();
        cursors.advance(scope, stream, CursorBytes::copied(b"reread")).await.unwrap();
        let accepted = progress_at(2);
        sink.emit(WalletEvent::SyncProgress(accepted)).await;
        attempted(&mut published, accepted).await;
        let stored = engine.inner.store.load_scans(vec![scope], vec![stream]).await.unwrap();
        assert!(
            stored.first().is_some_and(|row| row.cursor.with_bytes(|bytes| bytes == b"reread")),
            "a scope read since the loss must commit its cursor"
        );
    }

    #[derive(Debug, Default)]
    struct PanickingClock {
        clock: FakeClock,
        should_panic: AtomicBool,
    }

    impl Clock for PanickingClock {
        fn now_millis(&self) -> Result<u64, ClockError> {
            assert!(!self.should_panic.load(Ordering::SeqCst), "the fake clock broke");
            self.clock.now_millis()
        }

        fn elapsed_millis(&self) -> u64 {
            self.clock.elapsed_millis()
        }
    }

    #[tokio::test]
    async fn bug_a_wallet_never_stays_open_over_a_pump_that_panicked() {
        let directory = tempfile::tempdir().unwrap();
        let clock = Arc::new(PanickingClock::default());
        let deps =
            EngineDeps { clock: Arc::<PanickingClock>::clone(&clock), ..deps(directory.path()) };
        let engine = WalletEngine::start(config(), deps).await.unwrap().engine;
        let wallet = seed_wallet(&engine, "broken").await;
        let added = engine.create_imported_address(ChainId::Bitcoin, None, None).await.unwrap();
        let mut states = engine.lock_state();

        let mut row = record("unstored");
        row.address_id = added.id;
        // Only the pump reads the wall clock from here on.
        clock.should_panic.store(true, Ordering::SeqCst);
        engine.inner.events.sink(wallet.id).emit(WalletEvent::TxDetected(row)).await;
        let failed = LockState::Locked { reason: LockReason::Failed };
        timeout(Duration::from_secs(30), states.wait_for(|state| *state == failed))
            .await
            .expect("the wallet locks")
            .unwrap();
        clock.should_panic.store(false, Ordering::SeqCst);

        let refused = engine.unlock_wallet(wallet.id, password(), None).await;
        assert!(matches!(refused, Err(CoreError::Internal { .. })), "{refused:?}");
        assert_eq!(engine.lock_state_now(), failed);
        assert_eq!(engine.list_wallets().await.unwrap().len(), 1);
        engine.shutdown().await.unwrap();
    }
}
