use std::collections::{HashMap, HashSet};
use std::mem;

use jelly_core::{Deadline, EventSink, TxRecordBuilder, WalletEvent};
use serde::de::DeserializeOwned;

use crate::cursor::{Resume, Stream, StreamCursor};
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
    explained: Explained,
}

impl AddressWalk<'_> {
    async fn stream(&mut self, stream: Stream, mut cursor: StreamCursor) -> Result<(), TronError> {
        let states = self.inputs.states;
        let address_id = self.entry.address_id;
        let before = cursor.clone();
        self.gate.reported.entry(stream).or_default().forget_unless_stored(&before);
        self.fresh.clear();

        self.forward(stream, &mut cursor).await?;
        // A failed backfill page leaves the cursor before it, so progress up to it still saves.
        let backfilled =
            if cursor.is_complete { Ok(()) } else { self.backfill(stream, &mut cursor).await };

        if cursor != before {
            states.set_cursor(address_id, stream, cursor.clone());
            states.persist_scan(address_id).await?;
            let fresh = mem::take(&mut self.fresh);
            self.gate.reported.entry(stream).or_default().add(cursor, fresh);
        }
        backfilled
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
        let (mut fingerprint, mut newest) = match cursor.resume.take() {
            Some(Resume { fingerprint, newest, newest_millis }) => {
                (Some(fingerprint), newest.map(|txid| (txid, newest_millis)))
            }
            None => (None, None),
        };
        let mut is_caught_up = false;
        let mut has_ended = false;
        for _ in 0..self.inputs.config.forward_budget() {
            let page = self.read_page(stream, fingerprint.as_deref(), Some(&*cursor)).await?;
            // A row with no block pulls the frontier below it, overriding an earlier page.
            if page.has_unplaced || newest.is_none() {
                newest = page.newest;
            }
            is_caught_up = page.is_caught_up;
            fingerprint = page.fingerprint;
            has_ended = page.row_count == 0 || fingerprint.is_none();
            if is_caught_up || has_ended || self.deadline.is_expired(self.inputs.clock) {
                break;
            }
        }

        // Moving the frontier over unreported history would lose it for good, while duplicate
        // records are harmless. A walk short of the frontier saves where it stopped instead.
        if has_prior_frontier && !is_caught_up && !has_ended {
            if let Some(fingerprint) = fingerprint {
                let (txid, timestamp_millis) = newest.unzip();
                cursor.resume = Some(Resume {
                    fingerprint,
                    newest: txid,
                    newest_millis: timestamp_millis.flatten(),
                });
            }
            return Ok(());
        }
        if let Some((txid, timestamp_millis)) = newest {
            cursor.advance_forward(&txid, timestamp_millis, self.head.block.timestamp_millis);
        }
        if !is_caught_up && has_ended {
            cursor.finish_backfill();
        } else if !is_caught_up && cursor.backfill.is_none() {
            cursor.backfill_from(fingerprint.as_deref());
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
            cursor.advance_backfill(page.fingerprint.as_deref(), page.row_count);
        }
        Ok(())
    }

    async fn read_page(
        &mut self,
        stream: Stream,
        fingerprint: Option<&str>,
        frontier: Option<&StreamCursor>,
    ) -> Result<PageRead, TronError> {
        let is_forward = frontier.is_some();
        match stream {
            Stream::Native => {
                let page: Page<NativeRow> = self.page(stream, fingerprint).await?;
                let fresh_rows = above_frontier(&page.data, frontier);
                for row in fresh_rows {
                    // A native row lists its internal transfers, so its TRX record is whole.
                    self.whole_txids.insert(row.txid().to_owned());
                    self.report(stream, row, is_forward).await?;
                }
                Ok(page_read(&page, fresh_rows.len(), &self.unplaced_txids))
            }
            Stream::Token => {
                let page: Page<TokenRow> = self.page(stream, fingerprint).await?;
                let fresh_rows = above_frontier(&page.data, frontier);
                let first = page.data.first().filter(|_| fingerprint.is_some());
                let last = page.data.last().filter(|_| page.fingerprint().is_some());
                for tx in TokenTx::group(fresh_rows) {
                    // One block's transactions can be listed interleaved.
                    let is_at_edge = [first, last]
                        .into_iter()
                        .flatten()
                        .any(|edge| edge.timestamp_millis() == tx.timestamp_millis());
                    self.token(&tx, is_at_edge, is_forward).await?;
                }
                Ok(page_read(&page, fresh_rows.len(), &self.unplaced_txids))
            }
            Stream::Internal => {
                let page: Page<InternalRow> = self.page(stream, fingerprint).await?;
                let fresh_rows = above_frontier(&page.data, frontier);
                for row in fresh_rows {
                    self.internal(row, is_forward).await?;
                }
                Ok(page_read(&page, fresh_rows.len(), &self.unplaced_txids))
            }
        }
    }

    async fn page<T: DeserializeOwned>(
        &self,
        stream: Stream,
        fingerprint: Option<&str>,
    ) -> Result<Page<T>, TronError> {
        self.inputs.client.history(stream, &self.entry.address, fingerprint).await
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
            && let Some(whole) = tx.of_receipt(&self.receipt(tx, is_forward).await?)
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
        let Some(parent) = self
            .inputs
            .client
            .parent(txid, timestamp_millis, self.deadline, self.inputs.clock)
            .await?
        else {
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

    /// The store reads a record with no height as pending, so a mined row is placed before it is
    /// reported.
    async fn emit_placed<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
        records: Vec<TxRecordBuilder>,
        is_forward: bool,
    ) -> Result<(), TronError> {
        let height = match row.height() {
            Some(height) => Some(height),
            None => self.height_of(row, is_forward).await?,
        };
        if height.is_none() {
            self.unplaced_txids.insert(row.txid().to_owned());
        } else if is_forward && let Some(timestamp_millis) = row.timestamp_millis() {
            self.fresh.insert(row.txid().to_owned(), timestamp_millis);
        }
        for record in records {
            let record = place(record, height, row.timestamp_millis(), self.head.block.number);
            if is_forward {
                self.explained.add(stream, &record);
            }
            self.events.emit(WalletEvent::TxDetected(record)).await;
        }
        Ok(())
    }

    async fn height_of<T: Recorded + Sync>(
        &self,
        row: &T,
        is_forward: bool,
    ) -> Result<Option<u64>, TronError> {
        if let Some(height) = self.heights.get(row.txid()) {
            return Ok(Some(*height));
        }
        Ok(self.receipt(row, is_forward).await?.height())
    }

    async fn receipt<T: Recorded + Sync>(
        &self,
        row: &T,
        is_forward: bool,
    ) -> Result<TransactionInfo, TronError> {
        // A backfill never comes back to a row, so it asks every endpoint before it leaves one
        // without a block.
        let mined_millis = row.timestamp_millis().filter(|_| is_forward);
        Ok(self.inputs.client.receipt(row.txid(), mined_millis, self.head).await?.row)
    }
}

#[derive(Debug)]
struct PageRead {
    row_count: usize,
    fingerprint: Option<String>,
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
        fingerprint: page.fingerprint().map(ToOwned::to_owned),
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
