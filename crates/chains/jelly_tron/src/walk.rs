use std::collections::{HashMap, HashSet};
use std::mem;

use jelly_core::{Deadline, EventSink, TxHeight, TxId, TxOutcome, TxRecordBuilder, WalletEvent};
use jelly_net::NetError;
use serde::de::DeserializeOwned;

use crate::client::{Parent, Stretch};
use crate::config::CHAIN;
use crate::cursor::{INDEXER_LAG_MILLIS, Inclusion, Stream, StreamCursor};
use crate::error::TronError;
use crate::gate::{Explained, Gate};
use crate::history::{InternalRow, NativeRow, Recorded, Row, TokenRow, TokenTx, place};
use crate::rpc::{Head, TransactionInfo};
use crate::sync::PassInputs;
use crate::watched::Watched;

const TARGET: &str = "jelly::tron::walk";

/// One list of the indexer, and how the rows of one block become records.
trait Listed: Row + DeserializeOwned + Send + Sync {
    const STREAM: Stream;

    fn report(
        walk: &mut AddressWalk<'_>,
        block: &[Self],
    ) -> impl Future<Output = Result<(), TronError>> + Send
    where
        Self: Sized;
}

impl Listed for NativeRow {
    const STREAM: Stream = Stream::Native;

    async fn report(walk: &mut AddressWalk<'_>, block: &[Self]) -> Result<(), TronError> {
        for row in block {
            // A native row lists its internal transfers, so its TRX record is whole.
            walk.whole_txids.insert(row.txid().to_owned());
            walk.report(Self::STREAM, row).await?;
        }
        Ok(())
    }
}

impl Listed for TokenRow {
    const STREAM: Stream = Stream::Token;

    async fn report(walk: &mut AddressWalk<'_>, block: &[Self]) -> Result<(), TronError> {
        for tx in TokenTx::group(block) {
            walk.report(Self::STREAM, &tx).await?;
        }
        Ok(())
    }
}

impl Listed for InternalRow {
    const STREAM: Stream = Stream::Internal;

    async fn report(walk: &mut AddressWalk<'_>, block: &[Self]) -> Result<(), TronError> {
        for row in block {
            walk.internal(row, block).await?;
        }
        Ok(())
    }
}

/// Swallows failures, since the `/v1` routes have one host, and neither a balance nor a send needs
/// it. Returns whether anybody answered, since a host that hangs takes as long for every list.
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
        heights: HashMap::new(),
        whole_txids: HashSet::new(),
        fresh: HashMap::new(),
        listed: HashMap::new(),
        unsettled: Vec::new(),
        finished_txids: Vec::new(),
        explained: Explained::default(),
    };
    let mut is_reachable = true;
    for stream in Stream::ALL {
        let cursor = inputs.states.cursor(entry.address_id, stream);
        if !walk.gate.is_due(stream, &cursor, &walk.explained, has_own_send, inputs.clock) {
            continue;
        }
        if deadline.is_expired(inputs.clock) {
            break;
        }
        let walked = match stream {
            Stream::Native => walk.stream::<NativeRow>(cursor).await,
            Stream::Token => walk.stream::<TokenRow>(cursor).await,
            Stream::Internal => walk.stream::<InternalRow>(cursor).await,
        };
        walk.gate.schedule_reread(stream, walked.is_ok(), inputs.clock);
        if let Err(error) = walked {
            tracing::warn!(
                target: TARGET,
                address_id = entry.address_id,
                route = stream.route().as_str(),
                %error,
                "this history stream was not walked this pass"
            );
            if error.is_unreachable() {
                is_reachable = false;
                break;
            }
        }
    }
    walk.gate.reconcile(&walk.explained);
    is_reachable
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
    /// The block times of the rows this stream's walk reported placed.
    fresh: HashMap<String, i64>,
    listed: HashMap<String, Option<i64>>,
    unsettled: Vec<Inclusion>,
    finished_txids: Vec<String>,
    explained: Explained,
}

impl AddressWalk<'_> {
    async fn stream<T: Listed>(&mut self, mut cursor: StreamCursor) -> Result<(), TronError> {
        let states = self.inputs.states;
        let address_id = self.entry.address_id;
        let before = cursor.clone();
        self.gate.reported.entry(T::STREAM).or_default().forget_unless_stored(&before);
        self.fresh.clear();
        self.listed.clear();
        self.finished_txids.clear();

        let mut walked = self.read_upward::<T>(&mut cursor).await;
        // Read upward alone, a payment that comes during a long walk would show last, and never above
        // a page the indexer can't answer.
        let is_reachable = !walked.as_ref().is_err_and(TronError::is_unreachable);
        let is_cut_short = walked.is_err() || !cursor.is_complete;
        if is_cut_short && is_reachable && !self.deadline.is_expired(self.inputs.clock) {
            walked = walked.and(self.read_newest::<T>().await);
        }
        for inclusion in mem::take(&mut self.unsettled) {
            cursor.note_unsettled(inclusion);
        }

        if cursor != before {
            states.set_cursor(address_id, T::STREAM, cursor.clone());
            states.persist_scan(address_id).await?;
            let fresh = mem::take(&mut self.fresh);
            self.gate.reported.entry(T::STREAM).or_default().add(cursor, fresh);
        }
        let lookups = self.gate.lookups.entry(T::STREAM).or_default();
        for txid in &self.finished_txids {
            lookups.forget(txid);
        }
        walked
    }

    fn is_reported(&self, stream: Stream, txid: &str) -> bool {
        self.fresh.contains_key(txid)
            || self.gate.reported.get(&stream).is_some_and(|reported| reported.contains(txid))
    }

    /// Moves the cursor past each block it reports, so a page that fails or runs out of time loses
    /// nothing.
    async fn read_upward<T: Listed>(&mut self, cursor: &mut StreamCursor) -> Result<(), TronError> {
        let PassInputs { client, config, clock, .. } = self.inputs;
        let tip_millis = self.head.block.timestamp_millis;
        let listed_since = cursor.from_millis;
        let mut from_millis = listed_since;
        let mut pages_left = config.history_pages;
        loop {
            let address = &self.entry.address;
            let read = client.history::<T>(T::STREAM, address, from_millis, self.deadline, clock);
            let Stretch { rows, next_millis } = read.await?;
            self.note_listed(cursor, &rows);
            cursor.is_complete &= next_millis.is_none();
            for block in
                rows.chunk_by(|row, next| row.timestamp_millis() == next.timestamp_millis())
            {
                self.block(block).await?;
                if let Some(millis) = block.first().and_then(Row::timestamp_millis) {
                    cursor.advance(millis.saturating_add(1), tip_millis);
                }
            }
            let Some(next_millis) = next_millis else { break };
            let has_moved = Some(next_millis) > from_millis;
            cursor.advance(next_millis, tip_millis);
            from_millis = Some(next_millis);
            pages_left = pages_left.saturating_sub(1);
            // The next pass can't go on within the lag, since the cursor stays below it.
            let is_within_lag = cursor.from_millis < from_millis;
            let is_spent = pages_left == 0 && !is_within_lag;
            if !has_moved || is_spent || self.deadline.is_expired(clock) {
                return Ok(());
            }
        }
        cursor.is_complete = true;
        self.settle(T::STREAM, cursor, listed_since).await;
        Ok(())
    }

    async fn read_newest<T: Listed>(&mut self) -> Result<(), TronError> {
        let address = &self.entry.address;
        let rows: Vec<T> = self.inputs.client.newest_history(T::STREAM, address).await?;
        for block in rows.chunk_by(|row, next| row.timestamp_millis() == next.timestamp_millis()) {
            self.block(block).await?;
        }
        Ok(())
    }

    async fn block<T: Listed>(&mut self, block: &[T]) -> Result<(), TronError> {
        T::report(self, block).await?;
        self.finished_txids.extend(block.iter().map(|row| row.txid().to_owned()));
        Ok(())
    }

    /// A fork can drop any block that isn't solidified, and its rows with it.
    ///
    /// For a walk that read every row from `listed_since` on.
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

    fn note_listed<T: Listed>(&mut self, cursor: &StreamCursor, rows: &[T]) {
        let reported = self.gate.reported.entry(T::STREAM).or_default();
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

    async fn report<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
    ) -> Result<(), TronError> {
        if let Some(height) = row.height() {
            self.heights.insert(row.txid().to_owned(), height);
        }
        if self.is_reported(stream, row.txid()) {
            return Ok(());
        }
        let records = row.records(self.entry.address_id, &self.entry.address, self.inputs.tokens);
        if records.is_empty() {
            return Ok(());
        }
        self.emit_placed(stream, row, records).await
    }

    /// The store keeps one TRX record per transaction, so the record comes from the parent
    /// transaction, never from this one step.
    ///
    /// `block` holds every step of it that touches the address.
    async fn internal(
        &mut self,
        row: &InternalRow,
        block: &[InternalRow],
    ) -> Result<(), TronError> {
        let txid = row.txid();
        if !row.pays(&self.entry.address)
            || self.whole_txids.contains(txid)
            || self.is_reported(Stream::Internal, txid)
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
        let parent = match self.parent(txid, timestamp_millis).await? {
            Parent::Listed(parent) => parent,
            // The steps are all a transaction moved for an address that didn't send it.
            Parent::Unlisted(held)
                if held.sender().as_deref() != Some(self.entry.address.as_str()) =>
            {
                let steps = block.iter().filter(|step| step.txid() == txid).cloned().collect();
                held.with_steps(timestamp_millis, steps)
            }
            Parent::Unlisted(_) => {
                tracing::warn!(
                    target: TARGET,
                    address_id = self.entry.address_id,
                    %txid,
                    "the sender's history does not list the transaction behind an internal transfer"
                );
                return Ok(());
            }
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
        self.emit_placed(Stream::Internal, &parent, vec![record]).await
    }

    async fn parent(&mut self, txid: &str, timestamp_millis: i64) -> Result<Parent, TronError> {
        let lookups = self.gate.lookups.entry(Stream::Internal).or_default();
        if let Some(known) = lookups.parents.get(txid) {
            return Ok(known.clone());
        }
        self.ensure_time()?;
        let PassInputs { client, clock, .. } = self.inputs;
        let parent = client.parent(txid, timestamp_millis, self.deadline, clock).await?;
        let is_final = match &parent {
            Parent::Listed(row) => {
                row.height().is_some_and(|height| self.head.block.has_settled(height))
            }
            Parent::Unlisted(_) => true,
        };
        if is_final {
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
    ) -> Result<(), TronError> {
        let tip = self.head.block;
        // A row that old is listed for good, and a receipt takes up to three requests.
        let old_millis = row
            .timestamp_millis()
            .filter(|millis| *millis < tip.timestamp_millis.saturating_sub(INDEXER_LAG_MILLIS));
        let named = row.height().or_else(|| self.heights.get(row.txid()).copied());
        let height = match (named, old_millis) {
            (Some(height), _) => TxHeight::Block(height),
            (None, Some(millis)) => TxHeight::StandIn(tip.height_near(millis)),
            (None, None) => {
                let receipt = self.receipt(stream, row).await?;
                receipt.height().map_or(TxHeight::Unknown, TxHeight::Block)
            }
        };
        if let Some(height) = height.value()
            && let Some(timestamp_millis) = row.timestamp_millis()
        {
            let txid = row.txid().to_owned();
            self.fresh.insert(txid.clone(), timestamp_millis);
            if !tip.has_settled(height) {
                self.unsettled.push(Inclusion { txid, height, timestamp_millis });
            }
        }
        for record in records {
            let record = place(record, height, row.timestamp_millis(), tip.number);
            // The follow-up says so once a second endpoint does.
            let sends = &self.inputs.states.sends;
            if record.outcome == TxOutcome::Failed && sends.is_sent(&TxId::new(CHAIN, row.txid())) {
                continue;
            }
            if old_millis.is_none() {
                self.explained.add(stream, &record);
            }
            self.events.emit(WalletEvent::TxDetected(record)).await;
        }
        Ok(())
    }

    async fn receipt<T: Recorded + Sync>(
        &mut self,
        stream: Stream,
        row: &T,
    ) -> Result<TransactionInfo, TronError> {
        let lookups = self.gate.lookups.entry(stream).or_default();
        if let Some(known) = lookups.receipts.get(row.txid()) {
            return Ok(known.clone());
        }
        self.ensure_time()?;
        let PassInputs { client, clock, .. } = self.inputs;
        let mined_millis = row.timestamp_millis();
        let receipt = match client.receipt(row.txid(), mined_millis, self.head).await {
            // The sender's history names the block without the logs.
            Err(error @ TronError::Net(NetError::TooLarge { .. })) => {
                let mined_millis = mined_millis.ok_or(error)?;
                let sent = client.parent(row.txid(), mined_millis, self.deadline, clock).await?;
                TransactionInfo::mined_at(match sent {
                    Parent::Listed(sent) => sent.height(),
                    Parent::Unlisted(_) => None,
                })
            }
            other => other?.row,
        };
        if receipt.height().is_some_and(|height| self.head.block.has_settled(height)) {
            let lookups = self.gate.lookups.entry(stream).or_default();
            lookups.receipts.insert(row.txid().to_owned(), receipt.clone());
        }
        Ok(receipt)
    }
}
