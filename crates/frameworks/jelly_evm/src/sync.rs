//! A pass reads one tip and uses it for every confirmation depth. It emits records
//! before their cursors advance.

mod balances;
mod control;
mod indexed;
mod logs;
mod news;
mod reorg;
mod sends;

use std::collections::{BTreeMap, HashMap};

use alloy::primitives::B256;
use jelly_core::{
    ChainSyncProgress, Clock, ControlWatch, CursorBytes, CursorScope, CursorStore, Deadline,
    EventSink, ScanStream, TxRecord, WalletEvent,
};
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use self::balances::{Expected, Explained, expect_credits, judge_balances, read_sheets};
use self::control::observe_control;
use self::indexed::{Indexed, Indexing, indexed_history};
use self::logs::{LogWatch, Walked, log_history};
use self::sends::{Polled, poll_sends};
use crate::client::{EvmClient, Tip};
use crate::config::EvmConfig;
use crate::cursor::{Placeholder, ScanCursor, WindowSize};
use crate::error::EvmError;
use crate::history::HistoryApi;
use crate::ledger::Ledger;
use crate::node::{self, REQUEST_TIMEOUT};
use crate::params::EvmParams;
use crate::token::TokenTable;
use crate::watched::Watched;
use crate::{record, sent_set};

pub(crate) const TARGET: &str = "jelly::evm::sync";

const SCAN_STREAM: ScanStream = ScanStream::EvmLogScan;

/// Public nodes refuse more receipts than this in one batch.
const READ_BATCH: usize = 20;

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
    pub(crate) writing: &'a AsyncMutex<sent_set::Stored>,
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
    /// Passes read logs until then, because the history service won't serve this network.
    logs_until: Option<Deadline>,
    indexing_by_address: HashMap<i64, Indexing>,
    log_watches: HashMap<i64, LogWatch>,
    /// The height each address's unstored balance delta was first recorded at, so a retried
    /// judgment keeps the txid the failed pass gave it.
    deltas: HashMap<i64, u64>,
    expected: HashMap<B256, Expected>,
    outdated_until: HashMap<i64, Deadline>,
    missing_balances_until: Option<Deadline>,
    /// The height no reported sheet of each address is older than.
    reported_since: HashMap<i64, u64>,
    /// When this session has waited long enough for each send whose nonce counts as taken.
    replaced_at: HashMap<B256, Deadline>,
    control: ControlWatch,
    /// The nonce each address had when its code was last read.
    coded_nonces: HashMap<i64, u64>,
    pub(crate) has_old_tip: bool,
    /// The log walk left blocks it can read at once.
    pub(crate) is_behind: bool,
}

impl Carried {
    pub(crate) fn new(params: &EvmParams, config: &EvmConfig) -> Self {
        Self {
            window: WindowSize::new(params, config),
            logs_until: None,
            indexing_by_address: HashMap::new(),
            log_watches: HashMap::new(),
            deltas: HashMap::new(),
            expected: HashMap::new(),
            outdated_until: HashMap::new(),
            missing_balances_until: None,
            reported_since: HashMap::new(),
            replaced_at: HashMap::new(),
            control: ControlWatch::new(params.chain),
            coded_nonces: HashMap::new(),
            has_old_tip: false,
            is_behind: false,
        }
    }

    pub(crate) fn hurry(&mut self) {
        self.indexing_by_address.values_mut().for_each(Indexing::hurry);
        self.log_watches.values_mut().for_each(LogWatch::hurry);
    }
}

/// Receipts and history come before the balance judgment so it can tell an explained native change
/// from an unexplained one.
///
/// The sheet comes before history, because an indexed pass reads only addresses whose sheet shows
/// news.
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

    let Tip { height: tip, block_secs } = inputs.client.tip().await?;
    carried.has_old_tip = node::is_old(block_secs, inputs.clock);
    let ids: Vec<i64> = watched.iter().map(|entry| entry.address_id).collect();
    let mut cursors = load_cursors(inputs.cursors, &ids).await?;
    let stored = cursors.clone();
    let later_tokens = inputs.tokens.later_keys();
    for id in &ids {
        let cursor = cursors.entry(*id).or_default();
        cursor.cover(&later_tokens);
        if inputs.params.has_native_transfer_logs {
            cursor.count_coin_once();
        }
    }
    // Before any row goes out, because the store drops a native row that a token's row explains.
    // After a pass cut short, nothing else says the token was read.
    store_cursors(inputs, &stored, &cursors).await?;
    let Polled { spends, credits } =
        poll_sends(inputs, watched, tip, &mut cursors, carried).await?;
    expect_credits(&mut carried.expected, credits, inputs.clock);
    let sheets = read_sheets(inputs, watched, tip, &mut carried.missing_balances_until).await?;
    observe_control(inputs, watched, &sheets, carried).await;
    // Wide, because a node can trail the one an earlier pass asked.
    let highest = tip.max(sheets.height).saturating_add(inputs.params.indexer_lag_blocks());
    for cursor in cursors.values_mut() {
        cursor.forget_beyond(highest);
    }

    let mut indexed = Indexed::default();
    if carried.logs_until.is_some_and(|until| until.is_expired(inputs.clock)) {
        carried.logs_until = None;
    }
    if let Some(api) = inputs.history.filter(|_| carried.logs_until.is_none()) {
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
        carried.logs_until = indexed.outage.map(|outage| inputs.clock.deadline_in(outage));
    }
    let is_indexed = inputs.history.is_some() && carried.logs_until.is_none();
    carried.is_behind = false;
    if !is_indexed {
        let watches = &mut carried.log_watches;
        let Walked { size, is_behind } =
            log_history(inputs, watched, &sheets, &mut cursors, watches, tip, carried.window).await;
        carried.window = size;
        carried.is_behind = is_behind;
        // The log scan records every native transfer eventually, so a delta for a
        // change it hasn't reached yet would record the transfer twice.
        if inputs.params.has_native_transfer_logs {
            indexed.explanations =
                watched.iter().map(|entry| (entry.address_id, Explained::Wholly)).collect();
        }
    }

    let native = inputs.params.native();
    let changes =
        judge_balances(inputs, watched, &sheets, &mut cursors, &spends, carried, &indexed);
    // A claim needs `from < height <= at`, so `native_since` is a lower bound on the sheets' block
    // and `at` an upper one.
    let judged_at = tip.max(sheets.height);
    let now_unix_secs = inputs.clock.now_secs().ok();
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
            now_unix_secs,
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
    let is_read = |entry: &Watched| {
        let cursor = &cursors[&entry.address_id];
        let has_caught_up = if let Some(indexing_by_address) = indexing_by_address {
            indexing_by_address.get(&entry.address_id).is_some_and(Indexing::has_read_all)
        } else {
            cursor
                .frontiers
                .forward_to
                .is_some_and(|here| tip.saturating_sub(here) <= inputs.params.log_window_blocks)
        };
        has_caught_up && cursor.frontiers.is_backfill_complete(inputs.tokens.first_block())
    };
    ChainSyncProgress::at_tip(inputs.params.chain, tip, watched.iter().all(is_read))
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
