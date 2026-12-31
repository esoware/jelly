use std::collections::{BTreeMap, HashSet};
use std::mem;
use std::sync::Arc;
use std::thread::{self, available_parallelism};
use std::time::Duration;

use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, HeldReason, TxId,
    TxRecord, TxRetraction, WalletEvent, duration_millis,
};
use jelly_net::NetError;
use monero_address::SubaddressIndex;
use monero_interface::ScannableBlock;
use monero_wallet::block::{Block, BlockHeader};
use monero_wallet::transaction::{Input, Pruned, Timelock, Transaction, TransactionPrefix};
use monero_wallet::{ScanError, Scanner};
use parking_lot::Mutex;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::timeout;

use crate::account::MoneroAccount;
use crate::balance::MoneroBalance;
use crate::config::MoneroConfig;
use crate::cursor::{Blobs, RestoredScan};
use crate::entry::start_height;
use crate::error::MoneroError;
use crate::node::{MoneroNode, NodeChoice, height_index};
use crate::params::{ASSET, CHAIN, MAX_HARDFORK_VERSION};
use crate::pending::follow_up;
use crate::record::{Scanned, late_payment_records, record_block, spends_in};
use crate::rpc::hash_in;
use crate::state::{
    BlockLink, BlockRef, DoubtedOutput, OwnedOutput, ScanState, followed, timelock_now_secs,
};
use crate::subaddress::{Lookahead, Subaddress};
use crate::watched::Watched;

const TARGET: &str = "jelly::monero::sync";

/// Undone on one node's word. Mainnet's deepest reorganization took 18 blocks, in September 2025.
pub(crate) const TRUSTED_REORG_BLOCKS: u64 = 20;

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

pub(crate) struct Carried {
    announced: BTreeMap<i64, BalanceUpdate>,
    /// Kept, since registering the subaddresses takes about a quarter of a second.
    scanner: Option<WindowScanner>,
    request_blocks: u64,
    max_request_blocks: u64,
    /// The transactions read from the pool.
    pooled: HashSet<[u8; 32]>,
    /// Until a pass has chosen where the scan starts. The chain is higher later, and what the first
    /// scan found could lie below.
    generated_at_unix_secs: Option<i64>,
}

impl Carried {
    pub(crate) fn new(config: &MoneroConfig, generated_at_unix_secs: Option<i64>) -> Self {
        Self {
            announced: BTreeMap::new(),
            scanner: None,
            request_blocks: config.batch_blocks,
            max_request_blocks: config.max_batch_blocks,
            pooled: HashSet::new(),
            generated_at_unix_secs,
        }
    }

    fn note_answer(&mut self, took_millis: u64) {
        if took_millis <= duration_millis(QUICK_FETCH) {
            self.request_blocks = (self.request_blocks * 2).min(self.max_request_blocks);
        }
    }

    /// A batch too heavy for the time limit fails like any other request. A node can refuse more
    /// than `batch_blocks` each time it's asked, but every shipped one has served that many.
    fn note_failure(&mut self, config: &MoneroConfig, error: &MoneroError) {
        if !error.is_unsent() {
            self.request_blocks = (self.request_blocks / 2).max(1);
            self.max_request_blocks = self.request_blocks.max(config.batch_blocks);
        }
    }
}

/// Finds only what is paid to a subaddress it registered before.
#[derive(Clone)]
struct WindowScanner {
    scanner: Scanner,
    window: Lookahead,
    step: Lookahead,
}

impl WindowScanner {
    fn new(account: &MoneroAccount, step: Lookahead) -> Self {
        let scanner = Scanner::new(account.view_pair().clone());
        Self { scanner, window: Lookahead::new(0, 0), step }
    }

    /// Each subaddress costs a point multiplication, so callers run this on a blocking thread.
    fn widen(&mut self, wanted: Lookahead) {
        let known = self.window;
        self.window = Lookahead {
            major: wanted.major.max(known.major),
            minor: wanted.minor.max(known.minor),
        };
        for account in 0..self.window.major {
            let first = if account < known.major { known.minor } else { 0 };
            for address in first..self.window.minor {
                if let Some(index) = SubaddressIndex::new(account, address) {
                    self.scanner.register_subaddress(index);
                }
            }
        }
    }

    fn scan(
        &mut self,
        account: &MoneroAccount,
        block: &ScannableBlock,
    ) -> Result<Scanned, MoneroError> {
        let height = block.block.number() as u64;
        let timestamp_secs = block.block.header.timestamp;
        let outputs = loop {
            let found = match self.scanner.scan(block.clone()) {
                Ok(found) => found.ignore_additional_timelock(),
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
            let window = outputs
                .iter()
                .fold(self.window, |window, paid| followed(window, paid.subaddress(), self.step));
            if window == self.window {
                break outputs;
            }
            // The block can pay subaddresses that only the wider window holds.
            self.widen(window);
        };
        Ok(Scanned {
            block: BlockRef { height, hash: block.block.hash() },
            timestamp_secs,
            outputs,
            spends: spends_in(block),
            is_pool: false,
        })
    }
}

/// Scans before following up the sends, so they're judged against the newest chain.
///
/// Balances are compared with `announced`, not the state the pass started from,
/// because an unlock, a reservation, or a failed pass can change a balance between
/// passes.
pub(crate) async fn run(
    pass: &Pass<'_>,
    carried: &mut Carried,
) -> Result<ChainSyncProgress, MoneroError> {
    let (restore_height, lookahead, generation) = {
        let state = pass.state.lock();
        (state.restore_height(), state.lookahead(), state.generation())
    };
    let RestoredScan { state: committed, is_new } = pass
        .blobs
        .restore_scan(
            pass.account.public_spend(),
            restore_height,
            carried.generated_at_unix_secs,
            lookahead,
        )
        .await?;
    {
        let mut state = pass.state.lock();
        if state.generation() == generation {
            if state.next_height() != committed.next_height()
                || !state.recent_blocks().eq(committed.recent_blocks())
            {
                carried.announced.clear();
                carried.pooled.clear();
            }
            state.replace_scan(committed);
        }
    }
    let tip = pass.node.tip_height().await?;
    let generated_at = carried.generated_at_unix_secs.take().filter(|_| is_new);
    let start = generated_at
        .zip(pass.clock.now_secs().ok())
        .and_then(|(generated_at, now)| start_height(generated_at, now, tip));
    let late_payments = {
        let mut state = pass.state.lock();
        state.set_tip_height(tip);
        if let Some(start) = start {
            state.start_at(start);
        }
        let known_tip = state.tip_height();
        late_payment_records(pass.watched, &mut state, known_tip)
    };
    for record in late_payments {
        pass.events.emit(WalletEvent::TxDetected(record)).await;
    }

    let frontier = pass.state.lock().next_height();
    let scanned = scan_to_tip(pass, carried, tip).await;
    if let Err(error) = scanned {
        // The rows of the blocks it did scan are out, so the next pass can go on from there.
        if pass.state.lock().next_height() != frontier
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
    recheck_indexes(pass, carried).await;
    follow_up(pass).await?;
    let pooled = read_pool(pass, carried, tip).await.unwrap_or_else(|error| {
        tracing::debug!(target: TARGET, %error, "the monero transaction pool could not be read");
        HashSet::new()
    });

    let (synced, balances, paid) = {
        let mut guard = pass.state.lock();
        guard.release_orphaned_spends();
        let now_secs = timelock_now_secs(pass.clock.as_ref());
        let balances = guard.balances(guard.tip_height(), now_secs);
        (guard.synced_height(), balances, guard.paid_in_flight())
    };
    for update in balance_changes(pass.watched, &carried.announced, &balances, &paid) {
        carried.announced.insert(update.address_id, update.clone());
        pass.events.emit(WalletEvent::BalanceChanged(update)).await;
    }
    pass.blobs.write_scan(pass.state).await?;
    // The next pass reads the whole pool again unless this one gets here.
    carried.pooled = pooled;
    Ok(progress_of(restore_height, synced, tip))
}

/// Rewinds at most once, since two nodes on different branches would undo each other's blocks for
/// as long as they take turns.
async fn scan_to_tip(pass: &Pass<'_>, carried: &mut Carried, tip: u64) -> Result<(), MoneroError> {
    let mut has_rewound = false;
    loop {
        let Some(endpoint) = scan_forward(pass, carried, tip).await? else { return Ok(()) };
        if has_rewound {
            return Err(MoneroError::ChainSplit);
        }
        let fork = locate_fork(pass, &endpoint, tip).await?;
        let (should_rescan, removed) = {
            let mut state = pass.state.lock();
            let should_rescan = !state.has_block_below(fork);
            // The rescan reports again what the new chain holds, but reads nothing under the
            // birthday.
            let floor = if should_rescan { fork.min(state.restore_height()) } else { fork };
            state.return_to_pool(floor);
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
            pass.blobs.write_scan(pass.state).await?;
            return Ok(());
        }
        pass.state.lock().rewind_to(fork);
        tracing::info!(target: TARGET, fork, "a monero reorganization was located; rewinding");
        pass.blobs.write_scan(pass.state).await?;
        has_rewound = true;
    }
}

/// The first block the node at `endpoint` has replaced. A second node has to agree before the
/// wallet undoes more than any reorganization has.
async fn locate_fork(pass: &Pass<'_>, endpoint: &str, tip: u64) -> Result<u64, MoneroError> {
    let known: Vec<BlockRef> = pass.state.lock().recent_blocks().copied().collect();
    let (Some(oldest), Some(newest)) = (known.first(), known.last()) else {
        return Err(MoneroError::ChainSplit);
    };
    let range = oldest.height..=newest.height.min(tip);
    let hashes = pass.node.block_hashes(NodeChoice::Only(endpoint), range).await?;
    let replaced = known.iter().zip(hashes).find(|&(block, hash)| block.hash != hash);
    let Some((&BlockRef { height: fork, hash }, _)) = replaced else {
        return Err(MoneroError::ChainSplit);
    };
    if newest.height - fork < TRUSTED_REORG_BLOCKS {
        return Ok(fork);
    }
    match pass.node.block_hashes(NodeChoice::AnyBut(endpoint), fork..=fork).await {
        Ok(hashes) if hashes.contains(&hash) => {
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

/// `Some` is the endpoint of a node on another branch, and nothing from the batch that disagreed
/// was applied.
async fn scan_forward(
    pass: &Pass<'_>,
    carried: &mut Carried,
    tip: u64,
) -> Result<Option<String>, MoneroError> {
    let (restore, next, generation) = {
        let guard = pass.state.lock();
        (guard.restore_height(), guard.next_height(), guard.generation())
    };
    // A tip below the frontier means a lagging node or a shorter chain. Only a block
    // id tells them apart, so read the node's tip block rather than undo anything on
    // its word.
    let from = if next > tip.saturating_add(1) { tip } else { next };
    let start = from.max(restore);
    if start > tip || pass.deadline.is_expired(pass.clock.as_ref()) {
        return Ok(None);
    }
    let budget_end = next.saturating_add(pass.config.blocks_per_pass - 1).min(tip);

    let mut reported = next;
    let checkpoint_every_millis = duration_millis(pass.config.checkpoint_interval);
    let mut last_checkpoint_millis = pass.clock.elapsed_millis();
    let mut fetching = JoinSet::new();
    spawn_fetch(pass, &mut fetching, start, budget_end, carried.request_blocks);

    while let Some(joined) = fetching.join_next().await {
        let Fetched { to, answer, took_millis } =
            joined.map_err(|_| MoneroError::Task { what: "the block scan" })?;
        let (mut blocks, endpoint) =
            answer.inspect_err(|error| carried.note_failure(pass.config, error))?;
        if blocks.is_empty() {
            break;
        }
        let links = links_of(&blocks);
        let batch_end = links.last().expect("a batch with blocks has links").height;
        // A node that stopped short was only quick about a part.
        if batch_end == to {
            carried.note_answer(took_millis);
        }
        let frontier = batch_end + 1;
        if frontier <= budget_end && !pass.deadline.is_expired(pass.clock.as_ref()) {
            spawn_fetch(pass, &mut fetching, frontier, budget_end, carried.request_blocks);
        }

        if pass.state.lock().fork_in(&links).is_some() {
            return Ok(Some(endpoint));
        }
        // The tip block of a node that is behind is already in the state.
        blocks.drain(..links.partition_point(|link| link.height < next));

        let scanned = scan(pass, carried, blocks).await?;
        let Some(records) = apply(pass, scanned, batch_end, tip, generation) else {
            tracing::info!(
                target: TARGET,
                "the monero scan was reset during a pass; it starts again on the next one"
            );
            return Ok(None);
        };
        for record in records {
            pass.events.emit(WalletEvent::TxDetected(record)).await;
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
    Ok(None)
}

struct Fetched {
    /// The last block asked for.
    to: u64,
    answer: Result<(Vec<ScannableBlock>, String), MoneroError>,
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
        Fetched { to, answer, took_millis: clock.elapsed_millis() - started_millis }
    });
}

/// The request shows the ring node which coin it denied, so it's asked only if no other answers.
async fn recheck_indexes(pass: &Pass<'_>, carried: &mut Carried) {
    let doubted = pass.state.lock().doubted();
    for (output, ring_endpoint) in doubted {
        for choice in [NodeChoice::AnyBut(&ring_endpoint), NodeChoice::Only(&ring_endpoint)] {
            if pass.deadline.is_expired(pass.clock.as_ref()) {
                return;
            }
            // The sends are followed up next, whatever a slow node does here.
            let left = pass.deadline.remaining(pass.clock.as_ref());
            let Ok(answer) = timeout(left, reread(pass, carried, &output, choice)).await else {
                return;
            };
            match answer {
                Ok(Some(is_corrected)) => {
                    if is_corrected {
                        tracing::info!(
                            target: TARGET,
                            height = output.height,
                            "a monero output was placed wrongly on the blockchain; corrected"
                        );
                    }
                    pass.state.lock().settle_doubt(&output);
                    break;
                }
                Ok(None) => {}
                Err(error) => tracing::debug!(
                    target: TARGET,
                    %error,
                    "a monero output's position could not be checked again"
                ),
            }
        }
    }
}

/// Asking for the coin's block alone would show the node which coin is about to be spent. The
/// range never changes, since the blocks two ranges share would narrow it down.
async fn reread(
    pass: &Pass<'_>,
    carried: &mut Carried,
    output: &DoubtedOutput,
    choice: NodeChoice<'_>,
) -> Result<Option<bool>, MoneroError> {
    let request_blocks = pass.config.batch_blocks;
    let (restore_height, tip) = {
        let state = pass.state.lock();
        (state.restore_height(), state.tip_height())
    };
    let from = (output.height - output.height % request_blocks).max(restore_height);
    let to = (from + request_blocks - 1).min(tip);
    let (blocks, _) = pass.node.blocks(choice, from..=to).await?;
    let scanned = scan(pass, carried, blocks).await?;
    let block = scanned.into_iter().find(|scanned| scanned.block.height == output.height);
    Ok(block.map(|block| pass.state.lock().correct_indexes(output, block.outputs)))
}

async fn scan(
    pass: &Pass<'_>,
    carried: &mut Carried,
    blocks: Vec<ScannableBlock>,
) -> Result<Vec<Scanned>, MoneroError> {
    let step = pass.config.lookahead();
    let window = pass.state.lock().window(step);
    let account = Arc::clone(pass.account);
    let scanner = carried.scanner.take();
    let (scanner, scanned) = spawn_blocking(move || {
        let mut scanner = scanner.unwrap_or_else(|| WindowScanner::new(&account, step));
        scanner.widen(window);
        // Leaves the other half to the interface and to decoding the next answer.
        let threads = available_parallelism().map_or(1, |cores| cores.get().div_ceil(2));
        let blocks_per_thread = blocks.len().div_ceil(threads);
        let scanned = scan_blocks(&mut scanner, &account, &blocks, blocks_per_thread);
        (scanner, scanned)
    })
    .await
    .map_err(|_| MoneroError::Task { what: "the block scan" })?;
    carried.scanner = Some(scanner);
    scanned
}

/// A payment widens the window for every block after it, so what other threads read behind the one
/// that found it is scanned again.
fn scan_blocks(
    scanner: &mut WindowScanner,
    account: &MoneroAccount,
    blocks: &[ScannableBlock],
    blocks_per_thread: usize,
) -> Result<Vec<Scanned>, MoneroError> {
    let mut scanned = Vec::with_capacity(blocks.len());
    loop {
        let left = &blocks[scanned.len()..];
        if left.len() <= blocks_per_thread {
            for block in left {
                scanned.push(scanner.scan(account, block)?);
            }
            return Ok(scanned);
        }
        let shares: Vec<_> = thread::scope(|scope| {
            let mut threads = Vec::new();
            for share in left.chunks(blocks_per_thread) {
                let mut scanner = scanner.clone();
                threads.push(scope.spawn(move || {
                    let found: Result<Vec<_>, _> =
                        share.iter().map(|block| scanner.scan(account, block)).collect();
                    (scanner, found)
                }));
            }
            threads
                .into_iter()
                .map(|thread| thread.join().expect("a scan does not panic"))
                .collect()
        });
        for (share_scanner, found) in shares {
            scanned.extend(found?);
            if share_scanner.window != scanner.window {
                *scanner = share_scanner;
                break;
            }
        }
    }
}

/// `None` when the scan was reset since the walk read `generation`. Applying the batch
/// would mark the cleared range scanned.
fn apply(
    pass: &Pass<'_>,
    scanned: Vec<Scanned>,
    batch_end: u64,
    tip: u64,
    generation: u64,
) -> Option<Vec<TxRecord>> {
    let mut records = Vec::new();
    let mut guard = pass.state.lock();
    if guard.generation() != generation {
        return None;
    }
    for block in scanned {
        records.extend(record_block(pass.watched, &mut guard, block, tip));
    }
    guard.advance_to(batch_end + 1);
    Some(records)
}

/// Shows what the pool holds for the wallet. Reads every transaction it hasn't, since asking for
/// only the interesting ones would tell the node which are the wallet's.
///
/// Returns every one it has read.
async fn read_pool(
    pass: &Pass<'_>,
    carried: &mut Carried,
    tip: u64,
) -> Result<HashSet<[u8; 32]>, MoneroError> {
    let mut known = mem::take(&mut carried.pooled);
    // Until then, a transaction in a block left to read would look like it's in none.
    if pass.state.lock().synced_height() < tip {
        return Ok(HashSet::new());
    }
    let (pooled, mut unread) = pass.node.pool(&known).await?;
    known.retain(|txid| pooled.contains(txid));
    known.extend(unread.iter().map(|&(txid, _)| txid));
    {
        let state = pass.state.lock();
        let mined = state.txids_from(0);
        // The engine has a row for a send of this wallet since it went out.
        unread.retain(|(txid, _)| state.sends().sent_from(txid).is_none() && !mined.contains(txid));
    }
    let scanned = if unread.is_empty() {
        Vec::new()
    } else {
        let block = block_around(unread, height_index(tip.saturating_add(1))?);
        scan(pass, carried, vec![block]).await?
    };
    let seen_at = pass.clock.now_secs().ok();
    let (records, gone) = {
        let mut state = pass.state.lock();
        let mut records = Vec::new();
        for scanned in scanned {
            let pool = Scanned { is_pool: true, ..scanned };
            for mut record in record_block(pass.watched, &mut state, pool, tip) {
                let txid = hash_in(record.txid.value()).expect("the id was written as hex");
                state.note_unmined(txid, record.address_id, tip);
                record.height = None;
                record.confirmations = 0;
                record.timestamp = seen_at;
                records.push(record);
            }
        }
        (records, state.settle_unmined(&pooled))
    };
    for record in records {
        pass.events.emit(WalletEvent::TxDetected(record)).await;
    }
    for (txid, address_id) in gone {
        let retraction = TxRetraction { address_id, txid: TxId::new(CHAIN, hex::encode(txid)) };
        pass.events.emit(WalletEvent::TxRetracted(retraction)).await;
    }
    Ok(known)
}

/// The library scans whole blocks only.
fn block_around(held: Vec<([u8; 32], Transaction<Pruned>)>, height: usize) -> ScannableBlock {
    let header = BlockHeader {
        hardfork_version: MAX_HARDFORK_VERSION,
        hardfork_signal: MAX_HARDFORK_VERSION,
        timestamp: 0,
        previous: [0; 32],
        nonce: 0,
    };
    let prefix = TransactionPrefix {
        additional_timelock: Timelock::None,
        inputs: vec![Input::Gen(height)],
        outputs: Vec::new(),
        extra: Vec::new(),
    };
    let miner = Transaction::V2 { prefix, proofs: None };
    let (txids, transactions) = held.into_iter().unzip();
    ScannableBlock {
        block: Block::new(header, miner, txids).expect("its miner transaction names a height"),
        transactions,
        output_index_for_first_ringct_output: Some(0),
    }
}

fn balance_changes(
    watched: &Watched,
    announced: &BTreeMap<i64, BalanceUpdate>,
    balances: &BTreeMap<Subaddress, MoneroBalance>,
    paid: &BTreeMap<Subaddress, u64>,
) -> Vec<BalanceUpdate> {
    let mut updates = Vec::new();
    for (subaddress, address_id) in watched.iter() {
        let balance = balances.get(&subaddress).copied().unwrap_or_default();
        let paid = Amount::from(paid.get(&subaddress).copied().unwrap_or_default());
        let update = BalanceUpdate::new(address_id, ASSET, balance.total().saturating_sub(paid))
            .holding(HeldReason::Confirming, balance.locked())
            .holding(HeldReason::Sending, balance.reserved().saturating_sub(paid));
        if announced.get(&address_id) != Some(&update) {
            updates.push(update);
        }
    }
    updates
}

/// Each block names the one before it, so only the last has to be hashed.
fn links_of(blocks: &[ScannableBlock]) -> Vec<BlockLink> {
    let named = blocks.iter().skip(1).map(|next| next.block.header.previous);
    let hashes = named.chain(blocks.last().map(|newest| newest.block.hash()));
    let links = blocks.iter().zip(hashes).map(|(block, hash)| BlockLink {
        height: block.block.number() as u64,
        hash,
        previous: block.block.header.previous,
    });
    links.collect()
}

const fn progress_of(restore_height: u64, synced: u64, tip: u64) -> ChainSyncProgress {
    // A node can be a few blocks behind. Any further, and the restore height is wrong.
    let is_restore_reached = restore_height <= tip.saturating_add(720);
    ChainSyncProgress {
        blocks_left: Some(tip.saturating_sub(synced)),
        is_behind: synced < tip,
        ..ChainSyncProgress::at_tip(CHAIN, tip, synced >= tip && is_restore_reached)
    }
}

#[cfg(test)]
mod tests {
    use monero_wallet::ringct::{RctProofs, RctPrunable};

    use super::*;
    use crate::fixtures::{account, recorded_account};
    use crate::test_util::{recorded, recorded_block};

    #[test]
    fn progress_reports_the_blocks_between_the_scan_and_the_tip() {
        let full = progress_of(500, 1_100, 1_100);
        assert_eq!((full.blocks_left, full.tip_height), (Some(0), Some(1_100)));
        assert!(full.is_history_complete && !full.is_behind);

        let partial = progress_of(500, 600, 1_100);
        assert_eq!((partial.blocks_left, partial.tip_height), (Some(500), Some(1_100)));
        assert!(!partial.is_history_complete && partial.is_behind);

        let ahead = progress_of(500, 1_200, 1_100);
        assert_eq!((ahead.blocks_left, ahead.tip_height), (Some(0), Some(1_100)));
        assert!(ahead.is_history_complete && !ahead.is_behind, "the node is behind");

        let reached = |restore_height| progress_of(restore_height, restore_height, 1_100);
        assert!(reached(1_100 + 720).is_history_complete);
        assert!(!reached(1_101 + 720).is_history_complete);
    }

    #[test]
    fn the_scanner_refuses_exactly_the_hardforks_past_the_ceiling() {
        let account = account();
        let scan_at = |version: u8| {
            let mut block = block_around(Vec::new(), 1);
            block.block.header.hardfork_version = version;
            scan_blocks(
                &mut WindowScanner::new(&account, Lookahead::new(1, 1)),
                &account,
                &[block],
                1,
            )
        };
        assert!(
            scan_at(MAX_HARDFORK_VERSION).is_ok(),
            "the newest hardfork this build reads scans"
        );

        let next = MAX_HARDFORK_VERSION + 1;
        assert!(
            matches!(scan_at(next), Err(MoneroError::ProtocolTooNew { version, height: 1 }) if version == next),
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

        let account = recorded_account();
        let scanned = scan_blocks(
            &mut WindowScanner::new(&account, Lookahead::new(1, 1)),
            &account,
            &[block],
            1,
        )
        .expect("the block scans");
        let amounts: Vec<u64> = scanned[0].outputs.iter().map(OwnedOutput::amount).collect();
        assert!(recorded.output_amount > 1, "the RingCT data holds more");
        assert_eq!(amounts, [1, 1]);
    }
}
