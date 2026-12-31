use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, SendStage, TxId,
    TxOutcome, WalletEvent,
};
use zcash_primitives::transaction::{Transaction, coinbase::is_coinbase};
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::client::{History, ListedTx, NOT_UP_TO_DATE, Tip, TxCache, ZcashClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, SCAN_VERSION};
use crate::error::ZcashError;
use crate::payload::txid_text;
use crate::record::{self, Record, is_settled};
use crate::route::TXS_PER_PAGE;
use crate::state::States;
use crate::watched::Watched;

/// Reads are two seconds apart, so this many pages leave room for the rest of the pass.
const MAX_PAGES_PER_PASS: usize = 40;

// Zebra undoes at most this many blocks in a reorganization, and zcashd fewer.
const MAX_REORG_BLOCKS: u32 = 1_000;

/// Kept up to date in place, since a pass can be dropped at any read.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    /// Lets a transaction with more inputs than one pass can fetch resume on the next pass.
    previous_outputs: BTreeMap<OutPoint, TxOut<Zatoshis>>,
    histories: BTreeMap<i64, History>,
    /// The addresses whose whole history was read when a pass last reached them.
    read: BTreeSet<i64>,
    /// Rotates, so an address that uses up a pass can't starve the others.
    next_address_id: Option<i64>,
    /// Asked once per address the user added, whichever histories were read without it.
    unused: BTreeMap<String, bool>,
    /// The addresses each settled transaction was reported under. Taking one back clears its rows
    /// under every address, so each reports it again.
    reported: BTreeMap<String, BTreeSet<i64>>,
}

struct Pass<'a> {
    client: &'a ZcashClient,
    states: &'a States,
    tip: &'a Tip,
    own: &'a BTreeSet<String>,
    cursors: BTreeMap<i64, Cursor>,
    /// The first page of each history, read ahead for the balance.
    newest: BTreeMap<i64, History>,
    hashes: BTreeMap<u32, String>,
    /// The chain still held the tip after the last read of an address.
    is_tip_checked: bool,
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
    states.sends.ensure_readable()?;
    let tip = client.tip(clock).await?;
    let tip_height = u64::from(tip.height);
    let cursors = states.cursors(watched).await?;
    let seen_height = cursors.values().map(|cursor| cursor.tip_height).max().unwrap_or_default();
    if seen_height > tip.height {
        // A reorganization hardly ever ends below the tip it replaced, so this endpoint is most
        // likely behind.
        if !tip.fresh_age_secs(clock)?.is_some_and(|age| tip.disproves(seen_height, age)) {
            client.expect_height(seen_height).await;
            return Err(NOT_UP_TO_DATE);
        }
        client.expect_height(tip.height).await;
    }
    states.sends.release_unsent(|held| is_settled(held.payment.expiry_height, tip.height));
    let own: BTreeSet<String> = watched.iter().map(|entry| entry.address.clone()).collect();
    let first = watched
        .iter()
        .position(|entry| progress.next_address_id == Some(entry.address_id))
        .unwrap_or_default();
    let mut pass = Pass {
        client,
        states,
        tip: &tip,
        own: &own,
        cursors,
        newest: BTreeMap::new(),
        hashes: BTreeMap::from([(tip.height, tip.hash.clone())]),
        is_tip_checked: false,
        progress,
        clock,
        deadline,
        events,
    };
    // Every balance before a history, which can take many passes, but within half of this one.
    let half = clock.deadline_in(deadline.remaining(clock) / 2);
    for entry in watched.iter().cycle().skip(first).take(watched.len()) {
        if half.is_expired(clock) {
            break;
        }
        match pass.newest(entry).await {
            Ok(page) => {
                pass.newest.insert(entry.address_id, page);
            }
            Err(ZcashError::Net(error)) if !error.has_answer() => break,
            // The history loop asks again and reports this.
            Err(_) => {}
        }
    }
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
            Err(ZcashError::Net(error)) if error.has_answer() => {
                failure.get_or_insert(ZcashError::Net(error));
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
    let is_complete = watched.iter().all(|entry| progress.read.contains(&entry.address_id));
    if is_complete {
        progress.previous_outputs.clear();
        progress.unused.clear();
    }
    Ok(ChainSyncProgress::at_tip(CHAIN, tip_height, is_complete))
}

impl Pass<'_> {
    /// The balance, and with it the first page of the history.
    async fn newest(&mut self, entry: &Watched) -> Result<History, ZcashError> {
        if let Some(newest) = self.newest.remove(&entry.address_id) {
            return Ok(newest);
        }
        let newest = self.client.history_page(&entry.address, 1).await?;
        self.is_tip_checked = false;
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
            entry.address_id,
            AssetId::Native(CHAIN),
            Amount::from(newest.balance_zat),
        )));
        Ok(newest)
    }

    /// Returns whether the endpoints still answer.
    async fn sync_address(&mut self, entry: &Watched) -> Result<bool, ZcashError> {
        let tip = self.tip;
        let mut previous = self.cursors.remove(&entry.address_id).unwrap_or_default();
        let is_chain_shorter = previous.tip_height > tip.height;
        self.progress.read.remove(&entry.address_id);
        let is_same_chain = previous.tip_height > 0
            && !is_chain_shorter
            && self.has_block(previous.tip_height, &previous.tip_hash).await?;
        let can_reuse = is_same_chain && self.is_read_for_own(&previous.own).await?;
        let Some(history) = self.history(entry).await? else {
            return Ok(true);
        };
        let mut unverified = take(&mut previous.unverified);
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
            self.commit(entry, previous, draft, &history, is_complete).await?;
        }
        if is_complete {
            self.progress.read.insert(entry.address_id);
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

    async fn history(&mut self, entry: &Watched) -> Result<Option<History>, ZcashError> {
        let address_id = entry.address_id;
        let newest = self.newest(entry).await?;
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

    async fn read(
        &mut self,
        entry: &Watched,
        history: &History,
        draft: &mut Draft,
    ) -> Result<bool, ZcashError> {
        let tip = self.tip;
        let mut cache = TxCache::new();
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
                if self.deadline.is_expired(self.clock) {
                    return Ok(false);
                }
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
        let is_current = read_pages.is_empty() && cache.is_empty() && history.total_pages <= 1;
        // A busy address can change during every pass, so what this one read still counts.
        let is_unchanged = is_current
            || history.is_continued_from(&self.client.history_page(&entry.address, 1).await?);
        // One check covers every address read before it.
        if !is_current || !self.is_tip_checked {
            self.is_tip_checked = self.client.block_hash(tip.height).await? == tip.hash;
            if !self.is_tip_checked {
                return Err(ZcashError::Protocol);
            }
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
            let is_unused = if let Some(&known) = self.progress.unused.get(address) {
                known
            } else {
                let answer = self.client.is_unused(address).await?;
                self.is_tip_checked = false;
                self.progress.unused.insert(address.clone(), answer);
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
        previous: Cursor,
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
        let mut dropped = previous.dropped;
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

        let mut unlisted = Vec::new();
        for send in states.sends.at(entry.address_id) {
            let SendStage::Sent(signed) = &send.stage else { continue };
            let txid = signed.txid.value();
            let listed = records.get(txid);
            let is_absent = listed.is_none() && !unverified.contains_key(txid);
            let is_expired =
                is_complete && is_settled(send.payment.expiry_height, tip_height) && is_absent;
            // The engine recorded it under its first source. Any other source it was seen under has
            // a record of its own here.
            let is_missing = send.payment.sources[0].address_id == entry.address_id && is_absent;
            if is_missing && is_complete && tip_height < send.payment.expiry_height {
                unlisted.push(signed.clone());
            }
            if is_missing && !dropped.contains_key(txid) && !expired.contains_key(txid) {
                let record = Record::from_payment(&send.payment, txid);
                let reported = if is_expired {
                    events.emit(WalletEvent::TxDropped(signed.txid.clone())).await;
                    self.progress.reported.remove(txid);
                    record.failed(entry.address_id, tip_height)
                } else {
                    record.tx_record(entry.address_id, tip_height, TxOutcome::Unknown)
                };
                events.emit(WalletEvent::TxDetected(reported)).await;
            }
            let is_over = if is_expired {
                // Settling ends it under every source, and only the first reports an expiry.
                // Earlier releases settled each on its own, so the first may no longer hold it.
                let mut sources = send.payment.sources.iter().map(|source| source.address_id);
                let holder = sources.find(|&source| states.sends.at(source).contains(&send));
                holder == Some(entry.address_id)
            } else {
                // One confirmation isn't the end, because a reorganization can still undo it.
                listed.is_some_and(|record| record.is_settled(tip_height))
            };
            if is_over {
                states.sends.settle(&signed.txid).await?;
            }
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
        states.advance(entry.address_id, &cursor).await?;
        // The server may have lost the payment, or the app stopped before it left.
        for signed in unlisted {
            let raw_hex = hex::encode(signed.raw.as_bytes());
            let _ = self.client.broadcast(&raw_hex, signed.txid.value()).await;
        }
        Ok(())
    }
}
