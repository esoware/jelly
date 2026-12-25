use std::collections::{BTreeMap, BTreeSet};

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, TxId, TxOutcome,
    WalletEvent,
};
use tokio::sync::OnceCell;
use zcash_primitives::transaction::{Transaction, coinbase::is_coinbase};
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::client::{History, ListedTx, NOT_UP_TO_DATE, Tip, TxCache, ZcashClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, SCAN_VERSION};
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

// Zebra undoes at most this many blocks in a reorganization, and zcashd fewer.
const MAX_REORG_BLOCKS: u32 = 1_000;

/// What one pass leaves for the next. A pass can be dropped at any read, so it's kept up to date
/// in place.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    /// Previous outputs of history transactions not yet summarized, so a transaction with more
    /// inputs than one pass can fetch resumes on the next pass.
    previous_outputs: BTreeMap<OutPoint, TxOut<Zatoshis>>,
    /// Histories with more pages or transactions than one pass can read.
    histories: BTreeMap<i64, History>,
    /// The tip each address was last read up to.
    read_to: BTreeMap<i64, u32>,
    /// Where the next pass starts, so an address that uses up a pass can't starve the others.
    next_address_id: Option<i64>,
    /// The addresses each settled transaction was already reported under. Taking one back clears its
    /// rows under every address, so then it's reported again wherever it's still listed.
    reported: BTreeMap<String, BTreeSet<i64>>,
}

struct Pass<'a> {
    client: &'a ZcashClient,
    states: &'a States,
    tip: &'a Tip,
    /// Read only once an address was last read at a higher tip.
    fresh_tip_age_secs: OnceCell<Option<i64>>,
    own: &'a BTreeSet<String>,
    /// Asked once per address the user added, whichever histories were read without it.
    unused: BTreeMap<&'a str, bool>,
    /// Block hashes by height. Most addresses were last read at the same tip.
    hashes: BTreeMap<u32, String>,
    progress: &'a mut Progress,
    clock: &'a dyn Clock,
    deadline: Deadline,
    events: &'a dyn EventSink,
}

struct Draft {
    records: BTreeMap<String, Record>,
    unverified: BTreeMap<String, Record>,
    has_new: bool,
}

pub(crate) async fn run(
    client: &ZcashClient,
    states: &States,
    watched: &[Watched],
    progress: &mut Progress,
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, ZcashError> {
    states.ensure_readable()?;
    let tip = client.tip().await?;
    let tip_height = u64::from(tip.height);
    let own: BTreeSet<String> = watched.iter().map(|entry| entry.address.clone()).collect();
    let first = watched
        .iter()
        .position(|entry| progress.next_address_id == Some(entry.address_id))
        .unwrap_or_default();
    let mut pass = Pass {
        client,
        states,
        tip: &tip,
        fresh_tip_age_secs: OnceCell::new(),
        own: &own,
        unused: BTreeMap::new(),
        hashes: BTreeMap::from([(tip.height, tip.hash.clone())]),
        progress,
        clock,
        deadline,
        events,
    };
    let mut failure = None;
    for position in first..first + watched.len() {
        if deadline.is_expired(clock) {
            break;
        }
        let entry = &watched[position % watched.len()];
        let next = &watched[(position + 1) % watched.len()];
        pass.progress.next_address_id = Some(next.address_id);
        match pass.sync_address(entry).await {
            Ok(true) => {}
            Ok(false) => break,
            // Another address's history may still be readable.
            Err(error @ (ZcashError::Protocol | ZcashError::Invalid(_))) => {
                failure.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        }
        if position == first {
            events.try_emit(WalletEvent::SyncProgress(ChainSyncProgress::at_tip(
                CHAIN, tip_height, false,
            )));
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let read_to: Option<Vec<u32>> =
        watched.iter().map(|entry| progress.read_to.get(&entry.address_id).copied()).collect();
    let Some(read_to) = read_to else {
        return Ok(ChainSyncProgress::at_tip(CHAIN, tip_height, false));
    };
    progress.previous_outputs.clear();
    let synced_height = read_to.into_iter().min().map_or(tip_height, u64::from);
    Ok(ChainSyncProgress {
        synced_height: Some(synced_height),
        ..ChainSyncProgress::at_tip(CHAIN, tip_height, true)
    })
}

impl Pass<'_> {
    /// Returns whether the endpoints still answer.
    async fn sync_address(&mut self, entry: &Watched) -> Result<bool, ZcashError> {
        let tip = self.tip;
        let previous = self.states.cursor(entry.address_id).await?;
        let is_chain_shorter = previous.tip_height > tip.height;
        if is_chain_shorter {
            // A reorganization hardly ever ends below the tip it replaced, so this endpoint is most
            // likely missing blocks that an earlier pass read.
            let read_age = || self.client.fresh_age_secs(tip, self.clock);
            let fresh_age_secs = *self.fresh_tip_age_secs.get_or_try_init(read_age).await?;
            if !fresh_age_secs.is_some_and(|age| tip.disproves(previous.tip_height, age)) {
                self.client.expect_height(previous.tip_height);
                return Err(NOT_UP_TO_DATE);
            }
            self.client.expect_height(tip.height);
        }
        self.progress.read_to.remove(&entry.address_id);
        let is_same_chain = previous.tip_height > 0
            && !is_chain_shorter
            && self.has_block(previous.tip_height, &previous.tip_hash).await?;
        let can_reuse = is_same_chain && self.is_read_for_own(&previous.own).await?;
        let Some(history) = self.history(entry).await? else {
            return Ok(true);
        };
        let mut unverified = previous.unverified.clone();
        let mut records = previous.records.clone();
        if !is_same_chain {
            let fixed_height = if is_chain_shorter {
                0
            } else {
                previous.tip_height.saturating_sub(MAX_REORG_BLOCKS)
            };
            for record in records.values_mut().chain(unverified.values_mut()) {
                record.height = record.height.filter(|height| *height <= fixed_height);
            }
        }
        if !can_reuse {
            unverified.append(&mut records);
        }
        let mut draft = Draft { records, unverified, has_new: false };
        let read = self.read(entry, &history, &mut draft).await;
        let is_complete = matches!(read, Ok(true));
        let has_new = draft.has_new;
        if read.is_ok() || has_new {
            self.commit(entry, &previous, draft, &history, is_complete).await?;
        }
        if is_complete {
            self.progress.read_to.insert(entry.address_id, tip.height);
        } else {
            self.progress.histories.insert(entry.address_id, history);
        }
        match read {
            Ok(_) => Ok(true),
            // With nothing new it's returned, so a broken endpoint doesn't look like an endless
            // partial sync.
            Err(ZcashError::Net(_)) if has_new => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn has_block(&mut self, height: u32, hash: &str) -> Result<bool, ZcashError> {
        if let Some(known) = self.hashes.get(&height) {
            return Ok(known == hash);
        }
        let answer = self.client.block_hash(height).await?;
        let is_same = answer == hash;
        self.hashes.insert(height, answer);
        Ok(is_same)
    }

    /// `None` when time runs out first. The next pass goes on from the pages already read.
    async fn history(&mut self, entry: &Watched) -> Result<Option<History>, ZcashError> {
        let address_id = entry.address_id;
        let newest = self.client.history_page(&entry.address, 1).await?;
        if newest.next_page().is_none() {
            newest.check_count()?;
        }
        // Before the rest, so neither a long history nor a transaction this build can't decode
        // hides the balance.
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id,
            asset: AssetId::Native(CHAIN),
            balance: Amount::from(newest.balance_zat),
        }));
        let histories = &mut self.progress.histories;
        histories.retain(|id, held| *id != address_id || held.is_continued_from(&newest));
        let history = histories.entry(address_id).or_insert(newest);
        while let Some(page) = history.next_page() {
            if self.deadline.is_expired(self.clock) {
                return Ok(None);
            }
            history.extend(self.client.history_page(&entry.address, page).await?)?;
        }
        let Some(history) = self.progress.histories.remove(&address_id) else {
            return Ok(None);
        };
        history.check_count()?;
        Ok(Some(history))
    }

    /// Returns whether it read every transaction and none changed meanwhile.
    async fn read(
        &mut self,
        entry: &Watched,
        history: &History,
        draft: &mut Draft,
    ) -> Result<bool, ZcashError> {
        let tip = self.tip;
        let mut cache = TxCache::new();
        let mut fetched_count: usize = 0;
        let mut listed = BTreeMap::new();
        let mut read_pages = BTreeSet::new();
        let mut has_unreadable = false;
        for (position, txid) in history.txids.iter().enumerate() {
            if draft.records.get(txid).is_some_and(|record| record.is_settled(tip.height)) {
                draft.unverified.remove(txid);
                continue;
            }
            let page = position / TXS_PER_PAGE + 1;
            if !listed.contains_key(txid) && !read_pages.contains(&page) {
                if read_pages.len() >= MAX_PAGES_PER_PASS || self.deadline.is_expired(self.clock) {
                    return Ok(false);
                }
                read_pages.insert(page);
                listed = self.client.history_txs(&entry.address, page).await.unwrap_or_default();
            }
            let read = if let Some(ListedTx { info, spent }) = listed.remove(txid) {
                record::summarize(&info.up_to(tip.height), &entry.address, self.own, &spent)
                    .map(Some)
            } else {
                if fetched_count >= MAX_FETCHES_PER_PASS || self.deadline.is_expired(self.clock) {
                    return Ok(false);
                }
                fetched_count += 1;
                self.record(txid, &entry.address, &mut cache).await
            };
            match read {
                Ok(Some(record)) => {
                    draft.unverified.remove(txid);
                    draft.records.insert(txid.clone(), record);
                    draft.has_new = true;
                }
                Ok(None) => return Ok(false),
                // The transactions after it can still be read.
                Err(ZcashError::Protocol) => has_unreadable = true,
                Err(error) => return Err(error),
            }
        }
        if has_unreadable {
            return Err(ZcashError::Protocol);
        }
        // With nothing read since, the only page is as current as another read of it.
        let is_current = read_pages.is_empty() && fetched_count == 0 && history.is_one_page();
        // A busy address can change during every pass, so what this one read still counts.
        let is_unchanged = is_current
            || history.is_continued_from(&self.client.history_page(&entry.address, 1).await?);
        if self.client.block_hash(tip.height).await? != tip.hash {
            return Err(ZcashError::Protocol);
        }
        Ok(is_unchanged)
    }

    /// Whether records read for `read_for` say what they would for the wallet's addresses now. One
    /// added since changes none while no transaction names it.
    async fn is_read_for_own(&mut self, read_for: &BTreeSet<String>) -> Result<bool, ZcashError> {
        if read_for.is_empty() || !read_for.is_subset(self.own) {
            return Ok(false);
        }
        let own = self.own;
        for address in own.iter().filter(|address| !read_for.contains(*address)) {
            let is_unused = if let Some(&known) = self.unused.get(address.as_str()) {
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
        let info = self.client.tx(txid, cache).await?.up_to(self.tip.height);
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
                let output = if let Some(output) = self.progress.previous_outputs.get(point) {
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
                    self.progress.previous_outputs.insert(point.clone(), output.clone());
                    output
                };
                if outputs.insert(point.clone(), output).is_some() {
                    return Err(ZcashError::Protocol);
                }
            }
        }
        self.progress.previous_outputs.retain(|point, _| !outputs.contains_key(point));
        Ok(Some(outputs))
    }

    async fn commit(
        &mut self,
        entry: &Watched,
        previous: &Cursor,
        draft: Draft,
        history: &History,
        is_complete: bool,
    ) -> Result<(), ZcashError> {
        let Self { states, events, .. } = *self;
        let tip_height = self.tip.height;
        let Draft { mut records, mut unverified, .. } = draft;
        let mut gone = BTreeMap::new();
        if is_complete {
            let listed: BTreeSet<&str> = history.txids.iter().map(String::as_str).collect();
            unverified.extend(records.extract_if(.., |txid, _| !listed.contains(txid.as_str())));
            // One mined where no reorganization can reach is still mined, whatever the endpoint
            // leaves out.
            gone.extend(unverified.extract_if(.., |_, record| record.height.is_none()));
        }
        let mut dropped = previous.dropped.clone();
        dropped.retain(|txid, _| !records.contains_key(txid));
        for (txid, record) in gone {
            events.emit(WalletEvent::TxDropped(TxId::new(CHAIN, &txid))).await;
            self.progress.reported.remove(&txid);
            if !record.has_expired(tip_height) {
                let unknown = record.tx_record(entry.address_id, tip_height, TxOutcome::Unknown);
                events.emit(WalletEvent::TxDetected(unknown)).await;
            }
            dropped.insert(txid, record);
        }
        let mut expired = BTreeMap::new();
        if is_complete {
            expired.extend(dropped.extract_if(.., |_, record| record.has_expired(tip_height)));
        }
        for record in expired.values() {
            let failed = record.failed(entry.address_id, tip_height);
            events.emit(WalletEvent::TxDetected(failed)).await;
        }
        for (txid, record) in &records {
            let is_repeated = record.is_settled(tip_height)
                && !self
                    .progress
                    .reported
                    .entry(txid.clone())
                    .or_default()
                    .insert(entry.address_id);
            // The stored cursor holds only records whose rows were stored before it.
            if is_repeated && previous.records.get(txid) == Some(record) {
                continue;
            }
            let mined = record.tx_record(entry.address_id, tip_height, TxOutcome::Success);
            events.emit(WalletEvent::TxDetected(mined)).await;
        }

        let mut finished = Vec::new();
        for send in states.held(entry.address_id) {
            let is_past_expiry = tip_height > send.payment.expiry_height;
            let Some(signed) = send.signed() else {
                if is_past_expiry {
                    finished.push(send.payment);
                }
                continue;
            };
            let listed = records.get(&signed.txid);
            let is_absent = listed.is_none() && !unverified.contains_key(&signed.txid);
            let is_expired = is_complete && is_past_expiry && is_absent;
            // The engine recorded it under its first source. Any other source it was seen under has
            // a record of its own here.
            let should_report = send.is_sent()
                && send.payment.sources[0].address_id == entry.address_id
                && is_absent
                && !dropped.contains_key(&signed.txid)
                && !expired.contains_key(&signed.txid);
            if should_report {
                let record = Record::from_payment(&send.payment, &signed.txid);
                let reported = if is_expired {
                    events.emit(WalletEvent::TxDropped(TxId::new(CHAIN, &signed.txid))).await;
                    self.progress.reported.remove(&signed.txid);
                    record.failed(entry.address_id, tip_height)
                } else {
                    record.tx_record(entry.address_id, tip_height, TxOutcome::Unknown)
                };
                events.emit(WalletEvent::TxDetected(reported)).await;
            }
            // One confirmation isn't the end, because a reorganization can still undo it.
            if is_expired || listed.is_some_and(|record| record.is_settled(tip_height)) {
                finished.push(send.payment);
            }
        }
        if !finished.is_empty() {
            states.settle(entry.address_id, &finished).await?;
        }
        dropped.retain(|_, record| record.can_expire());
        let cursor = Cursor {
            version: SCAN_VERSION,
            tip_height,
            tip_hash: self.tip.hash.clone(),
            records,
            unverified,
            dropped,
            is_complete,
            own: self.own.clone(),
        };
        states.advance(entry.address_id, &cursor).await
    }
}
