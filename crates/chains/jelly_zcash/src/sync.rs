use std::collections::{BTreeMap, BTreeSet};
use std::mem::replace;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, SignedTx, TxId,
    TxOutcome, WalletEvent,
};
use tokio::time::timeout;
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

const TARGET: &str = "jelly::zcash::sync";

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
    read_to: BTreeMap<i64, u32>,
    /// Where the next pass goes on with the balances, and with the histories.
    next_balance: Option<i64>,
    next_history: Option<i64>,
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
    hashes: BTreeMap<u32, String>,
    progress: &'a mut Progress,
    clock: &'a dyn Clock,
    deadline: Deadline,
    events: &'a dyn EventSink,
    has_answer: bool,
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
    let tip = client.tip(clock).await?;
    let tip_height = u64::from(tip.height);
    let mut cursors = states.cursors(watched).await?;
    let own: BTreeSet<String> = watched.iter().map(|entry| entry.address.clone()).collect();
    let budget = deadline.remaining(clock);
    let quarter = clock.deadline_in(budget / 4);
    let half = clock.deadline_in(budget / 2);
    let three_quarters = clock.deadline_in(budget / 4 * 3);
    progress.unused.retain(|address, _| own.contains(address));
    let mut pass = Pass {
        client,
        states,
        tip: &tip,
        own: &own,
        hashes: BTreeMap::from([(tip.height, tip.hash.clone())]),
        progress,
        clock,
        deadline: half,
        events,
        has_answer: false,
    };
    let mut failure = None;
    let mut done = BTreeSet::new();
    let is_shared = watched.len() > 1;
    // Payments in flight first, since they hold money. None starts after a quarter of the pass or
    // goes on after three, so a slow address can't use up every pass. A lone address needs no share.
    for index in
        (0..watched.len()).filter(|index| is_shared && states.is_held(watched[*index].address_id))
    {
        if quarter.is_expired(clock) {
            break;
        }
        done.insert(index);
        let entry = &watched[index];
        let previous = cursors.remove(&entry.address_id).unwrap_or_default();
        let reading = async {
            let page = pass.newest(entry, &previous).await?;
            pass.sync_address(entry, &previous, page).await
        };
        match timeout(three_quarters.remaining(clock), reading).await {
            Ok(Ok(true)) => {}
            Ok(Err(error)) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Ok(Err(error @ ZcashError::Net(_))) => {
                failure.get_or_insert(error);
                break;
            }
            Ok(Err(error)) => return Err(error),
            Ok(Ok(false)) | Err(_) => break,
        }
    }
    pass.deadline = deadline;
    // Then the balances until half of the pass, since a history can take many passes. Both loops
    // move on before a read, so an address that ends the pass isn't the first of the next one.
    let mut pages = BTreeMap::new();
    for index in
        from_next(watched, pass.progress.next_balance).filter(|index| !done.contains(index))
    {
        if deadline.is_expired(clock) || (half.is_expired(clock) && !pages.is_empty()) {
            break;
        }
        pass.progress.next_balance = Some(watched[(index + 1) % watched.len()].address_id);
        let entry = &watched[index];
        let previous = cursors.remove(&entry.address_id).unwrap_or_default();
        let page = match pass.newest(entry, &previous).await {
            Ok(page) => Some(page),
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
                None
            }
            Err(error @ ZcashError::Net(_)) if !pages.is_empty() => {
                failure.get_or_insert(error);
                pages.insert(index, (previous, None));
                break;
            }
            Err(error) => return Err(error),
        };
        pages.insert(index, (previous, page));
    }
    let mut is_first = true;
    for index in
        from_next(watched, pass.progress.next_history).filter(|index| !done.contains(index))
    {
        if deadline.is_expired(clock) {
            break;
        }
        pass.progress.next_history = Some(watched[(index + 1) % watched.len()].address_id);
        let entry = &watched[index];
        let had_its_chance = is_first && pages.contains_key(&index);
        let read = match pages.remove(&index) {
            Some((previous, Some(page))) => pass.sync_address(entry, &previous, page).await,
            Some((_, None)) => continue,
            None => {
                let previous = cursors.remove(&entry.address_id).unwrap_or_default();
                match pass.newest(entry, &previous).await {
                    Ok(page) => pass.sync_address(entry, &previous, page).await,
                    Err(error) => Err(error),
                }
            }
        };
        match read {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
        let is_read = pass.progress.read_to.contains_key(&entry.address_id);
        if !is_read && !had_its_chance && deadline.is_expired(clock) {
            // It started too late to get far, and could in every pass.
            pass.progress.next_history = Some(entry.address_id);
            if is_first {
                pass.progress.next_balance = Some(entry.address_id);
            }
        }
        is_first = false;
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

fn from_next(watched: &[Watched], next: Option<i64>) -> impl Iterator<Item = usize> + use<> {
    let first = watched.iter().position(|entry| Some(entry.address_id) == next).unwrap_or(0);
    (first..watched.len()).chain(0..first)
}

/// The endpoints answered, so they can still serve another address.
fn is_answer(error: &ZcashError) -> bool {
    match error {
        ZcashError::Net(error) => error.has_answer(),
        ZcashError::Protocol | ZcashError::Invalid(_) => true,
        ZcashError::Address(_)
        | ZcashError::Expired
        | ZcashError::Funds { .. }
        | ZcashError::Dust { .. }
        | ZcashError::FeeBelowMinimum { .. }
        | ZcashError::FeeAboveMaximum { .. }
        | ZcashError::Held(_)
        | ZcashError::Key(_)
        | ZcashError::Storage(_)
        | ZcashError::Clock(_)
        | ZcashError::Internal(_) => false,
    }
}

impl Pass<'_> {
    /// The balance, and the first page of the history with it.
    async fn newest(&mut self, entry: &Watched, previous: &Cursor) -> Result<History, ZcashError> {
        let tip = self.tip;
        if previous.tip_height > tip.height {
            // A reorganization hardly ever ends below the tip it replaced, so this endpoint is most
            // likely behind.
            let fresh_age_secs = tip.fresh_age_secs(self.clock)?;
            if !fresh_age_secs.is_some_and(|age| tip.disproves(previous.tip_height, age)) {
                self.client.expect_height(previous.tip_height);
                return Err(NOT_UP_TO_DATE);
            }
            self.client.expect_height(tip.height);
        }
        let newest = self.client.history_page(&entry.address, 1).await?;
        if newest.next_page().is_none() {
            newest.check_count()?;
        }
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: entry.address_id,
            asset: AssetId::Native(CHAIN),
            balance: Amount::from(newest.balance_zat),
        }));
        if !replace(&mut self.has_answer, true) {
            self.events.try_emit(WalletEvent::SyncProgress(ChainSyncProgress::at_tip(
                CHAIN,
                u64::from(tip.height),
                false,
            )));
        }
        Ok(newest)
    }

    /// Returns whether the endpoints still answer.
    async fn sync_address(
        &mut self,
        entry: &Watched,
        previous: &Cursor,
        newest: History,
    ) -> Result<bool, ZcashError> {
        let tip = self.tip;
        let is_chain_shorter = previous.tip_height > tip.height;
        self.progress.read_to.remove(&entry.address_id);
        let is_same_chain = previous.tip_height > 0
            && !is_chain_shorter
            && self.has_block(previous.tip_height, &previous.tip_hash).await?;
        let can_reuse = if is_same_chain {
            let Some(is_read_for_own) = self.is_read_for_own(&previous.own).await? else {
                return Ok(true);
            };
            is_read_for_own
        } else {
            false
        };
        let Some(history) = self.history(entry, newest).await? else {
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
            self.commit(entry, previous, draft, &history, is_complete).await?;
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
            Err(ZcashError::Net(error)) if has_new => Ok(error.has_answer()),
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

    async fn history(
        &mut self,
        entry: &Watched,
        newest: History,
    ) -> Result<Option<History>, ZcashError> {
        let address_id = entry.address_id;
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
            let is_final =
                |record: &Record| record.is_settled(tip.height) && record.is_reward.is_some();
            if draft.records.get(txid).is_some_and(is_final) {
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
                    let known =
                        draft.unverified.remove(txid).or_else(|| draft.records.remove(txid));
                    let spelling = self
                        .states
                        .sent_to(entry.address_id, txid)
                        .or_else(|| known.and_then(|known| known.counterparty));
                    draft.records.insert(txid.clone(), record.spelled(spelling));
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
        // With nothing else read for it, the only page is as current as another read of it.
        let is_current = read_pages.is_empty() && cache.is_empty() && history.total_pages <= 1;
        // A busy address can change during every pass, so what this one read still counts.
        let is_unchanged = is_current
            || history.is_continued_from(&self.client.history_page(&entry.address, 1).await?);
        if self.client.block_hash(tip.height).await? != tip.hash {
            return Err(ZcashError::Protocol);
        }
        Ok(is_unchanged)
    }

    /// Whether records read for `read_for` say what they would for the wallet's addresses now. One
    /// added since changes none while no transaction names it. `None` when the pass ends first.
    async fn is_read_for_own(
        &mut self,
        read_for: &BTreeSet<String>,
    ) -> Result<Option<bool>, ZcashError> {
        if read_for.is_empty() || !read_for.is_subset(self.own) {
            return Ok(Some(false));
        }
        let own = self.own;
        let unused = &mut self.progress.unused;
        for address in own.difference(read_for) {
            if !unused.contains_key(address) {
                if self.deadline.is_expired(self.clock) {
                    return Ok(None);
                }
                // Counts as used until it answers, so one that never does can't end every pass.
                unused.insert(address.clone(), false);
                unused.insert(address.clone(), self.client.is_unused(address).await?);
            }
            if !unused[address] {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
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
        let mut unlisted = Vec::new();
        for send in states.held(entry.address_id) {
            let is_past_expiry = tip_height > send.payment.expiry_height;
            let Some(signed) = send.signed() else {
                if is_past_expiry {
                    finished.push(send.payment);
                }
                continue;
            };
            let txid = signed.txid.value();
            let listed = records.get(txid);
            let is_absent = listed.is_none() && !unverified.contains_key(txid);
            let is_expired = is_complete && is_past_expiry && is_absent;
            // The engine recorded it under its first source. Any other source it was seen under has
            // a record of its own here.
            let is_missing = send.is_sent()
                && send.payment.sources[0].address_id == entry.address_id
                && is_absent;
            if is_missing && is_complete && tip_height < send.payment.expiry_height {
                unlisted.push(signed.clone());
            }
            let should_report =
                is_missing && !dropped.contains_key(txid) && !expired.contains_key(txid);
            if should_report {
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
        states.advance(entry.address_id, &cursor).await?;
        for signed in unlisted {
            self.offer_again(&signed).await;
        }
        Ok(())
    }

    /// The server may have lost the payment, or the app stopped before it left.
    async fn offer_again(&self, signed: &SignedTx) {
        if self.deadline.is_expired(self.clock) {
            return;
        }
        let offered = self.client.rebroadcast(&hex::encode(signed.raw.as_bytes())).await;
        if let Err(error) = offered {
            tracing::debug!(
                target: TARGET,
                txid = signed.txid.value(),
                %error,
                "no endpoint took a payment its history does not list"
            );
        }
    }
}
