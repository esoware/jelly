use std::collections::HashMap;
use std::mem;

use jelly_core::{Deadline, EventSink, TxId, TxOutcome, TxRecordBuilder, WalletEvent};
use jelly_net::NetError;
use serde::de::DeserializeOwned;

use crate::client::Listing;
use crate::config::CHAIN;
use crate::cursor::{INDEXER_LAG_MILLIS, Inclusion, Stream, StreamCursor};
use crate::error::TronError;
use crate::gate::{Explained, Gate};
use crate::history::{InternalRow, NativeRow, Recorded, Row, TokenRow, TokenTx, place};
use crate::pending::BLOCK_MILLIS;
use crate::route::Order;
use crate::rpc::Head;
use crate::sync::PassInputs;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::walk";

/// Swallows failures, since the `/v1` routes have one host, which may be down or out of budget.
/// Returns whether another walk would get further at once.
pub(crate) async fn run(
    inputs: &PassInputs<'_>,
    entry: &Watched,
    head: &Head,
    deadline: Deadline,
    events: &dyn EventSink,
    gate: &mut Gate,
    has_own_send: bool,
) -> bool {
    let mut walk = AddressWalk {
        inputs: *inputs,
        entry,
        head,
        deadline,
        events,
        gate,
        whole_heights: HashMap::new(),
        fresh: HashMap::new(),
        listed: HashMap::new(),
        unsettled: Vec::new(),
        explained: Explained::default(),
        is_behind: false,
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
    walk.is_behind
}

struct PageEnd {
    next_millis: Option<i64>,
    is_last: bool,
}

struct RowHeight {
    height: Option<u64>,
    /// It is only about where the row's time puts it.
    is_stand_in: bool,
}

struct AddressWalk<'a> {
    inputs: PassInputs<'a>,
    entry: &'a Watched,
    head: &'a Head,
    deadline: Deadline,
    events: &'a dyn EventSink,
    gate: &'a mut Gate,
    /// The height of each transaction whose TRX record is whole. A TRC-20 row names no block, so
    /// one from the native stream, walked first, saves a receipt lookup.
    whole_heights: HashMap<String, Option<u64>>,
    /// The block times of the rows this stream's walk reported placed.
    fresh: HashMap<String, i64>,
    /// The block times of the rows a fork could still drop that this stream listed again.
    listed: HashMap<String, Option<i64>>,
    unsettled: Vec<Inclusion>,
    explained: Explained,
    is_behind: bool,
}

impl AddressWalk<'_> {
    async fn stream(&mut self, stream: Stream, mut cursor: StreamCursor) -> Result<(), TronError> {
        let states = self.inputs.states;
        let address_id = self.entry.address_id;
        let before = cursor.clone();
        self.gate.reported.entry(stream).or_default().forget_unless_stored(&before);
        self.fresh.clear();
        self.listed.clear();

        let mut walked = self.read_upward(stream, &mut cursor).await;
        if !cursor.is_complete {
            // A new payment shows at once, however long the rest takes.
            let newest = self.page(stream, Order::NewestFirst, &mut cursor.clone()).await;
            walked = walked.and_then(|()| newest.map(drop));
        }
        for inclusion in mem::take(&mut self.unsettled) {
            cursor.note_unsettled(inclusion);
        }

        if cursor != before {
            let tip_millis = self.head.block.timestamp_millis;
            // Or passes would spin on an indexer that refuses them, or on a lag that holds more rows
            // than a pass reads.
            let has_gone_on = cursor.from_millis > before.from_millis
                && cursor.from_millis < Some(tip_millis.saturating_sub(INDEXER_LAG_MILLIS));
            self.is_behind |= has_gone_on && !cursor.is_complete;
            states.set_cursor(address_id, stream, cursor.clone());
            states.persist_scan(address_id).await?;
            let fresh = mem::take(&mut self.fresh);
            self.gate.reported.entry(stream).or_default().add(cursor, fresh);
        }
        walked
    }

    fn is_reported(&self, stream: Stream, txid: &str) -> bool {
        self.fresh.contains_key(txid)
            || self.gate.reported.get(&stream).is_some_and(|reported| reported.contains(txid))
    }

    async fn read_upward(
        &mut self,
        stream: Stream,
        cursor: &mut StreamCursor,
    ) -> Result<(), TronError> {
        let listed_since = cursor.from_millis;
        let mut from_millis = listed_since;
        for _ in 0..self.inputs.config.history_pages {
            from_millis = self.page(stream, Order::OldestFirst { from_millis }, cursor).await?;
            if cursor.is_complete {
                self.settle(stream, cursor, listed_since).await;
                break;
            }
            if self.deadline.is_expired(self.inputs.clock) {
                break;
            }
        }
        Ok(())
    }

    /// A fork can drop any block that isn't solidified, and its rows with it.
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
            if !has_settled || listed_since.is_some_and(|since| timestamp_millis < since) {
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
        let mined_millis = inclusion.timestamp_millis;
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

    /// Returns the time to read on from.
    async fn page(
        &mut self,
        stream: Stream,
        order: Order,
        cursor: &mut StreamCursor,
    ) -> Result<Option<i64>, TronError> {
        // Past each row, so a page whose lookups outlast a pass is finished by the next ones.
        let tip_millis = self.head.block.timestamp_millis;
        let PageEnd { next_millis, is_last } = match stream {
            Stream::Native => {
                let (rows, end) = self.list::<NativeRow>(stream, order, cursor).await?;
                for row in &rows {
                    cursor.advance(row.timestamp_millis(), tip_millis);
                    // A native row lists its internal transfers, so its TRX record is whole.
                    let known = self.whole_heights.entry(row.txid().to_owned()).or_default();
                    *known = row.height().or(*known);
                    self.report(stream, row).await?;
                }
                end
            }
            Stream::Token => {
                let (rows, end) = self.list::<TokenRow>(stream, order, cursor).await?;
                for tx in TokenTx::group(rows) {
                    cursor.advance(tx.timestamp_millis(), tip_millis);
                    self.report(stream, &tx).await?;
                }
                end
            }
            Stream::Internal => {
                let (rows, end) = self.list::<InternalRow>(stream, order, cursor).await?;
                for row in &rows {
                    cursor.advance(row.timestamp_millis(), tip_millis);
                    self.internal(row, &rows).await?;
                }
                end
            }
        };
        cursor.advance(next_millis, tip_millis);
        cursor.is_complete = is_last;
        Ok(next_millis)
    }

    async fn list<T: DeserializeOwned + Row>(
        &mut self,
        stream: Stream,
        order: Order,
        cursor: &StreamCursor,
    ) -> Result<(Vec<T>, PageEnd), TronError> {
        let client = self.inputs.client;
        let Listing { rows, is_last } =
            client.history::<T>(stream, &self.entry.address, order).await?;
        let reported = self.gate.reported.entry(stream).or_default();
        for row in &rows {
            let Some(held) = cursor.unsettled.iter().find(|held| held.txid == row.txid()) else {
                continue;
            };
            if row.timestamp_millis() != Some(held.timestamp_millis) {
                reported.forget(row.txid());
            }
            self.listed.insert(row.txid().to_owned(), row.timestamp_millis());
        }
        let next_millis =
            rows.last().and_then(Row::timestamp_millis).map(|last| last.saturating_add(1));
        Ok((rows, PageEnd { next_millis, is_last }))
    }

    async fn report<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
    ) -> Result<(), TronError> {
        if self.is_reported(stream, row.txid()) {
            return Ok(());
        }
        let records = row.records(self.entry.address_id, &self.entry.body, self.inputs.tokens);
        if records.is_empty() {
            return Ok(());
        }
        self.emit_placed(stream, row, records).await
    }

    /// The store keeps one TRX record per transaction, so the record nets all of its steps in
    /// `rows`, never just this one.
    async fn internal(&mut self, row: &InternalRow, rows: &[InternalRow]) -> Result<(), TronError> {
        let txid = row.txid();
        if self.whole_heights.contains_key(txid)
            || self.is_reported(Stream::Internal, txid)
            || !row.pays(&self.entry.body)
        {
            return Ok(());
        }
        self.ensure_time()?;
        let called = self.inputs.client.transaction(txid).await?;
        self.whole_heights.insert(txid.to_owned(), None);
        // The native stream lists the address's own calls, with their fees and all they moved.
        if called.sender().is_none_or(|sender| sender == self.entry.body) {
            return Ok(());
        }
        let steps = rows.iter().filter(|step| step.txid() == txid).cloned().collect();
        let paid = called.with_steps(row.timestamp_millis(), steps);
        let record = paid.trx_record(self.entry.address_id, &self.entry.body, self.inputs.tokens);
        let Some(record) = record else { return Ok(()) };
        self.emit_placed(Stream::Internal, &paid, vec![record]).await
    }

    /// The store reads a record with no height as pending, so a mined row is placed before it is
    /// reported.
    async fn emit_placed<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
        records: Vec<TxRecordBuilder>,
    ) -> Result<(), TronError> {
        let tip = self.head.block;
        let RowHeight { height, is_stand_in } = self.height(row).await?;
        let recent_millis = tip.timestamp_millis.saturating_sub(INDEXER_LAG_MILLIS);
        let is_recent = row.timestamp_millis().is_none_or(|millis| millis >= recent_millis);
        if let Some(height) = height
            && let Some(timestamp_millis) = row.timestamp_millis()
        {
            let txid = row.txid();
            self.fresh.insert(txid.to_owned(), timestamp_millis);
            if !tip.has_settled(height) {
                let txid = txid.to_owned();
                self.unsettled.push(Inclusion { txid, height, timestamp_millis });
            }
        }
        for record in records {
            let record = if is_stand_in { record.stand_in_height() } else { record };
            let record = place(record, height, row.timestamp_millis(), tip.number);
            // A first sync reads an old row long after its balance was seen.
            if is_recent {
                self.explained.add(stream, &record);
            }
            // The follow-up says so once a second endpoint does.
            if record.outcome == TxOutcome::Failed && self.inputs.states.sends.has(&record.txid) {
                continue;
            }
            self.events.emit(WalletEvent::TxDetected(record)).await;
        }
        Ok(())
    }

    async fn height<T: Recorded + Sync>(&self, row: &T) -> Result<RowHeight, TronError> {
        let known = || self.whole_heights.get(row.txid()).copied().flatten();
        if let Some(height) = row.height().or_else(known) {
            return Ok(RowHeight { height: Some(height), is_stand_in: false });
        }
        let Some(mined_millis) = row.timestamp_millis() else {
            return Ok(RowHeight { height: None, is_stand_in: false });
        };
        let tip = self.head.block;
        let age_millis = tip.timestamp_millis.saturating_sub(mined_millis);
        let blocks = u64::try_from(age_millis / BLOCK_MILLIS).unwrap_or_default();
        let near = RowHeight { height: Some(tip.number.saturating_sub(blocks)), is_stand_in: true };
        // A row that old is listed for good, and a receipt takes up to three requests.
        if age_millis > INDEXER_LAG_MILLIS {
            return Ok(near);
        }
        self.ensure_time()?;
        match self.inputs.client.receipt(row.txid(), mined_millis, self.head).await {
            Err(TronError::Net(NetError::TooLarge { .. })) => Ok(near),
            receipt => Ok(RowHeight { height: receipt?.row.height(), is_stand_in: false }),
        }
    }
}
