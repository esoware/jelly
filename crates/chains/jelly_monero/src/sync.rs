use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, TxId, TxRecord,
    WalletEvent, duration_millis,
};
use jelly_net::NetError;
use monero_address::SubaddressIndex;
use monero_interface::ScannableBlock;
use monero_wallet::{ScanError, Scanner};
use parking_lot::Mutex;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::timeout;

use crate::account::MoneroAccount;
use crate::balance::MoneroBalance;
use crate::config::MoneroConfig;
use crate::cursor::Blobs;
use crate::error::MoneroError;
use crate::node::{Answered, MoneroNode, NodeChoice};
use crate::params::{ASSET, BLOCKS_A_DAY, CHAIN, TRUSTED_REORG_BLOCKS};
use crate::pending::follow_up;
use crate::record::{Scanned, late_payment_records, record_block, spends_in};
use crate::state::{BlockLink, BlockRef, DoubtedOutput, OwnedOutput, ScanState, timelock_now_secs};
use crate::subaddress::Subaddress;
use crate::watched::Watched;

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
    announced: BTreeMap<i64, Amount>,
    request_blocks: u64,
    /// The branches a second node denied, by the endpoint that served each.
    denied: BTreeMap<String, BlockRef>,
}

impl Carried {
    pub(crate) const fn new(config: &MoneroConfig) -> Self {
        Self {
            announced: BTreeMap::new(),
            request_blocks: config.batch_blocks,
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

    fn note_answer(&mut self, config: &MoneroConfig, took_millis: u64) {
        if took_millis <= duration_millis(QUICK_FETCH) {
            self.request_blocks = (self.request_blocks * 2).min(config.batch_blocks);
        }
    }

    /// A batch too heavy for the time limit fails like any other request.
    fn note_failure(&mut self, error: &MoneroError) {
        if !error.is_unsent() {
            self.request_blocks = (self.request_blocks / 2).max(1);
        }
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
    let committed =
        pass.blobs.restore_scan(pass.account.public_spend(), restore_height, lookahead).await?;
    let has_acknowledged = {
        let mut state = pass.state.lock();
        if state.generation() == generation {
            if state.next_height() != committed.next_height()
                || !state.recent_blocks().eq(committed.recent_blocks())
            {
                carried.announced.clear();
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
    recheck_indexes(pass).await;
    pass.state.lock().release_orphaned_spends();
    follow_up(pass, has_acknowledged).await?;

    let (synced, balances) = {
        let guard = pass.state.lock();
        let now_secs = timelock_now_secs(pass.clock.as_ref());
        (guard.synced_height(), guard.balances(guard.tip_height(), now_secs))
    };
    for update in balance_changes(pass.watched, &carried.announced, &balances) {
        pass.events.emit(WalletEvent::BalanceChanged(update)).await;
        carried.announced.insert(update.address_id, update.balance);
    }
    pass.blobs.write_scan(pass.state).await?;
    Ok(progress_of(restore_height, synced, tip))
}

/// Rewinds at most once, since two nodes on different branches would undo each other's
/// blocks for as long as they take turns.
async fn scan_to_tip(pass: &Pass<'_>, carried: &mut Carried, tip: u64) -> Result<(), MoneroError> {
    let Some(endpoint) = scan_forward(pass, carried, tip).await? else { return Ok(()) };
    let fork = locate_fork(pass, carried, &endpoint, tip).await?;
    let (should_rescan, removed) = {
        let state = pass.state.lock();
        let should_rescan = !state.has_block_below(fork);
        // The rescan reports again what the new chain holds, but reads nothing under the
        // birthday.
        let floor = if should_rescan { fork.min(state.restore_height()) } else { fork };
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
    match scan_forward(pass, carried, tip).await? {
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

/// `Some` is the endpoint of a node on another branch, and nothing from the batch that
/// disagreed was applied.
async fn scan_forward(
    pass: &Pass<'_>,
    carried: &mut Carried,
    tip: u64,
) -> Result<Option<String>, MoneroError> {
    let (restore, next, lookahead, generation) = {
        let guard = pass.state.lock();
        (guard.restore_height(), guard.next_height(), guard.lookahead(), guard.generation())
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

    let account = Arc::clone(pass.account);
    let mut scanner = spawn_blocking(move || scanner_for(&account, lookahead))
        .await
        .map_err(|_| MoneroError::ScanTask)?;
    let mut reported = next;
    let checkpoint_every_millis = duration_millis(pass.config.checkpoint_interval);
    let mut last_checkpoint_millis = pass.clock.elapsed_millis();
    let mut fetching = JoinSet::new();
    spawn_fetch(pass, &mut fetching, start, budget_end, carried.request_blocks);

    while let Some(joined) = fetching.join_next().await {
        let Fetched { answer, took_millis } = joined.map_err(|_| MoneroError::ScanTask)?;
        let Answered { value: mut blocks, endpoint } = match answer {
            Ok(answered) => {
                carried.note_answer(pass.config, took_millis);
                answered
            }
            Err(error) => {
                carried.note_failure(&error);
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
            return Ok(Some(endpoint));
        }
        // The tip block of a node that is behind is already in the state, and noting it again
        // would forget the blocks remembered above it.
        blocks.drain(..links.partition_point(|link| link.height < next));

        let account = Arc::clone(pass.account);
        let scanned = spawn_blocking(move || scan_blocks(scanner, &account, blocks))
            .await
            .map_err(|_| MoneroError::ScanTask)?;
        let (returned, scanned) = scanned?;
        scanner = returned;

        let Some(events) = apply(pass, scanned, batch_end, tip, generation) else {
            tracing::info!(
                target: TARGET,
                "the monero scan was reset during a pass; it starts again on the next one"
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
    Ok(None)
}

struct Fetched {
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
        Fetched { answer, took_millis: clock.elapsed_millis() - started_millis }
    });
}

/// Asks another node too, in case the ring node contradicts itself.
async fn recheck_indexes(pass: &Pass<'_>) {
    let doubted = pass.state.lock().doubted();
    for (output, ring_endpoint) in doubted {
        let mut has_answer = false;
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
    let (restore_height, tip, lookahead) = {
        let state = pass.state.lock();
        (state.restore_height(), state.tip_height(), state.lookahead())
    };
    let from = (output.height - output.height % request_blocks).max(restore_height);
    let to = (from + request_blocks - 1).min(tip);
    let Answered { value: blocks, .. } = pass.node.blocks(choice, from..=to).await?;
    let account = Arc::clone(pass.account);
    let scanned = spawn_blocking(move || {
        scan_blocks(scanner_for(&account, lookahead), &account, blocks).map(|(_, scanned)| scanned)
    })
    .await
    .map_err(|_| MoneroError::ScanTask)??;
    let block = scanned.into_iter().find(|scanned| scanned.block.height == output.height);
    Ok(block.map(|block| pass.state.lock().correct_indexes(output, block.outputs)))
}

/// Each subaddress costs a point multiplication, so callers run this on a blocking
/// thread.
///
/// The scanner sees only subaddresses registered before a block, so the window is
/// wallet-wide instead of following the watch set.
fn scanner_for(account: &MoneroAccount, lookahead: (u32, u32)) -> Scanner {
    let mut scanner = Scanner::new(account.view_pair().clone());
    let (major, minor) = lookahead;
    for account_index in 0..major {
        for address_index in 0..minor {
            if let Some(index) = SubaddressIndex::new(account_index, address_index) {
                scanner.register_subaddress(index);
            }
        }
    }
    scanner
}

fn scan_blocks(
    mut scanner: Scanner,
    account: &MoneroAccount,
    blocks: Vec<ScannableBlock>,
) -> Result<(Scanner, Vec<Scanned>), MoneroError> {
    let mut scanned = Vec::with_capacity(blocks.len());
    for block in blocks {
        let height = block.block.number() as u64;
        let hash = block.block.hash();
        let timestamp_secs = block.block.header.timestamp;
        let spends = spends_in(&block);
        let found = match scanner.scan(block) {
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
        scanned.push(Scanned { block: BlockRef { height, hash }, timestamp_secs, outputs, spends });
    }
    Ok((scanner, scanned))
}

/// `None` when the scan was reset since the walk read `generation`. Applying the batch
/// would mark the cleared range scanned.
fn apply(
    pass: &Pass<'_>,
    scanned: Vec<Scanned>,
    batch_end: u64,
    tip: u64,
    generation: u64,
) -> Option<Vec<WalletEvent>> {
    let mut records: Vec<TxRecord> = Vec::new();
    let mut guard = pass.state.lock();
    if guard.generation() != generation {
        return None;
    }
    for block in scanned {
        records.extend(record_block(pass.watched, &mut guard, block, tip));
    }
    guard.advance_to(batch_end + 1);
    drop(guard);
    Some(records.into_iter().map(WalletEvent::TxDetected).collect())
}

fn balance_changes(
    watched: &Watched,
    announced: &BTreeMap<i64, Amount>,
    balances: &BTreeMap<Subaddress, MoneroBalance>,
) -> Vec<BalanceUpdate> {
    let mut updates = Vec::new();
    for (subaddress, address_id) in watched.iter() {
        let balance = balances.get(&subaddress).map_or(Amount::ZERO, |balance| balance.spendable());
        if announced.get(&address_id) == Some(&balance) {
            continue;
        }
        updates.push(BalanceUpdate { address_id, asset: ASSET, balance });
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
fn progress_of(restore_height: u64, synced: u64, tip: u64) -> ChainSyncProgress {
    let is_restore_reached = restore_height <= tip.saturating_add(BLOCKS_A_DAY);
    ChainSyncProgress {
        chain: CHAIN,
        synced_height: Some(synced.min(tip)),
        tip_height: Some(tip),
        is_history_complete: synced >= tip && is_restore_reached,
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

    #[test]
    fn progress_reports_the_synced_height_no_higher_than_the_tip() {
        let full = progress_of(500, 1_100, 1_100);
        assert_eq!(full.synced_height, Some(1_100));
        assert_eq!(full.tip_height, Some(1_100));
        assert!(full.is_history_complete);

        let partial = progress_of(500, 600, 1_100);
        assert_eq!(partial.synced_height, Some(600));
        assert_eq!(partial.tip_height, Some(1_100));
        assert!(!partial.is_history_complete);

        let ahead = progress_of(500, 1_200, 1_100);
        assert_eq!(ahead.synced_height, Some(1_100), "a node that's behind caps the claim");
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

    #[test]
    fn the_scanner_refuses_exactly_the_hardforks_past_the_ceiling() {
        let account = account();
        let newest = scan_blocks(
            scanner_for(&account, (1, 1)),
            &account,
            vec![block_at_hardfork(MAX_HARDFORK_VERSION)],
        );
        assert!(newest.is_ok(), "the newest hardfork this build reads scans");

        let next = MAX_HARDFORK_VERSION + 1;
        let refused =
            scan_blocks(scanner_for(&account, (1, 1)), &account, vec![block_at_hardfork(next)]);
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

        let account = recorded_account();
        let (_, scanned) = scan_blocks(scanner_for(&account, (1, 1)), &account, vec![block])
            .expect("the block scans");
        let amounts: Vec<u64> = scanned[0].outputs.iter().map(OwnedOutput::amount).collect();
        assert!(recorded.output_amount > 1, "the RingCT data holds more");
        assert_eq!(amounts, [1, 1]);
    }
}
