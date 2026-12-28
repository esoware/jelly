use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use jelly_core::{TxId, TxRetraction, WalletEvent};
use jelly_net::NetError;
use monero_interface::ScannableBlock;
use monero_wallet::block::{Block, BlockHeader};
use monero_wallet::transaction::{Input, Pruned, Timelock, Transaction, TransactionPrefix};
use tokio::task::spawn_blocking;

use crate::account::MoneroAccount;
use crate::error::MoneroError;
use crate::node::{Answered, NodeChoice, height_index};
use crate::params::{CHAIN, MAX_ASKED_TRANSACTIONS, MAX_HARDFORK_VERSION};
use crate::record::{Scanned, record_unmined};
use crate::state::BlockRef;
use crate::sync::{Carried, Pass, scan_block};
use crate::window::WindowScanner;

const TARGET: &str = "jelly::monero::pool";

/// The next pass goes on with the rest of a flood.
const MAX_REQUESTS: usize = 10;

/// A transaction of the wallet's that no block holds yet.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Unmined {
    /// The tip when a pool last held it.
    pub seen_at_height: u64,
    /// The rows it was reported to.
    pub address_ids: BTreeSet<i64>,
    /// The key images of the wallet's coins it spends.
    pub spends: BTreeSet<[u8; 32]>,
    /// What it pays, in piconero by the key image of each coin.
    pub pays: BTreeMap<[u8; 32], u64>,
}

/// Reads every transaction it hasn't yet. Asking for only the interesting ones would tell the
/// node which are the wallet's.
///
/// `read` holds the ones it has.
pub(crate) async fn read_pool(
    pass: &Pass<'_>,
    carried: &mut Carried,
    read: &mut HashSet<[u8; 32]>,
    tip: u64,
) -> Result<(), MoneroError> {
    // Until then, a transaction in a block left to read would look like it's in none.
    if pass.state.lock().synced_height() < tip {
        return Ok(());
    }
    let Answered { value, endpoint } = pass.node.pool_txids().await?;
    let pooled: BTreeSet<[u8; 32]> = value.into_iter().collect();
    let mut gone = give_up_displaced(pass, &endpoint).await;
    gone.extend(pass.state.lock().settle_unmined(&pooled));
    for (txid, address_id) in gone {
        let retraction = TxRetraction { address_id, txid: TxId::new(CHAIN, hex::encode(txid)) };
        pass.events.emit(WalletEvent::TxRetracted(retraction)).await;
    }
    read.retain(|txid| pooled.contains(txid));
    let unread: Vec<[u8; 32]> = pooled.into_iter().filter(|txid| !read.contains(txid)).collect();
    for txids in unread.chunks(MAX_ASKED_TRANSACTIONS).take(MAX_REQUESTS) {
        if pass.deadline.is_expired(pass.clock.as_ref()) {
            return Ok(());
        }
        let held = pass.node.pool_transactions(&endpoint, txids).await?;
        read.extend(held.iter().map(|&(txid, _)| txid));
        let scanned = scan_unmined(pass, carried, held, tip).await?;
        let mut records = Vec::new();
        {
            let mut state = pass.state.lock();
            for (txid, scanned) in scanned {
                records.extend(record_unmined(pass.watched, &mut state, txid, &scanned));
            }
        }
        for record in records {
            pass.events.emit(WalletEvent::TxDetected(record)).await;
        }
    }
    Ok(())
}

/// Frees the coins of transactions that can't be mined again, and returns their rows.
///
/// One node can make up the block that rules a transaction out, or be stuck on a branch with it, so
/// a second one has to have that block too.
async fn give_up_displaced(pass: &Pass<'_>, endpoint: &str) -> Vec<([u8; 32], i64)> {
    let displaced = pass.state.lock().displaced_unmined();
    let mut gone = Vec::new();
    for (txid, block) in displaced {
        if has_block(pass, NodeChoice::Only(endpoint), block).await
            && has_block(pass, NodeChoice::AnyBut(endpoint), block).await
        {
            let address_ids = pass.state.lock().give_up_unmined(&txid);
            gone.extend(address_ids.into_iter().map(|address_id| (txid, address_id)));
        }
    }
    gone
}

async fn has_block(pass: &Pass<'_>, choice: NodeChoice<'_>, block: BlockRef) -> bool {
    match pass.node.block_hashes(choice, block.height..=block.height).await {
        Ok(hashes) => hashes == [block.hash],
        // A user may run just one node.
        Err(MoneroError::Net(NetError::NoEndpoints { .. })) => true,
        Err(error) => {
            tracing::debug!(
                target: TARGET,
                %error,
                "no node could confirm the block that rules a monero transaction out"
            );
            false
        }
    }
}

/// Leaves out what doesn't scan.
pub(crate) async fn scan_unmined(
    pass: &Pass<'_>,
    carried: &mut Carried,
    held: Vec<([u8; 32], Transaction<Pruned>)>,
    tip: u64,
) -> Result<Vec<([u8; 32], Scanned)>, MoneroError> {
    let height = height_index(tip.saturating_add(1))?;
    let window = pass.state.lock().window(pass.config.lookahead());
    let scanner = carried.take_scanner(pass.account, window).await?;
    let account = Arc::clone(pass.account);
    let (scanner, scanned) = spawn_blocking(move || scan_each(scanner, &account, held, height))
        .await
        .map_err(|_| MoneroError::ScanTask)?;
    carried.scanner = Some(scanner);
    Ok(scanned)
}

fn scan_each(
    mut scanner: WindowScanner,
    account: &MoneroAccount,
    held: Vec<([u8; 32], Transaction<Pruned>)>,
    height: usize,
) -> (WindowScanner, Vec<([u8; 32], Scanned)>) {
    let mut scanned = Vec::with_capacity(held.len());
    for (txid, transaction) in held {
        match scan_block(&mut scanner, account, &block_around(txid, transaction, height)) {
            Ok(found) => scanned.push((txid, found)),
            Err(error) => tracing::debug!(
                target: TARGET,
                %error,
                "a monero transaction outside of a block does not scan"
            ),
        }
    }
    (scanner, scanned)
}

/// The library scans whole blocks only. One each, so a transaction that doesn't scan hides no
/// other.
pub(crate) fn block_around(
    txid: [u8; 32],
    transaction: Transaction<Pruned>,
    height: usize,
) -> ScannableBlock {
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
    ScannableBlock {
        block: Block::new(header, miner, vec![txid]).expect("its miner transaction names a height"),
        transactions: vec![transaction],
        output_index_for_first_ringct_output: Some(0),
    }
}
