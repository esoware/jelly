use std::collections::{HashMap, HashSet};
use std::mem;

use jelly_core::{Deadline, EventSink, TxId, TxRecordBuilder, WalletEvent};
use serde::de::DeserializeOwned;

use crate::config::CHAIN;
use crate::cursor::{Inclusion, Resume, Stream, StreamCursor};
use crate::error::TronError;
use crate::gate::{Explained, Gate};
use crate::history::{InternalRow, NativeRow, Page, Recorded, Row, TokenRow, TokenTx, place};
use crate::rpc::{Head, TransactionInfo};
use crate::sync::PassInputs;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::walk";

/// Swallows failures, since the `/v1` routes have one host, which may be down or out of budget.
pub(crate) async fn run(
    inputs: &PassInputs<'_>,
    entry: &Watched,
    head: &Head,
    deadline: Deadline,
    events: &dyn EventSink,
    gate: &mut Gate,
    has_own_send: bool,
) {
    let mut walk = AddressWalk {
        inputs: *inputs,
        entry,
        head,
        deadline,
        events,
        gate,
        heights: HashMap::new(),
        whole_txids: HashSet::new(),
        unplaced_txids: HashSet::new(),
        fresh: HashMap::new(),
        listed: HashMap::new(),
        unsettled: Vec::new(),
        finished_txids: Vec::new(),
        explained: Explained::default(),
    };
    for stream in Stream::ALL {
        let cursor = inputs.states.cursor(entry.address_id, stream);
        if !walk.gate.is_due(stream, &cursor, &walk.explained, has_own_send, inputs.clock) {
            continue;
        }
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let walked = walk.stream(stream, cursor).await;
        walk.gate.schedule_reread(stream, walked.is_ok(), inputs.clock);
        if let Err(error) = walked {
            tracing::warn!(
                target: TARGET,
                address_id = entry.address_id,
                route = stream.route().as_str(),
                %error,
                "this history stream was not walked this pass"
            );
        }
    }
    walk.gate.reconcile(&walk.explained);
}

struct AddressWalk<'a> {
    inputs: PassInputs<'a>,
    entry: &'a Watched,
    head: &'a Head,
    deadline: Deadline,
    events: &'a dyn EventSink,
    gate: &'a mut Gate,
    /// A TRC-20 row names no block, so a height from the native stream, walked first, saves a
    /// receipt lookup.
    heights: HashMap<String, u64>,
    whole_txids: HashSet<String>,
    unplaced_txids: HashSet<String>,
    /// The block times of the forward rows this stream's walk reported placed.
    fresh: HashMap<String, i64>,
    /// The block times of every row on the forward pages this stream's walk read.
    listed: HashMap<String, Option<i64>>,
    /// The rows this stream's walk reported in blocks a fork could still drop.
    unsettled: Vec<Inclusion>,
    /// The rows of the pages this stream's walk finished.
    finished_txids: Vec<String>,
    explained: Explained,
}

impl AddressWalk<'_> {
    async fn stream(&mut self, stream: Stream, mut cursor: StreamCursor) -> Result<(), TronError> {
        let states = self.inputs.states;
        let address_id = self.entry.address_id;
        let before = cursor.clone();
        self.gate.reported.entry(stream).or_default().forget_unless_stored(&before);
        self.fresh.clear();
        self.listed.clear();
        self.unsettled.clear();
        self.finished_txids.clear();

        // A page that fails leaves the cursor before it, so progress up to it still saves.
        let mut walked = self.forward(stream, &mut cursor).await;
        if walked.is_ok() && !cursor.is_complete {
            walked = self.backfill(stream, &mut cursor).await;
        }
        for inclusion in mem::take(&mut self.unsettled) {
            cursor.note_unsettled(inclusion);
        }

        if cursor != before {
            states.set_cursor(address_id, stream, cursor.clone());
            states.persist_scan(address_id).await?;
            let fresh = mem::take(&mut self.fresh);
            self.gate.reported.entry(stream).or_default().add(cursor, fresh);
        }
        let lookups = self.gate.lookups.entry(stream).or_default();
        for txid in &self.finished_txids {
            lookups.forget(txid);
        }
        walked
    }

    fn is_reported(&self, stream: Stream, txid: &str) -> bool {
        self.gate.reported.get(&stream).is_some_and(|reported| reported.contains(txid))
    }

    async fn forward(
        &mut self,
        stream: Stream,
        cursor: &mut StreamCursor,
    ) -> Result<(), TronError> {
        let has_prior_frontier = cursor.newest.is_some() || cursor.newest_millis.is_some();
        let tip_millis = self.head.block.timestamp_millis;
        let is_from_newest = cursor.resume.is_none();
        let (mut position, mut newest, began_millis) = match cursor.resume.clone() {
            Some(Resume { fingerprint, newest, newest_millis, began_millis }) => (
                Some(fingerprint),
                newest.map(|txid| (txid, newest_millis)),
                // One stored without it began no earlier than the block of its newest row.
                began_millis.or(newest_millis).unwrap_or(tip_millis),
            ),
            None => (None, None, tip_millis),
        };
        let mut walked = Ok(());
        let mut has_read = false;
        let mut oldest_millis = None;
        let mut is_caught_up = false;
        let mut has_ended = false;
        for _ in 0..self.inputs.config.forward_budget() {
            let page = match self.read_page(stream, position.as_deref(), Some(&*cursor)).await {
                Ok(page) => page,
                Err(error) => {
                    walked = Err(error);
                    break;
                }
            };
            has_read = true;
            // A row with no block pulls the frontier below it, overriding an earlier page.
            if page.has_unplaced || newest.is_none() {
                newest = page.newest;
            }
            oldest_millis = page.oldest_millis.or(oldest_millis);
            is_caught_up = page.is_caught_up;
            position = page.next;
            has_ended = page.row_count == 0 || position.is_none();
            if is_caught_up || has_ended || self.deadline.is_expired(self.inputs.clock) {
                break;
            }
        }
        if !has_read {
            return walked;
        }

        // Moving the frontier over unreported history would lose it for good, while duplicate
        // records are harmless. A walk short of the frontier saves where it stopped instead.
        if has_prior_frontier
            && !is_caught_up
            && !has_ended
            && let Some(position) = position
        {
            let (txid, timestamp_millis) = newest.unzip();
            cursor.resume = Some(Resume {
                fingerprint: position,
                newest: txid,
                newest_millis: timestamp_millis.flatten(),
                began_millis: Some(began_millis),
            });
        } else {
            cursor.resume = None;
            if let Some((txid, timestamp_millis)) = newest {
                cursor.advance_forward(&txid, timestamp_millis, began_millis);
            } else if !has_prior_frontier && let Some(oldest_millis) = oldest_millis {
                cursor.hold_forward(oldest_millis, began_millis);
            }
            if !is_caught_up && has_ended {
                // A backfill that stopped above more rows knows better than a list that seems to
                // end sooner, and finds the end by itself.
                if cursor.backfill.is_none() {
                    cursor.finish_backfill();
                }
            } else if !is_caught_up {
                cursor.backfill_from(position.as_deref());
            }
        }
        if walked.is_ok() && is_from_newest {
            let listed_since = if has_ended { Some(i64::MIN) } else { oldest_millis };
            self.settle(stream, cursor, listed_since).await;
        }
        walked
    }

    /// Takes a row back when its block should have settled by now and the list, read down to it,
    /// has dropped it. A fork can do that to any block that isn't solidified.
    async fn settle(
        &mut self,
        stream: Stream,
        cursor: &mut StreamCursor,
        listed_since: Option<i64>,
    ) {
        for inclusion in mem::take(&mut cursor.unsettled) {
            let Inclusion { ref txid, height, timestamp_millis } = inclusion;
            let has_settled = self.head.block.has_settled(height);
            if let Some(listed_millis) = self.listed.get(txid) {
                // One listed in another block was reported again there.
                if !has_settled && *listed_millis == Some(timestamp_millis) {
                    cursor.unsettled.push(inclusion);
                }
                continue;
            }
            if !has_settled || listed_since.is_none_or(|since| timestamp_millis < since) {
                cursor.unsettled.push(inclusion);
                continue;
            }
            match self.is_still_mined(&inclusion).await {
                Ok(Some(true)) => {}
                Ok(Some(false)) => {
                    self.events.emit(WalletEvent::TxDropped(TxId::new(CHAIN, txid))).await;
                    self.gate.reported.entry(stream).or_default().forget(txid);
                }
                Ok(None) => cursor.unsettled.push(inclusion),
                Err(error) => {
                    tracing::debug!(
                        target: TARGET,
                        address_id = self.entry.address_id,
                        %txid,
                        %error,
                        "a row the indexer no longer lists could not be looked up"
                    );
                    cursor.unsettled.push(inclusion);
                }
            }
        }
    }

    /// `None` when the endpoint that answered may just not have the block.
    async fn is_still_mined(&self, inclusion: &Inclusion) -> Result<Option<bool>, TronError> {
        self.ensure_time()?;
        let mined_millis = Some(inclusion.timestamp_millis);
        let receipt = self.inputs.client.receipt(&inclusion.txid, mined_millis, self.head).await?;
        Ok(match receipt.row.height() {
            Some(height) => Some(height == inclusion.height),
            None => receipt.is_conclusive.then_some(false),
        })
    }

    fn ensure_time(&self) -> Result<(), TronError> {
        if self.deadline.is_expired(self.inputs.clock) {
            return Err(TronError::OutOfTime);
        }
        Ok(())
    }

    async fn backfill(
        &mut self,
        stream: Stream,
        cursor: &mut StreamCursor,
    ) -> Result<(), TronError> {
        for _ in 0..self.inputs.config.backfill_pages {
            if cursor.is_complete || self.deadline.is_expired(self.inputs.clock) {
                return Ok(());
            }
            let Some(fingerprint) = cursor.backfill.as_deref() else {
                cursor.finish_backfill();
                return Ok(());
            };
            let page = self.read_page(stream, Some(fingerprint), None).await?;
            cursor.advance_backfill(page.next.as_deref(), page.row_count);
        }
        Ok(())
    }

    async fn read_page(
        &mut self,
        stream: Stream,
        position: Option<&str>,
        frontier: Option<&StreamCursor>,
    ) -> Result<PageRead, TronError> {
        let is_forward = frontier.is_some();
        match stream {
            Stream::Native => {
                let page: Page<NativeRow> = self.page(stream, position, frontier).await?;
                let fresh_rows = above_frontier(&page.data, frontier);
                for row in fresh_rows {
                    // A native row lists its internal transfers, so its TRX record is whole.
                    self.whole_txids.insert(row.txid().to_owned());
                    self.report(stream, row, is_forward).await?;
                }
                Ok(self.finish_page(&page, fresh_rows.len()))
            }
            Stream::Token => {
                let page: Page<TokenRow> = self.page(stream, position, frontier).await?;
                let fresh_rows = above_frontier(&page.data, frontier);
                let first = page.data.first().filter(|_| position.is_some());
                let last = page.data.last().filter(|_| page.next.is_some());
                for tx in TokenTx::group(fresh_rows) {
                    // One block's transactions can be listed interleaved.
                    let is_at_edge = [first, last]
                        .into_iter()
                        .flatten()
                        .any(|edge| edge.timestamp_millis() == tx.timestamp_millis());
                    self.token(&tx, is_at_edge, is_forward).await?;
                }
                Ok(self.finish_page(&page, fresh_rows.len()))
            }
            Stream::Internal => {
                let page: Page<InternalRow> = self.page(stream, position, frontier).await?;
                let fresh_rows = above_frontier(&page.data, frontier);
                for row in fresh_rows {
                    self.internal(row, is_forward).await?;
                }
                Ok(self.finish_page(&page, fresh_rows.len()))
            }
        }
    }

    async fn page<T: DeserializeOwned + Row>(
        &mut self,
        stream: Stream,
        position: Option<&str>,
        frontier: Option<&StreamCursor>,
    ) -> Result<Page<T>, TronError> {
        let page: Page<T> =
            self.inputs.client.history(stream, &self.entry.address, position).await?;
        self.note_listed(stream, &page.data, frontier);
        Ok(page)
    }

    /// A row that moved to another block since it was reported is reported again.
    fn note_listed<T: Row>(&mut self, stream: Stream, rows: &[T], frontier: Option<&StreamCursor>) {
        let Some(cursor) = frontier else { return };
        let reported = self.gate.reported.entry(stream).or_default();
        for row in rows {
            let has_moved = cursor.unsettled.iter().any(|held| {
                held.txid == row.txid() && row.timestamp_millis() != Some(held.timestamp_millis)
            });
            if has_moved {
                reported.forget(row.txid());
            }
            self.listed.insert(row.txid().to_owned(), row.timestamp_millis());
        }
    }

    fn finish_page<T: Row>(&mut self, page: &Page<T>, fresh_count: usize) -> PageRead {
        self.finished_txids.extend(page.data.iter().map(|row| row.txid().to_owned()));
        page_read(page, fresh_count, &self.unplaced_txids)
    }

    async fn report<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
        is_forward: bool,
    ) -> Result<(), TronError> {
        if let Some(height) = row.height() {
            self.heights.insert(row.txid().to_owned(), height);
        }
        if is_forward && self.is_reported(stream, row.txid()) {
            return Ok(());
        }
        let records = row.records(self.entry.address_id, &self.entry.address, self.inputs.tokens);
        if records.is_empty() {
            return Ok(());
        }
        self.emit_placed(stream, row, records, is_forward).await
    }

    /// A page can end between two transfers of one transaction, so the receipt names them all.
    async fn token(
        &mut self,
        tx: &TokenTx,
        is_at_edge: bool,
        is_forward: bool,
    ) -> Result<(), TronError> {
        if is_at_edge
            && !(is_forward && self.is_reported(Stream::Token, tx.txid()))
            && !tx
                .records(self.entry.address_id, &self.entry.address, self.inputs.tokens)
                .is_empty()
            && let Some(whole) = tx.of_receipt(&self.receipt(Stream::Token, tx, is_forward).await?)
        {
            return self.report(Stream::Token, &whole, is_forward).await;
        }
        self.report(Stream::Token, tx, is_forward).await
    }

    /// The store keeps one TRX record per transaction, so the record comes from the parent
    /// transaction, never from this one step.
    async fn internal(&mut self, row: &InternalRow, is_forward: bool) -> Result<(), TronError> {
        let txid = row.txid();
        if !row.pays(&self.entry.address)
            || self.whole_txids.contains(txid)
            || (is_forward && self.is_reported(Stream::Internal, txid))
        {
            return Ok(());
        }
        let Some(timestamp_millis) = row.timestamp_millis() else {
            tracing::warn!(
                target: TARGET,
                address_id = self.entry.address_id,
                %txid,
                "an internal transfer with no block time cannot be matched to its transaction"
            );
            return Ok(());
        };
        let Some(parent) = self.parent(txid, timestamp_millis).await? else {
            tracing::warn!(
                target: TARGET,
                address_id = self.entry.address_id,
                %txid,
                "the sender's history does not list the transaction behind an internal transfer"
            );
            return Ok(());
        };
        self.whole_txids.insert(txid.to_owned());
        let Some(record) =
            parent.trx_record(self.entry.address_id, &self.entry.address, self.inputs.tokens)
        else {
            tracing::warn!(
                target: TARGET,
                address_id = self.entry.address_id,
                %txid,
                "the transaction behind an internal transfer moves no TRX for this address"
            );
            return Ok(());
        };
        self.emit_placed(Stream::Internal, &parent, vec![record], is_forward).await
    }

    async fn parent(
        &mut self,
        txid: &str,
        timestamp_millis: i64,
    ) -> Result<Option<NativeRow>, TronError> {
        let lookups = self.gate.lookups.entry(Stream::Internal).or_default();
        if let Some(known) = lookups.parents.get(txid) {
            return Ok(known.clone());
        }
        self.ensure_time()?;
        let PassInputs { client, clock, .. } = self.inputs;
        let parent = client.parent(txid, timestamp_millis, self.deadline, clock).await?;
        let height = parent.as_ref().and_then(Recorded::height);
        if parent.is_none() || height.is_some_and(|height| self.head.block.has_settled(height)) {
            let lookups = self.gate.lookups.entry(Stream::Internal).or_default();
            lookups.parents.insert(txid.to_owned(), parent.clone());
        }
        Ok(parent)
    }

    /// The store reads a record with no height as pending, so a mined row is placed before it is
    /// reported.
    async fn emit_placed<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
        records: Vec<TxRecordBuilder>,
        is_forward: bool,
    ) -> Result<(), TronError> {
        let tip = self.head.block;
        let height = match row.height() {
            Some(height) => Some(height),
            None => self.height_of(stream, row, is_forward).await?,
        };
        if height.is_none() {
            self.unplaced_txids.insert(row.txid().to_owned());
        }
        if let Some(height) = height
            && let Some(timestamp_millis) = row.timestamp_millis()
        {
            let txid = row.txid().to_owned();
            if is_forward {
                self.fresh.insert(txid.clone(), timestamp_millis);
            }
            if !tip.has_settled(height) {
                self.unsettled.push(Inclusion { txid, height, timestamp_millis });
            }
        }
        for record in records {
            let record = place(record, height, row.timestamp_millis(), tip.number);
            if is_forward {
                self.explained.add(stream, &record);
            }
            self.events.emit(WalletEvent::TxDetected(record)).await;
        }
        Ok(())
    }

    async fn height_of<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
        is_forward: bool,
    ) -> Result<Option<u64>, TronError> {
        if let Some(height) = self.heights.get(row.txid()) {
            return Ok(Some(*height));
        }
        Ok(self.receipt(stream, row, is_forward).await?.height())
    }

    async fn receipt<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
        is_forward: bool,
    ) -> Result<TransactionInfo, TronError> {
        let lookups = self.gate.lookups.entry(stream).or_default();
        if let Some(known) = lookups.receipts.get(row.txid()) {
            return Ok(known.clone());
        }
        self.ensure_time()?;
        // A backfill never comes back to a row, so it asks every endpoint before it leaves one
        // without a block.
        let mined_millis = row.timestamp_millis().filter(|_| is_forward);
        let receipt = self.inputs.client.receipt(row.txid(), mined_millis, self.head).await?.row;
        if receipt.height().is_some_and(|height| self.head.block.has_settled(height)) {
            let lookups = self.gate.lookups.entry(stream).or_default();
            lookups.receipts.insert(row.txid().to_owned(), receipt.clone());
        }
        Ok(receipt)
    }
}

#[derive(Debug)]
struct PageRead {
    row_count: usize,
    next: Option<String>,
    oldest_millis: Option<i64>,
    newest: Option<(String, Option<i64>)>,
    has_unplaced: bool,
    is_caught_up: bool,
}

fn above_frontier<'page, T: Row>(rows: &'page [T], frontier: Option<&StreamCursor>) -> &'page [T] {
    let fresh_count = frontier
        .and_then(|cursor| {
            rows.iter().position(|row| cursor.is_caught_up(row.txid(), row.timestamp_millis()))
        })
        .unwrap_or(rows.len());
    &rows[..fresh_count]
}

fn page_read<T: Row>(
    page: &Page<T>,
    fresh_count: usize,
    unplaced_txids: &HashSet<String>,
) -> PageRead {
    let rows = page.data.as_slice();
    let is_unplaced = |row: &T| unplaced_txids.contains(row.txid());
    let oldest_unplaced = rows[..fresh_count].iter().rposition(is_unplaced);
    let newest = match oldest_unplaced {
        None => rows.first(),
        Some(index) => rows[index + 1..].iter().find(|row| !is_unplaced(row)),
    };
    PageRead {
        row_count: rows.len(),
        next: page.next.clone(),
        oldest_millis: rows.last().and_then(Row::timestamp_millis),
        newest: newest.map(|row| (row.txid().to_owned(), row.timestamp_millis())),
        has_unplaced: oldest_unplaced.is_some(),
        is_caught_up: fresh_count < rows.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frontier_never_names_a_transaction_reported_with_no_block() {
        let page: Page<TokenRow> = serde_json::from_str(
            r#"{"data":[{"transaction_id":"aa","block_timestamp":3},
                {"transaction_id":"bb","block_timestamp":2},
                {"transaction_id":"aa","block_timestamp":2},
                {"transaction_id":"cc","block_timestamp":1}]}"#,
        )
        .expect("a page");
        let placed = page_read(&page, 4, &HashSet::new());
        assert_eq!(placed.newest, Some((String::from("aa"), Some(3))));
        assert!(!placed.has_unplaced);

        // A frontier on the older "aa" row would stop the next walk at the newer one.
        let held = page_read(&page, 4, &HashSet::from([String::from("aa")]));
        assert_eq!(held.newest, Some((String::from("cc"), Some(1))));
        assert!(held.has_unplaced);

        let oldest = page_read(&page, 4, &HashSet::from([String::from("cc")]));
        assert_eq!(oldest.newest, None, "no row on the page is below it");
        assert!(oldest.has_unplaced);
    }
}
