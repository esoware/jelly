use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::mem::take;
use std::time::Duration;

use alloy::primitives::{Address, B256};
use jelly_core::{
    AssetId, Backoff, Clock, Deadline, TokenNews, TxRecord, WalletEvent, confirmations,
};
use jelly_net::NetError;

use super::balances::{Explained, Sheet, Sheets};
use super::reorg::{drop_reorganized, positions_of};
use super::{PassInputs, TARGET};
use crate::cursor::{Frontier, Newest, ScanCursor, Window};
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
    token_news: TokenNews,
    delta_at: Option<Deadline>,
    pub(super) reread: Backoff,
    has_read_all: bool,
    failed_millis: Option<u64>,
    /// What earlier reads emitted, which a read skips when it finds the same record again.
    ///
    /// It holds only while the stored cursor still ends where the read that filled it left it.
    /// The engine refuses a cursor when it drops the records before it, and those records must be
    /// emitted again.
    emitted: HashSet<TxRecord>,
    emitted_to: Option<u64>,
    /// A mined transaction's receipt never changes, so each is read once.
    receipt_fee_wei: HashMap<B256, u128>,
    pub(super) mined_at_nonce: HashMap<u64, B256>,
}

impl Indexing {
    pub(super) const fn has_read_all(&self) -> bool {
        self.has_read_all
    }

    fn has_news(&self, clock: &dyn Clock) -> bool {
        self.news_until.is_some_and(|until| !until.is_expired(clock))
    }

    fn has_token_news(&mut self, sheet: &Sheet, inputs: &PassInputs<'_>) -> bool {
        let mut has_news = false;
        let changes = self.sheet.tokens.iter().zip(&sheet.tokens);
        for (token, (before, now)) in inputs.tokens.all().iter().zip(changes) {
            let wait = inputs.config.history_sweep;
            if before != now && self.token_news.admit(token.asset(), wait, inputs.clock) {
                has_news = true;
            }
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
    pub(super) new_txids: BTreeMap<i64, BTreeSet<B256>>,
    pub(super) is_unserved: bool,
}

/// An address with a recent change or a truncated or skipped read is deferred, because the service
/// may still report the transfer behind it.
///
/// A transient failure stops the reads, because the next address would ask the same service. That
/// address goes last from then on, in case the service only fails for it.
pub(super) async fn indexed_history(
    inputs: &PassInputs<'_>,
    api: &dyn HistoryApi,
    watched: &[Watched],
    sheets: &Sheets,
    cursors: &mut BTreeMap<i64, ScanCursor>,
    indexing_by_address: &mut HashMap<i64, Indexing>,
    tip: u64,
) -> Indexed {
    // One node can answer with another chain's height, so no read counts past the lower of two.
    let indexed = tip.min(sheets.height).saturating_sub(inputs.params.indexer_lag_blocks());
    let overlap = inputs.params.rescan_overlap_blocks();
    indexing_by_address.retain(|id, _| cursors.contains_key(id));
    let mut entries: Vec<(&Watched, &Sheet)> = watched.iter().zip(&sheets.rows).collect();
    // Each read takes seconds, and after a restart every address is due, so a payment shows up
    // sooner if its address goes first.
    entries.sort_by_cached_key(|(entry, sheet)| {
        let last = indexing_by_address.get(&entry.address_id);
        let has_changed = match last {
            Some(last) => last.sheet != **sheet,
            None => cursors[&entry.address_id].native_balance != sheet.native,
        };
        (last.and_then(|last| last.failed_millis), !has_changed)
    });
    // A read is three requests, and Ethereum and Avalanche share keyless Routescan's 10,000 a day.
    let addresses = u32::try_from(watched.len()).unwrap_or(u32::MAX);
    let sweep = inputs.config.history_sweep.max(Duration::from_mins(1).saturating_mul(addresses));
    let mut outcome = Indexed::default();
    let mut has_stopped = false;
    for (entry, sheet) in entries {
        let address_id = entry.address_id;
        let cursor = cursors.entry(address_id).or_default();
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
        has_stopped |= inputs.is_out_of_time();
        if has_stopped {
            outcome.explanations.insert(address_id, Explained::Deferred);
            continue;
        }

        let indexed_to = cursor.indexed_to();
        let start = cursor.history_from(overlap);
        let read = async {
            let clock = inputs.clock;
            // The read counts only as far as its shortest list and the fees it had time to look
            // up, so each of those gets an even share of the time left.
            let pricing = u32::from(inputs.params.has_l1_data_fee);
            let share_of = |lists: u32| {
                clock.deadline_in(inputs.deadline.remaining(clock) / (lists + pricing))
            };
            let native = api.native(entry.owner, start, share_of(3), clock).await?;
            let internal = api.internal(entry.owner, start, share_of(2), clock).await?;
            let tokens = api.tokens(entry.owner, start, share_of(1), clock).await?;
            let priced = records_of(
                inputs,
                entry,
                native.rows(),
                internal.rows(),
                tokens.rows(),
                &mut state.receipt_fee_wei,
                tip,
            )
            .await?;
            Ok::<_, EvmError>((native, internal, tokens, priced))
        };
        let (native, internal, tokens, Priced { records, unpriced_from }) = match read.await {
            Ok(pages) => pages,
            // A bot filter answers a proxy or Tor address with HTTP 403.
            Err(
                error @ (EvmError::HistoryRefused(
                    HistoryRefusal::ChainNotCovered
                    | HistoryRefusal::InvalidKey
                    | HistoryRefusal::Unclassified,
                )
                | EvmError::Net(NetError::Status { status: ..500, .. })),
            ) => {
                tracing::info!(
                    target: TARGET,
                    %error,
                    "the history service doesn't serve this network, so history comes from logs and balances"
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
                state.failed_millis = Some(inputs.clock.elapsed_millis());
                // The reread stays due after a transient failure, so it defers every pass's
                // judgment until a read succeeds.
                has_stopped = error.is_transient();
                if !has_stopped {
                    state.reread.back_off(FIRST_REREAD, sweep, inputs.clock);
                }
                if has_stopped || state.is_deferring(inputs.clock) {
                    outcome.explanations.insert(address_id, Explained::Deferred);
                }
                continue;
            }
        };
        state.failed_millis = None;
        let target = inputs.params.confirmations_target;
        let sent = native.rows().iter().filter(|row| {
            row.from == entry.owner && confirmations(Some(row.block_number), tip) >= target
        });
        state.mined_at_nonce.extend(sent.filter_map(|row| Some((row.nonce?, row.hash))));

        let is_truncated = native.is_truncated()
            || internal.is_truncated()
            || tokens.is_truncated()
            || unpriced_from.is_some();
        if !is_truncated {
            let listed = positions_of(records.iter());
            let removed = drop_reorganized(inputs, cursor, start..=u64::MAX, listed, tip).await;
            state.emitted.retain(|record| {
                !removed.iter().any(|txid| txid.to_string() == record.txid.value())
            });
        }
        let has_coin_change = cursor.native_balance.is_some()
            && sheet.native.is_some()
            && sheet.nonce.is_some()
            && (cursor.native_balance, cursor.native_nonce) != (sheet.native, sheet.nonce);
        let native_rows = if has_coin_change {
            positions_of(records.iter().filter(|record| matches!(record.asset, AssetId::Native(_))))
        } else {
            Vec::new()
        };

        let covered = covered_to(&native, start, indexed)
            .min(covered_to(&internal, start, indexed))
            .min(covered_to(&tokens, start, indexed))
            .min(unpriced_from.map_or(u64::MAX, |block| block.saturating_sub(1).max(start)));
        let covered = indexed_to.map_or(covered, |to| covered.max(to));
        let stored_to = cursor.forward_to;
        cursor.apply(Window { from: start, to: covered, frontier: Frontier::Forward });
        cursor.is_indexed = true;
        let next_start = cursor.history_from(overlap);
        let mut read_records = HashSet::new();
        for mut record in records {
            let confirmations = take(&mut record.confirmations);
            if record.height.is_none_or(|height| height >= next_start) {
                read_records.insert(record.clone());
            }
            if !state.emitted.contains(&record) {
                record.confirmations = confirmations;
                state.token_news.explain(record.asset);
                cursor.claim(entry.owner, &mut record);
                inputs.events.emit(WalletEvent::TxDetected(record)).await;
            }
        }
        // Finding this `forward_to` stored later proves this pass's write only if this read
        // moved it there and the read remembered before left a different one.
        if cursor.forward_to != stored_to && cursor.forward_to != state.emitted_to {
            state.emitted = read_records;
            state.emitted_to = cursor.forward_to;
        }

        state.has_read_all = !is_truncated;
        if is_truncated {
            state.reread.hurry();
        } else {
            if state.has_news(inputs.clock) {
                state.reread.restart();
            }
            state.reread.back_off(FIRST_REREAD, sweep, inputs.clock);
        }
        let is_judged = |row: &Newest| {
            cursor.judged_txids.contains(&row.txid)
                || cursor.native_since.is_some_and(|since| row.height < since)
        };
        if has_coin_change && !native_rows.iter().all(is_judged) {
            let read_again =
                native_rows.iter().filter(|row| (next_start..=sheets.height).contains(&row.height));
            outcome.new_txids.insert(address_id, read_again.map(|row| row.txid).collect());
            state.delta_at = None;
            outcome.explanations.insert(address_id, Explained::Wholly);
        } else if is_truncated || state.is_deferring(inputs.clock) {
            outcome.explanations.insert(address_id, Explained::Deferred);
        }
    }
    outcome
}

/// Public nodes refuse a long history's receipts in one batch.
pub(super) const RECEIPT_BATCH: usize = 20;

#[derive(Debug)]
struct Priced {
    records: Vec<TxRecord>,
    unpriced_from: Option<u64>,
}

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
) -> Result<Priced, EvmError> {
    // On the OP Stack only a bridge deposit runs at a gas price of zero. One to oneself names its own
    // sender on both layers, and the coin comes from the bridge.
    let is_own_deposit = |row: &NativeRow| {
        inputs.params.has_l1_data_fee && row.gas_price == Some(0) && row.to == Some(row.from)
    };
    let mut native = Cow::Borrowed(native);
    if native.iter().any(is_own_deposit) {
        for row in native.to_mut().iter_mut().filter(|row| is_own_deposit(row)) {
            row.from = Address::ZERO;
        }
    }
    let native = native.as_ref();
    let mut unpriced_from = None;
    if inputs.params.has_l1_data_fee {
        let sent: BTreeMap<B256, u64> = native
            .iter()
            .filter(|row| row.from == entry.owner)
            .map(|row| (row.hash, row.block_number))
            .collect();
        receipt_fee_wei.retain(|txid, _| sent.contains_key(txid));
        let mut unpriced: Vec<(u64, B256)> = sent
            .into_iter()
            .filter(|(txid, _)| !receipt_fee_wei.contains_key(txid))
            .map(|(txid, block)| (block, txid))
            .collect();
        unpriced.sort_unstable();
        for batch in unpriced.chunks(RECEIPT_BATCH) {
            let txids: Vec<B256> = batch.iter().map(|(_, txid)| *txid).collect();
            let Some(receipts) = inputs.in_time(inputs.client.receipts(&txids)).await else {
                unpriced_from = batch.first().map(|(block, _)| *block);
                break;
            };
            for (txid, receipt) in txids.iter().zip(receipts?) {
                if let Some(fee) = receipt.and_then(|receipt| receipt.fee_wei()) {
                    receipt_fee_wei.insert(*txid, fee);
                }
            }
        }
    }
    let coin = inputs.params.native();
    let mut records = record::of_native(coin, entry, native, internal, receipt_fee_wei, tip);
    let wrapped = record::weth9_rows(inputs.tokens, entry, native, internal);
    records.extend(record::of_tokens(
        inputs.tokens,
        entry,
        wrapped.iter().chain(tokens),
        native,
        receipt_fee_wei,
        tip,
    ));
    Ok(Priced { records, unpriced_from })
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
            nonce: None,
            from: address(1),
            to: None,
            value: 0,
            gas_used: Some(0),
            gas_price: Some(0),
            is_failed: false,
            call: None,
        };
        let reaching = HistoryPage::complete(vec![row.clone()]);
        assert_eq!(covered_to(&reaching, 10, 90), 90, "a later row may still join it below");

        let truncated = HistoryPage::truncated(vec![row]);
        assert_eq!(covered_to(&truncated, 10, 90), 96, "a truncated read stops below its last row");
    }
}
