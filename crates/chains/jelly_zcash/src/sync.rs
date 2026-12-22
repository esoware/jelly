use std::collections::{BTreeMap, BTreeSet};

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, TxConfirmation,
    TxId, TxOutcome, WalletEvent,
};
use zcash_primitives::transaction::{Transaction, coinbase::is_coinbase};
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::client::{ListedTx, Tip, TxCache, ZcashClient};
use crate::config::CHAIN;
use crate::cursor::Cursor;
use crate::entry::SPEC;
use crate::error::ZcashError;
use crate::payload::txid_text;
use crate::record::{self, Record};
use crate::route::TXS_PER_PAGE;
use crate::state::States;
use crate::watched::Watched;

/// Reads are two seconds apart, so this many pages leave room for the rest of the pass.
const MAX_PAGES_PER_PASS: usize = 40;

/// For transactions read one at a time, when a page doesn't cover them.
const MAX_FETCHES_PER_PASS: usize = 100;

struct Pass<'a> {
    client: &'a ZcashClient,
    states: &'a States,
    tip: &'a Tip,
    own: &'a [&'a str],
    /// Asked once per address the user added, whichever histories were read without it.
    unused: BTreeMap<&'a str, bool>,
    fetched_previous_outputs: &'a mut BTreeMap<OutPoint, TxOut<Zatoshis>>,
    clock: &'a dyn Clock,
    deadline: Deadline,
    events: &'a dyn EventSink,
}

pub(crate) async fn run(
    client: &ZcashClient,
    states: &States,
    watched: &[Watched],
    fetched_previous_outputs: &mut BTreeMap<OutPoint, TxOut<Zatoshis>>,
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, ZcashError> {
    states.ensure_readable()?;
    let tip = client.tip().await?;
    let tip_height = u64::from(tip.height);
    let progress = ChainSyncProgress::at_tip(CHAIN, tip_height, false);
    let own: Vec<&str> = watched.iter().map(|entry| entry.address.as_str()).collect();
    let mut pass = Pass {
        client,
        states,
        tip: &tip,
        own: &own,
        unused: BTreeMap::new(),
        fetched_previous_outputs,
        clock,
        deadline,
        events,
    };
    for (index, entry) in watched.iter().enumerate() {
        if !pass.sync_address(entry).await? {
            return Ok(progress);
        }
        if index == 0 {
            events.try_emit(WalletEvent::SyncProgress(progress));
        }
    }
    pass.fetched_previous_outputs.clear();
    Ok(ChainSyncProgress::at_tip(CHAIN, tip_height, true))
}

impl Pass<'_> {
    async fn sync_address(&mut self, entry: &Watched) -> Result<bool, ZcashError> {
        let tip = self.tip;
        let previous = self.states.cursor(entry.address_id).await?;
        let own: BTreeSet<String> = self.own.iter().map(|&address| address.to_owned()).collect();
        let can_reuse = previous.tip_height > 0
            && previous.tip_height <= tip.height
            && self.is_read_for_own(&previous.own).await?
            && self.client.block_hash(previous.tip_height).await? == previous.tip_hash;
        let history = self.client.history(&entry.address).await?;
        // Before the rows, so a transaction this build can't decode doesn't hide the balance.
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: entry.address_id,
            asset: AssetId::Native(CHAIN),
            balance: Amount::from(history.balance_zat),
        }));
        let (mut records, mut unverified) = if can_reuse {
            (previous.records.clone(), previous.unverified.clone())
        } else {
            let mut unverified = previous.unverified.clone();
            unverified.extend(previous.records.clone());
            (BTreeMap::new(), unverified)
        };
        let mut cache = TxCache::new();
        let mut fetched_count: usize = 0;
        let mut listed = BTreeMap::new();
        let mut read_pages = BTreeSet::new();
        let mut is_complete = 'read: {
            for (position, txid) in history.txids.iter().enumerate() {
                let cached = previous.records.get(txid).filter(|record| {
                    can_reuse
                        && record.height.is_some_and(|height| {
                            height <= tip.height.saturating_sub(SPEC.settled_confirmations)
                        })
                });
                let page = position / TXS_PER_PAGE + 1;
                if cached.is_none() && !listed.contains_key(txid) && !read_pages.contains(&page) {
                    if read_pages.len() >= MAX_PAGES_PER_PASS
                        || self.deadline.is_expired(self.clock)
                    {
                        break 'read false;
                    }
                    read_pages.insert(page);
                    listed =
                        self.client.history_txs(&entry.address, page).await.unwrap_or_default();
                }
                let record = if let Some(cached) = cached {
                    cached.clone()
                } else if let Some(ListedTx { mut info, spent }) = listed.remove(txid) {
                    info.height = info.height.filter(|height| *height <= tip.height);
                    record::summarize(&info, &entry.address, self.own, &spent)?
                } else {
                    if fetched_count >= MAX_FETCHES_PER_PASS || self.deadline.is_expired(self.clock)
                    {
                        break 'read false;
                    }
                    match self.record(txid, &entry.address, &mut cache).await {
                        Ok(Some(record)) => {
                            fetched_count += 1;
                            record
                        }
                        Ok(None) => break 'read false,
                        // After some progress, a network failure ends the pass incomplete so the
                        // progress is saved. With none, it's returned, so a broken endpoint
                        // doesn't look like an endless partial sync.
                        Err(ZcashError::Net(_)) if fetched_count > 0 => break 'read false,
                        Err(error) => return Err(error),
                    }
                };
                unverified.remove(txid);
                records.insert(txid.clone(), record);
            }
            true
        };
        if is_complete {
            let check = self.client.history_page(&entry.address, 1).await?;
            if self.client.block_hash(tip.height).await? != tip.hash {
                return Err(ZcashError::Protocol);
            }
            // A busy address can change during every pass, so what this one read still counts.
            is_complete =
                check.is_same_snapshot(&history) && history.txids.starts_with(&check.txids);
        }
        if is_complete {
            let current: BTreeSet<&str> = history.txids.iter().map(String::as_str).collect();
            records.retain(|txid, _| current.contains(txid.as_str()));
            unverified.clear();
        }
        let cursor =
            Cursor::new(tip.height, tip.hash.clone(), records, unverified, is_complete, own);
        self.commit(entry, &cursor, &previous).await?;
        Ok(is_complete)
    }

    /// Whether records read for `read_for` say what they would for the wallet's addresses now. One
    /// added since changes none while no transaction names it.
    async fn is_read_for_own(&mut self, read_for: &BTreeSet<String>) -> Result<bool, ZcashError> {
        let has_lost_one = read_for.iter().any(|address| !self.own.contains(&address.as_str()));
        if has_lost_one || read_for.is_empty() {
            return Ok(false);
        }
        for &address in self.own.iter().filter(|address| !read_for.contains(**address)) {
            let is_unused = if let Some(&known) = self.unused.get(address) {
                known
            } else {
                let answer = self.client.is_unused(address).await?;
                self.unused.insert(address, answer);
                answer
            };
            if !is_unused {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn record(
        &mut self,
        txid: &str,
        address: &str,
        cache: &mut TxCache,
    ) -> Result<Option<Record>, ZcashError> {
        let info = self.client.tx(txid, cache).await?;
        if info.height.is_some_and(|height| height > self.tip.height) {
            return Err(ZcashError::Protocol);
        }
        let Some(previous_outputs) = self.previous_outputs(&info.tx, cache).await? else {
            return Ok(None);
        };
        record::summarize(&info, address, self.own, &previous_outputs).map(Some)
    }

    async fn previous_outputs(
        &mut self,
        tx: &Transaction,
        cache: &mut TxCache,
    ) -> Result<Option<BTreeMap<OutPoint, TxOut<Zatoshis>>>, ZcashError> {
        let mut outputs = BTreeMap::new();
        if let Some(bundle) = tx.transparent_bundle()
            && !is_coinbase(tx)
        {
            for input in bundle.vin() {
                let point = input.prevout();
                let output = if let Some(output) = self.fetched_previous_outputs.get(point) {
                    output.clone()
                } else {
                    if self.deadline.is_expired(self.clock) {
                        return Ok(None);
                    }
                    let previous = self.client.tx(&txid_text(point), cache).await?;
                    let output = previous
                        .tx
                        .transparent_bundle()
                        .and_then(|bundle| bundle.output(point.n())?.legacy())
                        .ok_or(ZcashError::Protocol)?
                        .clone();
                    self.fetched_previous_outputs.insert(point.clone(), output.clone());
                    output
                };
                if outputs.insert(point.clone(), output).is_some() {
                    return Err(ZcashError::Protocol);
                }
            }
        }
        self.fetched_previous_outputs.retain(|point, _| !outputs.contains_key(point));
        Ok(Some(outputs))
    }

    async fn commit(
        &self,
        entry: &Watched,
        cursor: &Cursor,
        previous: &Cursor,
    ) -> Result<(), ZcashError> {
        let events = self.events;
        for (txid, old) in previous.records.iter().chain(&previous.unverified) {
            if !cursor.records.contains_key(txid) && !cursor.unverified.contains_key(txid) {
                events
                    .emit(WalletEvent::TxConfirmed(TxConfirmation {
                        txid: TxId::new(CHAIN, txid),
                        confirmations: 0,
                    }))
                    .await;
                let mut orphan = old.clone();
                orphan.height = None;
                events
                    .emit(WalletEvent::TxDetected(orphan.tx_record(
                        entry.address_id,
                        cursor.tip_height,
                        TxOutcome::Unknown,
                    )))
                    .await;
            }
        }
        for record in cursor.records.values() {
            events
                .emit(WalletEvent::TxDetected(record.tx_record(
                    entry.address_id,
                    cursor.tip_height,
                    TxOutcome::Success,
                )))
                .await;
        }
        self.follow_up(entry, cursor).await?;
        self.states.advance(entry.address_id, cursor).await
    }

    /// A multi-source send is reported only by its first source, which the engine recorded it
    /// under. Each source releases its own copy.
    async fn follow_up(&self, entry: &Watched, cursor: &Cursor) -> Result<(), ZcashError> {
        let events = self.events;
        let tip_height = cursor.tip_height;
        let mut finished = Vec::new();
        for send in self.states.held(entry.address_id) {
            let is_reporter = send.payment.sources[0].address_id == entry.address_id;
            if let Some(signed) = send.signed() {
                let listed = cursor.records.get(&signed.txid);
                let is_confirmed = listed.is_some_and(|record| record.height.is_some());
                let is_expired = cursor.is_complete
                    && tip_height > send.payment.expiry_height
                    && listed.is_none();
                let should_report = send.is_sent() && is_reporter;
                if is_expired && should_report {
                    let mut failed = Record::from_payment(&send.payment, &signed.txid).tx_record(
                        entry.address_id,
                        tip_height,
                        TxOutcome::Failed,
                    );
                    failed.amount = Amount::ZERO;
                    failed.fee = Some(Amount::ZERO);
                    events
                        .emit(WalletEvent::TxConfirmed(TxConfirmation {
                            txid: TxId::new(CHAIN, &signed.txid),
                            confirmations: 0,
                        }))
                        .await;
                    events.emit(WalletEvent::TxDetected(failed)).await;
                }
                if is_confirmed || is_expired {
                    finished.push(send.payment);
                } else if should_report && listed.is_none() {
                    let unresolved = Record::from_payment(&send.payment, &signed.txid);
                    events
                        .emit(WalletEvent::TxDetected(unresolved.tx_record(
                            entry.address_id,
                            tip_height,
                            TxOutcome::Unknown,
                        )))
                        .await;
                }
            } else if tip_height > send.payment.expiry_height {
                finished.push(send.payment);
            }
        }
        if !finished.is_empty() {
            self.states.settle(entry.address_id, &finished).await?;
        }
        Ok(())
    }
}
