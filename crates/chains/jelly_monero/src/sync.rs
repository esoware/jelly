use std::collections::{BTreeMap, HashSet};
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, HeldReason, TxId, TxRecord,
    WalletEvent, duration_millis,
};
use jelly_net::NetError;
use monero_interface::ScannableBlock;
use monero_wallet::ScanError;
use parking_lot::Mutex;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::timeout;

use crate::account::MoneroAccount;
use crate::balance::MoneroBalance;
use crate::config::MoneroConfig;
use crate::cursor::Blobs;
use crate::error::MoneroError;
use crate::node::{Answered, MoneroNode, NodeChoice};
use crate::params::{ASSET, BLOCKS_A_DAY, CHAIN, MAX_ANSWER_TRANSACTIONS, TRUSTED_REORG_BLOCKS};
use crate::pending::{follow_up, read_returns};
use crate::pool::read_pool;
use crate::record::{Scanned, late_payment_records, record_block, spends_in};
use crate::state::{BlockLink, BlockRef, DoubtedOutput, OwnedOutput, ScanState, timelock_now_secs};
use crate::subaddress::Subaddress;
use crate::watched::Watched;
use crate::window::{Window, WindowScanner};

const TARGET: &str = "jelly::monero::sync";

const PROGRESS_EVERY_BLOCKS: u64 = 200;

/// Twice the blocks still arrive well inside the thirty seconds an attempt gets.
const QUICK_FETCH: Duration = Duration::from_secs(7);

pub(crate) struct Pass<'a> {
    pub node: &'a Arc<dyn MoneroNode>,
    pub account: &'a Arc<MoneroAccount>,
    pub config: &'a MoneroConfig,
    pub state: &'a Mutex<ScanState>,
    pub blobs: &'a Blobs,
    pub clock: &'a Arc<dyn Clock>,
    pub events: &'a dyn EventSink,
    pub deadline: Deadline,
    pub watched: &'a Watched,
}

#[derive(Debug)]
pub(crate) struct Carried {
    announced: BTreeMap<i64, BalanceUpdate>,
    /// Kept until the window changes, since building one takes about a quarter of a second.
    pub scanner: Option<WindowScanner>,
    request_blocks: u64,
    max_request_blocks: u64,
    /// The transactions read from the pool.
    pooled: HashSet<[u8; 32]>,
    /// The branches a second node denied, by the endpoint that served each.
    denied: BTreeMap<String, BlockRef>,
}

impl Carried {
    pub(crate) fn new(config: &MoneroConfig) -> Self {
        Self {
            announced: BTreeMap::new(),
            scanner: None,
            request_blocks: config.batch_blocks,
            max_request_blocks: config.max_batch_blocks,
            pooled: HashSet::new(),
            denied: BTreeMap::new(),
        }
    }

    /// Whether another node served this branch before. The wallet and the node that denies it
    /// can be the ones on the wrong one.
    fn deny(&mut self, endpoint: &str, first_block: BlockRef) -> bool {
        let is_known_elsewhere =
            self.denied.iter().any(|(other, block)| other != endpoint && *block == first_block);
        self.denied.insert(endpoint.to_owned(), first_block);
        is_known_elsewhere
    }

    /// Starts small again, so a pass that a batch held up too long isn't followed by another one.
    fn begin_pass(&mut self, config: &MoneroConfig) {
        self.request_blocks = self.request_blocks.min(config.batch_blocks);
    }

    fn note_answer(&mut self, config: &MoneroConfig, blocks: &[ScannableBlock], took_millis: u64) {
        if took_millis <= duration_millis(QUICK_FETCH) {
            // More transactions than fit into one answer save no round trip.
            let transactions: usize = blocks.iter().map(|block| block.transactions.len()).sum();
            let fitting =
                MAX_ANSWER_TRANSACTIONS * blocks.len() as u64 / (transactions as u64).max(1);
            self.request_blocks = (self.request_blocks * 2)
                .min(fitting.max(config.batch_blocks))
                .min(self.max_request_blocks);
        }
    }

    /// A batch too heavy for the time limit fails like any other request. Every shipped node has
    /// served `batch_blocks`, but one can refuse more than that each time it's asked.
    fn note_failure(&mut self, config: &MoneroConfig, asked_blocks: u64, error: &MoneroError) {
        if error.is_unsent() {
            return;
        }
        self.request_blocks = (self.request_blocks / 2).max(1);
        if asked_blocks > config.batch_blocks {
            self.max_request_blocks = (asked_blocks / 2).max(config.batch_blocks);
        }
    }

    /// The caller gives it back.
    pub(crate) async fn take_scanner(
        &mut self,
        account: &Arc<MoneroAccount>,
        window: Window,
    ) -> Result<WindowScanner, MoneroError> {
        if let Some(scanner) = self.scanner.take()
            && *scanner.window() == window
        {
            return Ok(scanner);
        }
        let account = Arc::clone(account);
        spawn_blocking(move || WindowScanner::new(&account, window))
            .await
            .map_err(|_| MoneroError::ScanTask)
    }
}

#[derive(Debug)]
pub(crate) struct Passed {
    pub progress: ChainSyncProgress,
    /// It read some blocks and left others, so the next pass has work and can get on with it.
    pub should_go_on: bool,
}

/// Scans before following up the sends, so they're judged against the newest chain.
///
/// Balances are compared with `announced`, not the state the pass started from,
/// because an unlock, a reservation, or a failed pass can change a balance between
/// passes.
pub(crate) async fn run(pass: &Pass<'_>, carried: &mut Carried) -> Result<Passed, MoneroError> {
    carried.begin_pass(pass.config);
    // A pass that fails leaves none, and the next one reads the whole pool again.
    let mut pooled = mem::take(&mut carried.pooled);
    let (restore_height, lookahead, generation) = {
        let state = pass.state.lock();
        (state.restore_height(), state.lookahead(), state.generation())
    };
    let committed =
        pass.blobs.restore_scan(pass.account.public_spend(), restore_height, lookahead).await?;
    let has_acknowledged = {
        let mut state = pass.state.lock();
        if state.generation() == generation {
            if state.next_height() != committed.next_height()
                || !state.recent_blocks().eq(committed.recent_blocks())
                || state.unmined() != committed.unmined()
            {
                carried.announced.clear();
                pooled.clear();
            }
            state.replace_scan(committed)
        } else {
            false
        }
    };
    let tip = pass.node.tip_height().await?;
    let late_payments = {
        let mut state = pass.state.lock();
        state.set_tip_height(tip);
        let known_tip = state.tip_height();
        late_payment_records(pass.watched, &mut state, known_tip)
    };
    for record in late_payments {
        pass.events.emit(WalletEvent::TxDetected(record)).await;
    }

    let reached = || {
        let state = pass.state.lock();
        (state.next_height(), state.rescan_height())
    };
    let before = reached();
    let mut scanned = scan_to_tip(pass, carried, tip).await;
    if scanned.is_ok() {
        // The main scan finds a fork, so one here only ends the rescan until then.
        scanned = scan_forward(pass, carried, tip, Walk::Again).await.map(drop);
    }
    if let Err(error) = scanned {
        // The rows of the blocks it did scan are out, so the next pass can go on from there.
        if reached() != before
            && let Err(unsaved) = pass.blobs.write_scan(pass.state).await
        {
            tracing::warn!(
                target: TARGET,
                error = %unsaved,
                "the progress of a failed monero pass was not saved"
            );
        }
        return Err(error);
    }
    recheck_indexes(pass).await;
    pass.state.lock().release_orphaned_spends();
    follow_up(pass, has_acknowledged).await?;
    if let Err(error) = read_pool(pass, carried, &mut pooled, tip).await {
        tracing::debug!(target: TARGET, %error, "the monero transaction pool could not be read");
        pooled.clear();
    }

    read_returns(pass, carried, tip).await?;

    let (synced, balances) = {
        let guard = pass.state.lock();
        let now_secs = timelock_now_secs(pass.clock.as_ref());
        let synced = guard.synced_height();
        // Blocks to read again count as unread.
        let synced = guard.rescan_height().map_or(synced, |rescan| rescan.saturating_sub(1));
        (synced, guard.balances(guard.tip_height(), now_secs))
    };
    for update in balance_changes(pass.watched, &carried.announced, &balances) {
        carried.announced.insert(update.address_id, update.clone());
        pass.events.emit(WalletEvent::BalanceChanged(update)).await;
    }
    pass.blobs.write_scan(pass.state).await?;
    carried.pooled = pooled;
    Ok(Passed {
        progress: progress_of(restore_height, synced, tip),
        should_go_on: synced < tip && reached() != before,
    })
}

/// Rewinds at most once, since two nodes on different branches would undo each other's
/// blocks for as long as they take turns.
async fn scan_to_tip(pass: &Pass<'_>, carried: &mut Carried, tip: u64) -> Result<(), MoneroError> {
    let Some(endpoint) = scan_forward(pass, carried, tip, Walk::Ahead).await? else {
        return Ok(());
    };
    let fork = locate_fork(pass, carried, &endpoint, tip).await?;
    let (should_rescan, removed) = {
        let mut state = pass.state.lock();
        let should_rescan = !state.has_block_below(fork);
        // The rescan reports again what the new chain holds, but reads nothing under the
        // birthday.
        let floor = if should_rescan { fork.min(state.restore_height()) } else { fork };
        state.return_to_pool(pass.watched, floor);
        (should_rescan, state.txids_from(floor))
    };
    for txid in removed {
        let txid = TxId::new(CHAIN, hex::encode(txid));
        pass.events.emit(WalletEvent::TxDropped(txid)).await;
    }
    if should_rescan {
        pass.state.lock().reset_scan();
        tracing::warn!(
            target: TARGET,
            fork,
            "a monero reorganization is deeper than this wallet remembers; rescanning"
        );
        return pass.blobs.write_scan(pass.state).await;
    }
    pass.state.lock().rewind_to(fork);
    tracing::info!(target: TARGET, fork, "a monero reorganization was located; rewinding");
    pass.blobs.write_scan(pass.state).await?;
    match scan_forward(pass, carried, tip, Walk::Ahead).await? {
        None => Ok(()),
        Some(_) => Err(MoneroError::ChainSplit),
    }
}

/// The first block the node at `endpoint` has replaced. Past a depth no reorganization has
/// reached, a second node has to agree before the wallet undoes anything.
async fn locate_fork(
    pass: &Pass<'_>,
    carried: &mut Carried,
    endpoint: &str,
    tip: u64,
) -> Result<u64, MoneroError> {
    let (oldest, newest) = {
        let state = pass.state.lock();
        let heights = || state.recent_blocks().map(|block| block.height);
        heights().min().zip(heights().max()).expect("a fork needs a remembered block")
    };
    // A node with a shorter chain has nothing above its tip to compare.
    let hashes =
        pass.node.block_hashes(NodeChoice::Only(endpoint), oldest..=newest.min(tip)).await?;
    let replaced = pass.state.lock().first_replaced(oldest, &hashes);
    let Some(first_block) = replaced else {
        // Its headers deny what its blocks said.
        pass.node.distrust(endpoint);
        return Err(MoneroError::ChainSplit);
    };
    let fork = first_block.height;
    if newest - fork < TRUSTED_REORG_BLOCKS {
        return Ok(fork);
    }
    match pass.node.block_hashes(NodeChoice::AnyBut(endpoint), fork..=fork).await {
        Ok(hashes) if pass.state.lock().first_replaced(fork, &hashes).is_none() => {
            if carried.deny(endpoint, first_block) {
                return Ok(fork);
            }
            tracing::warn!(
                target: TARGET,
                fork,
                "one monero node follows a branch another one does not have; it is asked last"
            );
            pass.node.distrust(endpoint);
            Err(MoneroError::ChainSplit)
        }
        // A user may run just one node.
        Ok(_) | Err(MoneroError::Net(NetError::NoEndpoints { .. })) => Ok(fork),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// Past the last block scanned.
    Ahead,
    /// Over the blocks scanned before the window grew.
    Again,
}

/// `Some` is the endpoint of a node on another branch, and nothing from the batch that
/// disagreed was applied.
async fn scan_forward(
    pass: &Pass<'_>,
    carried: &mut Carried,
    tip: u64,
    walk: Walk,
) -> Result<Option<String>, MoneroError> {
    let (restore, next, rescan, window, scan_id) = {
        let guard = pass.state.lock();
        (
            guard.restore_height(),
            guard.next_height(),
            guard.rescan_height(),
            guard.window(pass.config.lookahead()),
            ScanId::of(&guard, walk),
        )
    };
    let (start, end) = match walk {
        // A tip below the frontier means a lagging node or a shorter chain. Only a block
        // id tells them apart, so read the node's tip block rather than undo anything on
        // its word.
        Walk::Ahead if next > tip.saturating_add(1) => (tip.max(restore), tip),
        Walk::Ahead => (next.max(restore), tip),
        Walk::Again => {
            let Some(rescan) = rescan else { return Ok(None) };
            (rescan, tip.min(next - 1))
        }
    };
    if start > end || pass.deadline.is_expired(pass.clock.as_ref()) {
        return Ok(None);
    }
    let budget_end = start.saturating_add(pass.config.blocks_per_pass - 1).min(end);

    let mut scanner = carried.take_scanner(pass.account, window).await?;
    let mut reported = start;
    let checkpoint_every_millis = duration_millis(pass.config.checkpoint_interval);
    let mut last_checkpoint_millis = pass.clock.elapsed_millis();
    let mut fetching = JoinSet::new();
    spawn_fetch(pass, &mut fetching, start, budget_end, carried.request_blocks);

    while let Some(joined) = fetching.join_next().await {
        let Fetched { asked_blocks, answer, took_millis } =
            joined.map_err(|_| MoneroError::ScanTask)?;
        let Answered { value: mut blocks, endpoint } = match answer {
            Ok(answered) => {
                carried.note_answer(pass.config, &answered.value, took_millis);
                answered
            }
            Err(error) => {
                carried.note_failure(pass.config, asked_blocks, &error);
                return Err(error);
            }
        };
        if blocks.is_empty() {
            break;
        }
        let links = links_of(&blocks);
        let batch_end = links.last().expect("a batch with blocks has links").height;
        let frontier = batch_end + 1;
        if frontier <= budget_end && !pass.deadline.is_expired(pass.clock.as_ref()) {
            spawn_fetch(pass, &mut fetching, frontier, budget_end, carried.request_blocks);
        }

        if pass.state.lock().has_forked_from(&links) {
            carried.scanner = Some(scanner);
            return Ok(Some(endpoint));
        }
        if walk == Walk::Ahead {
            // The tip block of a node that is behind is already in the state, and noting it again
            // would forget the blocks remembered above it.
            blocks.drain(..links.partition_point(|link| link.height < next));
        }

        let account = Arc::clone(pass.account);
        let scanned = spawn_blocking(move || scan_blocks(scanner, &account, &blocks))
            .await
            .map_err(|_| MoneroError::ScanTask)?;
        let (returned, scanned) = scanned?;
        scanner = returned;

        let Some(events) = apply(pass, scanned, batch_end, tip, scan_id) else {
            tracing::info!(
                target: TARGET,
                "the monero scan started again during a pass; the next one goes on"
            );
            return Ok(None);
        };
        for event in events {
            pass.events.emit(event).await;
        }

        if frontier.saturating_sub(reported) >= PROGRESS_EVERY_BLOCKS || frontier > budget_end {
            reported = frontier;
            pass.events.try_emit(WalletEvent::SyncProgress(progress_of(restore, batch_end, tip)));
        }

        let now_millis = pass.clock.elapsed_millis();
        if now_millis.saturating_sub(last_checkpoint_millis) >= checkpoint_every_millis {
            last_checkpoint_millis = now_millis;
            pass.blobs.write_scan(pass.state).await?;
        }
    }
    carried.scanner = Some(scanner);
    Ok(None)
}

struct Fetched {
    asked_blocks: u64,
    answer: Result<Answered<Vec<ScannableBlock>>, MoneroError>,
    took_millis: u64,
}

fn spawn_fetch(
    pass: &Pass<'_>,
    fetching: &mut JoinSet<Fetched>,
    from: u64,
    budget_end: u64,
    request_blocks: u64,
) {
    let node = Arc::clone(pass.node);
    let clock = Arc::clone(pass.clock);
    let to = (from + request_blocks - 1).min(budget_end);
    fetching.spawn(async move {
        let started_millis = clock.elapsed_millis();
        let answer = node.blocks(NodeChoice::Any, from..=to).await;
        let took_millis = clock.elapsed_millis() - started_millis;
        Fetched { asked_blocks: to - from + 1, answer, took_millis }
    });
}

/// Asks another node too, in case the ring node contradicts itself.
async fn recheck_indexes(pass: &Pass<'_>) {
    let doubted = pass.state.lock().doubted();
    for (output, ring_endpoint) in doubted {
        let mut has_answer = false;
        let mut is_confirmed = false;
        for choice in [NodeChoice::Only(&ring_endpoint), NodeChoice::AnyBut(&ring_endpoint)] {
            if pass.deadline.is_expired(pass.clock.as_ref()) {
                return;
            }
            // The sends are followed up next, whatever a slow node does here.
            let left = pass.deadline.remaining(pass.clock.as_ref());
            let Ok(answer) = timeout(left, reread(pass, &output, choice)).await else { return };
            match answer {
                Ok(Some(is_corrected)) => {
                    has_answer = true;
                    is_confirmed = !is_corrected && matches!(choice, NodeChoice::AnyBut(_));
                    if is_corrected {
                        tracing::info!(
                            target: TARGET,
                            height = output.height,
                            "a monero output was placed wrongly on the blockchain; corrected"
                        );
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::debug!(
                    target: TARGET,
                    %error,
                    "a monero output's position could not be checked again"
                ),
            }
        }
        if has_answer {
            pass.state.lock().settle_doubt(&output);
        }
        if is_confirmed {
            tracing::warn!(
                target: TARGET,
                "a monero node denied an output another one has; it is asked last"
            );
            pass.node.distrust(&ring_endpoint);
        }
    }
}

/// Asking for the coin's block alone would show the node which coin is about to be spent. The
/// range never changes, since the blocks two ranges share would narrow it down.
async fn reread(
    pass: &Pass<'_>,
    output: &DoubtedOutput,
    choice: NodeChoice<'_>,
) -> Result<Option<bool>, MoneroError> {
    let request_blocks = pass.config.batch_blocks;
    let (restore_height, tip, window) = {
        let state = pass.state.lock();
        (state.restore_height(), state.tip_height(), state.window(pass.config.lookahead()))
    };
    let from = (output.height - output.height % request_blocks).max(restore_height);
    let to = (from + request_blocks - 1).min(tip);
    let Answered { value: blocks, .. } = pass.node.blocks(choice, from..=to).await?;
    let account = Arc::clone(pass.account);
    let scanned = spawn_blocking(move || {
        let scanner = WindowScanner::new(&account, window);
        scan_blocks(scanner, &account, &blocks).map(|(_, scanned)| scanned)
    })
    .await
    .map_err(|_| MoneroError::ScanTask)??;
    let block = scanned.into_iter().find(|scanned| scanned.block.height == output.height);
    Ok(block.map(|block| pass.state.lock().correct_indexes(output, block.outputs)))
}

fn scan_blocks(
    mut scanner: WindowScanner,
    account: &MoneroAccount,
    blocks: &[ScannableBlock],
) -> Result<(WindowScanner, Vec<Scanned>), MoneroError> {
    let mut scanned = Vec::with_capacity(blocks.len());
    for block in blocks {
        scanned.push(scan_block(&mut scanner, account, block)?);
    }
    Ok((scanner, scanned))
}

pub(crate) fn scan_block(
    scanner: &mut WindowScanner,
    account: &MoneroAccount,
    block: &ScannableBlock,
) -> Result<Scanned, MoneroError> {
    let height = block.block.number() as u64;
    let hash = block.block.hash();
    let timestamp_secs = block.block.header.timestamp;
    let found = match scanner.scan(block) {
        Ok(found) => found,
        Err(ScanError::UnsupportedProtocol(version)) => {
            return Err(MoneroError::ProtocolTooNew { version, height });
        }
        Err(ScanError::InvalidScannableBlock(_)) => {
            return Err(MoneroError::UnscannableBlock { height });
        }
    };
    let mut outputs = Vec::with_capacity(found.len());
    for output in found {
        let key_image = account.key_image(&output);
        outputs.push(OwnedOutput::new(output, height, timestamp_secs, key_image, None));
    }
    let spends = spends_in(block);
    Ok(Scanned { block: BlockRef { height, hash }, timestamp_secs, outputs, spends })
}

/// What a batch was read for. The main scan goes on when the window grows, because the rescan
/// that follows covers what it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScanId {
    walk: Walk,
    generation: u64,
    lookahead: Option<(u32, u32)>,
}

impl ScanId {
    fn of(state: &ScanState, walk: Walk) -> Self {
        let lookahead = (walk == Walk::Again).then(|| state.lookahead());
        Self { walk, generation: state.generation(), lookahead }
    }
}

/// `None` when the scan started again since the walk began. Applying the batch would mark
/// a range scanned that has to be read again.
fn apply(
    pass: &Pass<'_>,
    scanned: Vec<Scanned>,
    batch_end: u64,
    tip: u64,
    scan_id: ScanId,
) -> Option<Vec<WalletEvent>> {
    let mut records: Vec<TxRecord> = Vec::new();
    let mut guard = pass.state.lock();
    if ScanId::of(&guard, scan_id.walk) != scan_id {
        return None;
    }
    for scanned in scanned {
        let block = scanned.block;
        records.extend(record_block(pass.watched, &mut guard, scanned, tip));
        if scan_id.walk == Walk::Ahead {
            guard.note_block(block);
        }
    }
    match scan_id.walk {
        Walk::Ahead => guard.advance_to(batch_end + 1),
        Walk::Again => guard.rescan_from(batch_end + 1),
    }
    drop(guard);
    Some(records.into_iter().map(WalletEvent::TxDetected).collect())
}

fn balance_changes(
    watched: &Watched,
    announced: &BTreeMap<i64, BalanceUpdate>,
    balances: &BTreeMap<Subaddress, MoneroBalance>,
) -> Vec<BalanceUpdate> {
    let mut updates = Vec::new();
    for (subaddress, address_id) in watched.iter() {
        let balance = balances.get(&subaddress).copied().unwrap_or_default();
        let update = BalanceUpdate::new(address_id, ASSET, balance.total())
            .holding(HeldReason::Confirming, balance.confirming)
            .holding(HeldReason::Maturing, balance.maturing)
            .holding(HeldReason::Sending, balance.reserved);
        if announced.get(&address_id) != Some(&update) {
            updates.push(update);
        }
    }
    updates
}

fn links_of(blocks: &[ScannableBlock]) -> Vec<BlockLink> {
    let mut links = Vec::with_capacity(blocks.len());
    for block in blocks {
        links.push(BlockLink {
            height: block.block.number() as u64,
            hash: block.block.hash(),
            previous: block.block.header.previous,
        });
    }
    links
}

/// A wallet made at the tip starts a few blocks past the tip of a node that is behind. Any
/// further, and the restore height is wrong and nothing is being read.
const fn progress_of(restore_height: u64, synced: u64, tip: u64) -> ChainSyncProgress {
    let is_restore_reached = restore_height <= tip.saturating_add(BLOCKS_A_DAY);
    ChainSyncProgress {
        blocks_left: Some(tip.saturating_sub(synced)),
        ..ChainSyncProgress::at_tip(CHAIN, tip, synced >= tip && is_restore_reached)
    }
}

#[cfg(test)]
mod tests {
    use monero_wallet::block::{Block, BlockHeader};
    use monero_wallet::ringct::{RctProofs, RctPrunable};
    use monero_wallet::transaction::{Input, Timelock, Transaction, TransactionPrefix};

    use super::*;
    use crate::fixtures::{account, recorded_account};
    use crate::params::MAX_HARDFORK_VERSION;
    use crate::test_util::{recorded, recorded_block};
    use crate::window::Lookahead;

    #[test]
    fn progress_reports_the_blocks_between_the_scan_and_the_tip() {
        let full = progress_of(500, 1_100, 1_100);
        assert_eq!(full.blocks_left, Some(0));
        assert_eq!(full.tip_height, Some(1_100));
        assert!(full.is_history_complete);

        let partial = progress_of(500, 600, 1_100);
        assert_eq!(partial.blocks_left, Some(500));
        assert_eq!(partial.tip_height, Some(1_100));
        assert!(!partial.is_history_complete);

        let ahead = progress_of(500, 1_200, 1_100);
        assert_eq!(ahead.blocks_left, Some(0), "the node is behind");
        assert_eq!(ahead.tip_height, Some(1_100));
        assert!(ahead.is_history_complete);

        let reached = |restore_height| progress_of(restore_height, restore_height, 1_100);
        assert!(reached(1_100 + BLOCKS_A_DAY).is_history_complete);
        assert!(!reached(1_101 + BLOCKS_A_DAY).is_history_complete);
    }

    #[test]
    fn a_denied_branch_is_followed_once_a_second_node_serves_it() {
        let mut carried = Carried::new(&MoneroConfig::default());
        let branch = |byte| BlockRef { height: 500, hash: [byte; 32] };
        assert!(!carried.deny("https://one.invalid", branch(1)));
        assert!(!carried.deny("https://one.invalid", branch(1)), "the same node again");
        assert!(!carried.deny("https://two.invalid", branch(2)), "another branch");
        assert!(carried.deny("https://three.invalid", branch(1)));
    }

    fn block_at_hardfork(version: u8) -> ScannableBlock {
        let header = BlockHeader {
            hardfork_version: version,
            hardfork_signal: version,
            timestamp: 1_700_000_000,
            previous: [0; 32],
            nonce: 0,
        };
        let miner = Transaction::V2 {
            prefix: TransactionPrefix {
                additional_timelock: Timelock::None,
                inputs: vec![Input::Gen(1)],
                outputs: Vec::new(),
                extra: Vec::new(),
            },
            proofs: None,
        };
        ScannableBlock {
            block: Block::new(header, miner, Vec::new()).expect("a well-formed block"),
            transactions: Vec::new(),
            output_index_for_first_ringct_output: Some(0),
        }
    }

    fn scanner(account: &Arc<MoneroAccount>) -> WindowScanner {
        let window = Window::new((1, 1), Lookahead { major: 1, minor: 1 });
        WindowScanner::new(account, window)
    }

    #[test]
    fn the_scanner_refuses_exactly_the_hardforks_past_the_ceiling() {
        let account = Arc::new(account());
        let newest =
            scan_blocks(scanner(&account), &account, &[block_at_hardfork(MAX_HARDFORK_VERSION)]);
        assert!(newest.is_ok(), "the newest hardfork this build reads scans");

        let next = MAX_HARDFORK_VERSION + 1;
        let refused = scan_blocks(scanner(&account), &account, &[block_at_hardfork(next)]);
        assert!(
            matches!(refused, Err(MoneroError::ProtocolTooNew { version, height: 1 }) if version == next),
            "the next one is refused by name"
        );
    }

    /// wallet2 once believed the `RingCT` data of a miner transaction, which let a miner fake a
    /// deposit of any size.
    #[test]
    fn a_miner_transaction_pays_what_it_shows_in_the_clear() {
        let recorded = recorded();
        let mut block = recorded_block(&recorded);
        let paying = block.transactions.remove(0);
        let Transaction::V2 { mut prefix, proofs: Some(proofs) } = paying else {
            panic!("the recorded transaction is a RingCT one");
        };
        for output in &mut prefix.outputs {
            output.amount = Some(1);
        }
        prefix.inputs = vec![Input::Gen(block.block.number())];
        let prunable = RctPrunable::MlsagBorromean { mlsags: Vec::new(), borromean: Vec::new() };
        let miner =
            Transaction::V2 { prefix, proofs: Some(RctProofs { base: proofs.base, prunable }) };
        block.block = Block::new(block.block.header, miner, Vec::new()).expect("a block");

        let account = Arc::new(recorded_account());
        let (_, scanned) =
            scan_blocks(scanner(&account), &account, &[block]).expect("the block scans");
        let amounts: Vec<u64> = scanned[0].outputs.iter().map(OwnedOutput::amount).collect();
        assert!(recorded.output_amount > 1, "the RingCT data holds more");
        assert_eq!(amounts, [1, 1]);
    }
}
