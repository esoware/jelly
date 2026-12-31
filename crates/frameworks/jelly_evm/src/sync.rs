//! A pass reads one tip and uses it for every confirmation depth. It emits records
//! before their cursors advance.

mod balances;
mod indexed;
mod logs;
mod reorg;
mod sends;

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use alloy::primitives::B256;
use jelly_core::{
    ChainSyncProgress, Clock, CursorBytes, CursorScope, CursorStore, Deadline, EventSink,
    ScanStream, TxRecord, WalletEvent,
};
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use self::balances::{
    Expected, Explained, Sheet, expect_credits, judge_balances, read_sheets, report_balances,
};
use self::indexed::{Indexed, Indexing, indexed_history};
use self::logs::{due, log_history};
use self::sends::{Polled, poll_sends};
use crate::client::EvmClient;
use crate::config::EvmConfig;
use crate::cursor::{Placeholder, ScanCursor, WindowSize};
use crate::error::EvmError;
use crate::history::HistoryApi;
use crate::ledger::Ledger;
use crate::node::REQUEST_TIMEOUT;
use crate::params::EvmParams;
use crate::record;
use crate::token::TokenTable;
use crate::watched::Watched;

pub(crate) const TARGET: &str = "jelly::evm::sync";

const SCAN_STREAM: ScanStream = ScanStream::EvmLogScan;

/// How long passes read logs once the history service won't serve this network.
const HISTORY_OUTAGE: Duration = Duration::from_hours(1);

#[derive(Debug)]
pub(crate) struct PassInputs<'a> {
    pub(crate) params: &'static EvmParams,
    pub(crate) config: &'a EvmConfig,
    pub(crate) tokens: &'a TokenTable,
    pub(crate) client: &'a EvmClient,
    pub(crate) history: Option<&'a dyn HistoryApi>,
    pub(crate) cursors: &'a dyn CursorStore,
    pub(crate) clock: &'a dyn Clock,
    pub(crate) ledger: &'a Mutex<Ledger>,
    pub(crate) writing: &'a AsyncMutex<()>,
    pub(crate) events: &'a dyn EventSink,
    pub(crate) deadline: Deadline,
}

impl PassInputs<'_> {
    fn is_out_of_time(&self) -> bool {
        self.deadline.is_expired(self.clock)
    }

    /// A read under way at the deadline gets one request's time, because a walk over slow endpoints
    /// outlasts the pass's grace.
    async fn in_time<T>(&self, read: impl Future<Output = T>) -> Option<T> {
        if self.is_out_of_time() {
            return None;
        }
        let left = self.deadline.remaining(self.clock).saturating_add(REQUEST_TIMEOUT);
        timeout(left, read).await.ok()
    }
}

#[derive(Debug)]
pub(crate) struct Carried {
    window: WindowSize,
    /// The log walk read a whole window that ends over another one short of the tip.
    pub(crate) is_behind: bool,
    logs_until: Deadline,
    indexing_by_address: HashMap<i64, Indexing>,
    log_news: HashMap<i64, (Sheet, u64)>,
    /// The height each address's unstored balance delta was first recorded at, so a retried
    /// judgment keeps the txid the failed pass gave it.
    deltas: HashMap<i64, u64>,
    expected: HashMap<B256, Expected>,
    outdated_until: HashMap<i64, Deadline>,
    /// When passes stop waiting for an endpoint that has the balances of the tip.
    missing_until: Option<Deadline>,
    /// The height no reported sheet of each address is older than.
    reported_since: HashMap<i64, u64>,
    /// When a send whose nonce counts as taken is given up.
    replaced_at: HashMap<B256, Deadline>,
}

impl Carried {
    pub(crate) fn new(params: &EvmParams, config: &EvmConfig) -> Self {
        Self {
            window: WindowSize::new(params, config),
            is_behind: false,
            logs_until: Deadline::EXPIRED,
            indexing_by_address: HashMap::new(),
            log_news: HashMap::new(),
            deltas: HashMap::new(),
            expected: HashMap::new(),
            outdated_until: HashMap::new(),
            missing_until: None,
            reported_since: HashMap::new(),
            replaced_at: HashMap::new(),
        }
    }

    pub(crate) fn hurry(&mut self) {
        self.indexing_by_address.values_mut().for_each(|indexing| indexing.reread.hurry());
        self.log_news.clear();
    }
}

/// Receipts and history come before the balance judgment so it can tell an explained native change
/// from an unexplained one.
///
/// The sheet comes before history, because an indexed pass reads only addresses whose sheet shows
/// news. So does its report, because the history of one address alone can take the rest of the pass.
pub(crate) async fn run(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    carried: &mut Carried,
) -> Result<ChainSyncProgress, EvmError> {
    let chain = inputs.params.chain;
    if watched.is_empty() {
        return Ok(ChainSyncProgress {
            chain,
            tip_height: None,
            blocks_left: None,
            is_history_complete: true,
        });
    }

    let tip = inputs.client.block_number().await?;
    let ids: Vec<i64> = watched.iter().map(|entry| entry.address_id).collect();
    let mut cursors = load_cursors(inputs.cursors, &ids).await?;
    let stored = cursors.clone();
    let later_tokens = inputs.tokens.later_keys();
    for id in &ids {
        cursors.entry(*id).or_default().cover(&later_tokens);
    }
    // Before any row goes out, because the store drops a native row that a token's row explains.
    // After a pass cut short, nothing else says the token was read.
    store_cursors(inputs, &stored, &cursors).await?;
    let Polled { spends, credits } =
        poll_sends(inputs, watched, tip, &mut cursors, carried).await?;
    expect_credits(&mut carried.expected, credits, inputs.clock);
    let sheets = read_sheets(inputs, watched, tip, &mut carried.missing_until).await?;
    let current = report_balances(inputs, watched, &sheets, &cursors, carried);
    for (entry, _) in watched.iter().zip(&sheets.rows).filter(|(_, sheet)| sheet.is_unused()) {
        let cursor = cursors.entry(entry.address_id).or_default();
        // Only the second time, because one node can answer zero by mistake.
        if cursor.has_been_unused && cursor.backfill_from.is_some_and(|from| from <= sheets.since) {
            cursor.backfill_from = Some(0);
        }
        cursor.has_been_unused = true;
    }
    // Wide, because a node can trail the one an earlier pass asked.
    let highest = tip.max(sheets.height).saturating_add(inputs.params.indexer_lag_blocks());
    for cursor in cursors.values_mut() {
        cursor.forget_beyond(highest);
    }

    let mut indexed = Indexed::default();
    if let Some(api) = inputs.history.filter(|_| carried.logs_until.is_expired(inputs.clock)) {
        indexed = indexed_history(
            inputs,
            api,
            watched,
            &sheets,
            &mut cursors,
            &mut carried.indexing_by_address,
            tip,
        )
        .await;
        if indexed.is_unserved {
            carried.logs_until = inputs.clock.deadline_in(HISTORY_OUTAGE);
        }
    }
    let is_indexed = inputs.history.is_some() && carried.logs_until.is_expired(inputs.clock);
    carried.is_behind = false;
    if !is_indexed {
        let due = due(inputs, watched, &sheets, &cursors, &mut carried.log_news, tip);
        let walk = log_history(inputs, &due, &mut cursors, tip, carried.window).await;
        carried.window = walk.window;
        carried.is_behind = walk.is_behind;
        // The log scan records every native transfer eventually, so a delta for a
        // change it hasn't reached yet would record the transfer twice.
        if inputs.params.has_native_transfer_logs {
            indexed.explanations =
                watched.iter().map(|entry| (entry.address_id, Explained::Wholly)).collect();
        }
    }

    let native = inputs.params.native();
    let expected = &mut carried.expected;
    let changes =
        judge_balances(inputs.clock, &current, &sheets, &mut cursors, &spends, expected, indexed);
    // A claim needs `from < height <= at`, so `native_since` is a lower bound on the sheets' block
    // and `at` an upper one.
    let judged_at = tip.max(sheets.height);
    for change in changes {
        let cursor = cursors.entry(change.entry.address_id).or_default();
        let at = *carried
            .deltas
            .entry(change.entry.address_id)
            .or_insert_with(|| cursor.placeholder_height(judged_at));
        let record = record::of_balance_delta(
            &change.entry,
            native,
            change.previous,
            change.current,
            at,
            inputs.clock.now_secs().ok(),
        );
        cursor.remember(Placeholder {
            from: change.since,
            at,
            is_incoming: change.current > change.previous,
            wei: change.current.abs_diff(change.previous),
        });
        inputs.events.emit(WalletEvent::TxDetected(record)).await;
    }
    store_cursors(inputs, &stored, &cursors).await?;

    let judgment = |cursor: &ScanCursor| (cursor.native_balance, cursor.native_nonce);
    carried.deltas.retain(|address_id, _| {
        cursors
            .get(address_id)
            .is_some_and(|cursor| stored.get(address_id).map(judgment) == Some(judgment(cursor)))
    });

    let indexing_by_address = is_indexed.then_some(&carried.indexing_by_address);
    Ok(progress(inputs, watched, &cursors, indexing_by_address, tip))
}

/// An indexed cursor can trail the tip for a long time, because a quiet address is seldom reread.
/// A log walk that trails by more than a window is still catching up.
fn progress(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    cursors: &BTreeMap<i64, ScanCursor>,
    indexing_by_address: Option<&HashMap<i64, Indexing>>,
    tip: u64,
) -> ChainSyncProgress {
    let params = inputs.params;
    let floor = inputs.tokens.first_block(params);
    let is_read = |entry: &Watched| {
        let cursor = &cursors[&entry.address_id];
        let has_caught_up = if let Some(indexing_by_address) = indexing_by_address {
            indexing_by_address.get(&entry.address_id).is_some_and(Indexing::has_read_all)
        } else {
            cursor
                .forward_to
                .is_some_and(|here| tip.saturating_sub(here) <= params.log_window_blocks)
        };
        has_caught_up && (cursor.has_been_unused || cursor.is_backfill_complete(floor))
    };
    ChainSyncProgress::at_tip(params.chain, tip, watched.iter().all(is_read))
}

pub(crate) async fn load_cursors(
    cursors: &dyn CursorStore,
    address_ids: &[i64],
) -> Result<BTreeMap<i64, ScanCursor>, EvmError> {
    let scopes: Vec<CursorScope> = address_ids.iter().copied().map(CursorScope::Address).collect();
    let rows = cursors.load_scans(&scopes, &[SCAN_STREAM]).await.map_err(EvmError::Cursor)?;
    rows.into_iter()
        .map(|row| {
            row.scope
                .address_id()
                .zip(row.cursor.with_bytes(ScanCursor::decode))
                .ok_or(EvmError::UnreadableState)
        })
        .collect()
}

/// Writing the record then drops the placeholder it accounts for.
fn name_placeholder(
    cursors: &mut BTreeMap<i64, ScanCursor>,
    watched: &[Watched],
    record: &mut TxRecord,
) {
    if let Some(entry) = watched.iter().find(|entry| entry.address_id == record.address_id)
        && let Some(cursor) = cursors.get_mut(&entry.address_id)
    {
        cursor.claim(entry.owner, record);
    }
}

async fn store_cursors(
    inputs: &PassInputs<'_>,
    stored: &BTreeMap<i64, ScanCursor>,
    cursors: &BTreeMap<i64, ScanCursor>,
) -> Result<(), EvmError> {
    for (address_id, cursor) in cursors {
        if stored.get(address_id) != Some(cursor) {
            store_cursor(inputs, *address_id, cursor).await?;
        }
    }
    Ok(())
}

async fn store_cursor(
    inputs: &PassInputs<'_>,
    address_id: i64,
    cursor: &ScanCursor,
) -> Result<(), EvmError> {
    let bytes = CursorBytes::new(cursor.encode());
    let scope = CursorScope::Address(address_id);
    inputs.cursors.advance(scope, SCAN_STREAM, bytes).await.map_err(EvmError::Cursor)
}
