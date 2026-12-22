use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use alloy::primitives::B256;
use jelly_core::{AssetId, Backoff, Clock, Deadline, TxId, TxRecord, WalletEvent};

use super::balances::{Explained, Sheet};
use super::{PassInputs, TARGET};
use crate::cursor::{Frontier, ScanCursor, Window};
use crate::error::EvmError;
use crate::etherscan::HistoryRefusal;
use crate::history::{HistoryApi, HistoryPage, HistoryRow, InternalRow, NativeRow, TokenRow};
use crate::record;
use crate::watched::Watched;

/// Every pass reads the service for this long after a change, however many rows come back. A row
/// listed late belongs to an earlier change and says nothing about this one.
const NEWS_WINDOW: Duration = Duration::from_secs(120);

/// The wait doubles from here up to the sweep, so a transfer listed after the news window shows up
/// about as late as the service listed it.
const FIRST_REREAD: Duration = Duration::from_secs(60);

/// A coin change no row explains by then becomes a balance delta. Sooner, a transfer listed late
/// would be recorded twice.
const DELTA_DELAY: Duration = Duration::from_secs(600);

#[derive(Debug, Default)]
pub(super) struct Indexing {
    sheet: Sheet,
    news_until: Option<Deadline>,
    /// Until when a further change of a token the user added isn't news.
    quiet_until: HashMap<AssetId, Deadline>,
    delta_at: Option<Deadline>,
    reread: Backoff,
    has_read_all: bool,
    /// Native rows an earlier judgment already counted.
    judged_txids: HashSet<TxId>,
    /// What earlier reads emitted, which a read skips when it finds the same record again.
    ///
    /// It holds only while the stored cursor still ends where the read that filled it left it.
    /// The engine refuses or forgets a cursor when it drops the records before it, and those
    /// records must be emitted again.
    emitted: HashSet<TxRecord>,
    emitted_to: Option<u64>,
    /// A mined transaction's receipt never changes, so each is read once.
    receipt_fee_wei: HashMap<B256, u128>,
}

impl Indexing {
    pub(super) const fn has_read_all(&self) -> bool {
        self.has_read_all
    }

    fn has_news(&self, clock: &dyn Clock) -> bool {
        self.news_until.is_some_and(|until| !until.is_expired(clock))
    }

    /// The balance of an interest-bearing token, such as Aave's, changes on every pass with no
    /// transfer behind it. Such a token is news once a sweep, and the rereads find what it moves
    /// in between.
    fn has_token_news(&mut self, sheet: &Sheet, inputs: &PassInputs<'_>) -> bool {
        let mut has_news = false;
        let changes = self.sheet.tokens.iter().zip(&sheet.tokens);
        for (token, (before, now)) in inputs.tokens.all().iter().zip(changes) {
            if before == now {
                continue;
            }
            if token.is_custom() {
                let quiet_until = self.quiet_until.get(&token.asset());
                if quiet_until.is_some_and(|until| !until.is_expired(inputs.clock)) {
                    continue;
                }
                let until = inputs.clock.deadline_in(inputs.config.history_sweep);
                self.quiet_until.insert(token.asset(), until);
            }
            has_news = true;
        }
        has_news
    }

    fn is_due(&self, clock: &dyn Clock) -> bool {
        self.has_news(clock) || self.reread.is_due(clock)
    }

    fn is_deferring(&self, clock: &dyn Clock) -> bool {
        self.delta_at.is_some_and(|at| !at.is_expired(clock))
    }
}

#[derive(Debug, Default)]
pub(super) struct Indexed {
    pub(super) explanations: BTreeMap<i64, Explained>,
    pub(super) is_unserved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexedReadState {
    Active,
    StoppedDeferring,
    StoppedJudging,
}

/// An address with a recent change or a truncated or skipped read is deferred, because the service
/// may still report the transfer behind it.
///
/// The first failure stops the reads, because the next address would ask the same service.
pub(super) async fn indexed_history(
    inputs: &PassInputs<'_>,
    api: &dyn HistoryApi,
    watched: &[Watched],
    sheets: &[Sheet],
    cursors: &mut BTreeMap<i64, ScanCursor>,
    indexing_by_address: &mut HashMap<i64, Indexing>,
    tip: u64,
) -> Indexed {
    let floor = inputs.params.backfill_floor;
    let indexed = tip.saturating_sub(inputs.params.indexer_lag_blocks());
    let overlap = inputs.params.rescan_overlap_blocks();
    indexing_by_address.retain(|id, _| watched.iter().any(|entry| entry.address_id == *id));
    let mut outcome = Indexed::default();
    let mut read_state = IndexedReadState::Active;
    for (entry, sheet) in watched.iter().zip(sheets) {
        let address_id = entry.address_id;
        let mut cursor = cursors.get(&address_id).cloned().unwrap_or_default();
        let has_coin_news = match indexing_by_address.get(&address_id) {
            Some(last) => (last.sheet.native, last.sheet.nonce) != (sheet.native, sheet.nonce),
            // Across a restart only the judged native balance is remembered.
            None => cursor
                .native_balance
                .zip(sheet.native)
                .is_some_and(|(judged, balance)| balance != judged),
        };
        let state = indexing_by_address.entry(address_id).or_default();
        let has_token_news = state.has_token_news(sheet, inputs);
        state.sheet = sheet.clone();
        if state.emitted_to != cursor.forward_to {
            state.emitted.clear();
        }
        if has_coin_news || has_token_news {
            state.news_until = Some(inputs.clock.deadline_in(NEWS_WINDOW));
        }
        if has_coin_news {
            state.delta_at = Some(inputs.clock.deadline_in(DELTA_DELAY));
        }
        if !state.is_due(inputs.clock) {
            if state.is_deferring(inputs.clock) {
                outcome.explanations.insert(address_id, Explained::Deferred);
            }
            continue;
        }
        match read_state {
            IndexedReadState::Active if !inputs.is_out_of_time() => {}
            IndexedReadState::Active | IndexedReadState::StoppedDeferring => {
                read_state = IndexedReadState::StoppedDeferring;
                outcome.explanations.insert(address_id, Explained::Deferred);
                continue;
            }
            IndexedReadState::StoppedJudging => continue,
        }

        let indexed_to = cursor.indexed_to(floor);
        let start = cursor.history_from(floor, overlap);
        let read = async {
            let (deadline, clock) = (inputs.deadline, inputs.clock);
            let native = api.native(entry.owner, start, deadline, clock).await?;
            let internal = api.internal(entry.owner, start, deadline, clock).await?;
            let tokens = api.tokens(entry.owner, start, deadline, clock).await?;
            let records = records_of(
                inputs,
                entry,
                native.rows(),
                internal.rows(),
                tokens.rows(),
                &mut state.receipt_fee_wei,
                tip,
            )
            .await?;
            Ok::<_, EvmError>((native, internal, tokens, records))
        };
        let (native, internal, tokens, records) = match read.await {
            Ok(pages) => pages,
            Err(EvmError::HistoryRefused(HistoryRefusal::ChainNotCovered)) => {
                tracing::info!(
                    target: TARGET,
                    "the history service doesn't serve this network for this key, so history comes from logs and balances"
                );
                outcome.is_unserved = true;
                return outcome;
            }
            Err(error) => {
                tracing::warn!(
                    target: TARGET,
                    address_id,
                    %error,
                    "the indexed history read failed; the balances still stand"
                );
                // The reread stays due, so a transient failure defers every pass's judgment
                // until a read succeeds.
                read_state = if error.is_transient() {
                    outcome.explanations.insert(address_id, Explained::Deferred);
                    IndexedReadState::StoppedDeferring
                } else {
                    IndexedReadState::StoppedJudging
                };
                continue;
            }
        };

        let native_txids: HashSet<TxId> = records
            .iter()
            .filter(|record| matches!(record.asset, AssetId::Native(_)))
            .map(|record| record.txid.clone())
            .collect();
        let mut read_records = HashSet::with_capacity(records.len());
        for mut record in records {
            let mut remembered = record.clone();
            remembered.confirmations = 0;
            if !state.emitted.contains(&remembered) {
                // A transfer explains the change, so the token's next one is news again.
                state.quiet_until.remove(&record.asset);
                cursor.claim(entry.owner, &mut record);
                inputs.events.emit(WalletEvent::TxDetected(record)).await;
            }
            read_records.insert(remembered);
        }

        let covered = covered_to(&native, start, indexed)
            .min(covered_to(&internal, start, indexed))
            .min(covered_to(&tokens, start, indexed));
        let covered = indexed_to.map_or(covered, |to| covered.max(to));
        let stored_to = cursor.forward_to;
        cursor.apply(Window { from: start, to: covered, frontier: Frontier::Forward });
        cursor.is_indexed = true;
        // Finding this `forward_to` stored later proves this pass's write only if this read
        // moved it there and the read remembered before left a different one.
        if cursor.forward_to != stored_to && cursor.forward_to != state.emitted_to {
            let next_start = cursor.history_from(floor, overlap);
            read_records.retain(|record| record.height.is_none_or(|height| height >= next_start));
            state.emitted = read_records;
            state.emitted_to = cursor.forward_to;
        }

        let is_truncated =
            native.is_truncated() || internal.is_truncated() || tokens.is_truncated();
        state.has_read_all = !is_truncated;
        if is_truncated {
            state.reread.hurry();
        } else {
            if state.has_news(inputs.clock) {
                state.reread.restart();
            }
            state.reread.back_off(FIRST_REREAD, inputs.config.history_sweep, inputs.clock);
        }
        let has_coin_change = cursor.native_balance.is_some()
            && sheet.native.is_some()
            && sheet.nonce.is_some()
            && (cursor.native_balance, cursor.native_nonce) != (sheet.native, sheet.nonce);
        if has_coin_change && !native_txids.is_subset(&state.judged_txids) {
            state.judged_txids = native_txids;
            state.delta_at = None;
            outcome.explanations.insert(address_id, Explained::Wholly);
        } else if is_truncated || state.is_deferring(inputs.clock) {
            outcome.explanations.insert(address_id, Explained::Deferred);
        }
        cursors.insert(address_id, cursor);
    }
    outcome
}

/// Public nodes refuse a long history's receipts in one batch.
const RECEIPT_BATCH: usize = 20;

/// On the OP Stack the service's rows leave out the L1 data fee, so the owner's
/// transactions are priced by their receipts, as the send's own record is.
async fn records_of(
    inputs: &PassInputs<'_>,
    entry: &Watched,
    native: &[NativeRow],
    internal: &[InternalRow],
    tokens: &[TokenRow],
    receipt_fee_wei: &mut HashMap<B256, u128>,
    tip: u64,
) -> Result<Vec<TxRecord>, EvmError> {
    if inputs.params.has_l1_data_fee {
        let mut sent: Vec<B256> =
            native.iter().filter(|row| row.from == entry.owner).map(|row| row.hash).collect();
        sent.sort_unstable();
        sent.dedup();
        receipt_fee_wei.retain(|txid, _| sent.binary_search(txid).is_ok());
        sent.retain(|txid| !receipt_fee_wei.contains_key(txid));
        for batch in sent.chunks(RECEIPT_BATCH) {
            let receipts = inputs.client.receipts(batch).await?;
            for (txid, receipt) in batch.iter().zip(receipts) {
                if let Some(fee) = receipt.and_then(|receipt| receipt.fee_wei()) {
                    receipt_fee_wei.insert(*txid, fee);
                }
            }
        }
    }
    let coin = inputs.params.native();
    let mut records = record::of_native(coin, entry, native, internal, receipt_fee_wei, tip);
    records.extend(record::of_tokens(inputs.tokens, entry, tokens, native, receipt_fee_wei, tip));
    Ok(records)
}

/// A row proves nothing about the blocks before it, which the service may still fill in.
///
/// The service answers oldest first. A truncated read stops a block below its highest
/// row, because that block may be only partly returned and a duplicate row is cheaper
/// than a hole.
fn covered_to<T: HistoryRow>(page: &HistoryPage<T>, start: u64, indexed: u64) -> u64 {
    if page.is_truncated() {
        return page.highest_block().map_or(start, |block| block.saturating_sub(1).max(start));
    }
    indexed.max(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::address;

    #[test]
    fn a_complete_indexed_read_claims_only_what_the_service_has_surely_indexed() {
        let empty = HistoryPage::<NativeRow>::complete(Vec::new());
        assert_eq!(covered_to(&empty, 10, 90), 90, "short of the tip by the lag allowance");
        assert_eq!(covered_to(&empty, 95, 90), 95, "never behind where the read started");

        let row = NativeRow {
            block_number: 97,
            timestamp: 0,
            hash: B256::ZERO,
            from: address(1),
            to: None,
            value: 0,
            gas_used: Some(0),
            gas_price: Some(0),
            is_failed: false,
        };
        let reaching = HistoryPage::complete(vec![row.clone()]);
        assert_eq!(covered_to(&reaching, 10, 90), 90, "a later row may still join it below");

        let truncated = HistoryPage::truncated(vec![row]);
        assert_eq!(covered_to(&truncated, 10, 90), 96, "a truncated read stops below its last row");
    }
}
