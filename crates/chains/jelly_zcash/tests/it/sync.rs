use std::collections::BTreeSet;
use std::mem::take;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, ChainSyncProgress, Clock as _, Deadline,
    EndpointAttempt, FailureKind, ScriptKind, TxDirection, TxId, TxOutcome, WalletEvent,
    WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, WatchedAddressBuilder, balances, endpoint,
        records,
    },
};
use jelly_keypair::Secp256k1Key;
use jelly_net::NetError;
use jelly_zcash::{ENTRY, Route, ZcashAdapter, ZcashError, ZcashNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use zcash_transparent::bundle::OutPoint;

use super::common::{
    CHAIN, HEIGHT, Node, OWNER, RECIPIENT, consolidation, document, key, pay_to_owner_pubkey,
    request, transaction, watched,
};

fn seed_rewards(node: &Node, count: u64) {
    let mut state = node.state.lock();
    for value_zat in 10_000..10_000 + count {
        let reward = transaction(OutPoint::NULL, OWNER, value_zat);
        let txid = reward.txid().to_string();
        state.transactions.insert(txid.clone(), document(&reward, Some(HEIGHT - 100)));
        state.history.push(txid);
    }
}

/// Matches `PooledNode`'s pause before each read.
const READ_PACE: Duration = Duration::from_secs(2);

/// Matches the engine's budget for one pass.
const PASS_BUDGET: Duration = Duration::from_secs(120);

#[derive(Debug)]
struct PacedNode {
    node: Arc<Node>,
}

#[async_trait]
impl ZcashNode for PacedNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        sleep(READ_PACE).await;
        self.node.clock.advance(READ_PACE);
        self.node.get(route).await
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.node.broadcast(raw_hex).await
    }
}

fn adapter_through(node: &Node, reads: impl ZcashNode + 'static) -> ZcashAdapter {
    ZcashAdapter::new(
        Arc::new(reads),
        Arc::<MemoryCursorStore>::clone(&node.cursors),
        Arc::<FakeClock>::clone(&node.clock),
    )
}

fn paced(node: &Arc<Node>) -> ZcashAdapter {
    adapter_through(node, PacedNode { node: Arc::clone(node) })
}

async fn timed_pass(
    node: &Node,
    adapter: &ZcashAdapter,
    sink: &FakeEventSink,
) -> Result<ChainSyncProgress, ChainError> {
    adapter.sync(node.clock.deadline_in(PASS_BUDGET), sink).await
}

#[tokio::test]
async fn balances_history_confirmations_and_restart_are_consistent() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    let events = sink.drain();
    assert!(events.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(balance) if balance.balance.base_units() == 1_000_000)));
    assert!(events.iter().any(|event| matches!(event, WalletEvent::TxDetected(record) if record.direction == TxDirection::Incoming && record.amount.base_units() == 1_000_000 && record.fee.is_none() && record.confirmations == 6)));
    drop(adapter);
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_eq!(node.cursors.advance_count(), 2);
}

#[tokio::test]
async fn pagination_is_complete_and_reorgs_clear_inclusions() {
    let node = Node::new();
    let reward = transaction(OutPoint::NULL, OWNER, 50_000);
    let txid = reward.txid().to_string();
    {
        let mut state = node.state.lock();
        state.transactions.insert(txid.clone(), document(&reward, Some(HEIGHT)));
        state.history.push(txid.clone());
        state.page_size = 1;
    }
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(node.state.lock().history_pages.contains(&2));
    sink.drain();
    {
        let mut state = node.state.lock();
        state.hash = "cd".repeat(32);
        state.history.retain(|id| id != &txid);
        let funding_id = node.funding.txid().to_string();
        state.transactions.insert(funding_id, document(&node.funding, None));
        state.balance = String::from("0");
        state.unconfirmed_balance = String::from("1000000");
    }
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    let events = sink.drain();
    assert!(events.contains(&WalletEvent::TxDropped(TxId::new(ChainId::Zcash, &txid))));
    assert!(events.iter().any(|event| matches!(event, WalletEvent::TxDetected(record) if record.txid.value() == node.funding.txid().to_string() && record.height.is_none() && record.outcome == TxOutcome::Success)));
}

#[tokio::test(start_paused = true)]
async fn large_histories_resume_after_a_partial_pass_and_restart() {
    let node = Node::new();
    node.state.lock().has_history_txs = false;
    seed_rewards(&node, 80);
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    assert!(!timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    assert_eq!(node.cursors.advance_count(), 1);
    drop(adapter);
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    assert!(timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    assert_eq!(node.cursors.advance_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_partial_pass_after_a_reorg_reports_no_unvisited_history_as_dropped() {
    let node = Node::new();
    node.state.lock().has_history_txs = false;
    seed_rewards(&node, 80);
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    assert!(!timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    assert!(timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    sink.drain();
    node.state.lock().hash = "cd".repeat(32);
    assert!(!timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    let events = sink.drain();
    assert!(
        !events.iter().any(|event| matches!(event, WalletEvent::TxDropped(_))),
        "expected no dropped inclusion for a transaction the pass never revisited, got {events:?}"
    );
}

#[tokio::test]
async fn a_pay_to_pubkey_payment_in_the_address_history_syncs() {
    let node = Node::new();
    let parent = transaction(OutPoint::NULL, RECIPIENT, 20_000);
    let gift = pay_to_owner_pubkey(OutPoint::new(*parent.txid().as_ref(), 0), 10_000);
    let txid = gift.txid().to_string();
    {
        let mut state = node.state.lock();
        state.transactions.insert(parent.txid().to_string(), document(&parent, Some(1)));
        state.transactions.insert(txid.clone(), document(&gift, Some(HEIGHT)));
        state.history.insert(0, txid);
        state.balance = String::from("1010000");
    }
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    let progress = adapter.sync(Deadline::NEVER, &sink).await;
    assert!(
        progress.is_ok(),
        "expected a sync pass to succeed when Blockbook lists a pay-to-pubkey payment to the \
         address's key in its history, got {progress:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_transaction_with_more_inputs_than_one_pass_can_fetch_is_finished_by_later_passes() {
    let node = Node::new();
    node.state.lock().has_history_txs = false;
    let mut inputs = Vec::new();
    {
        let mut state = node.state.lock();
        for index in 0..300 {
            let value_zat = u64::from(index) + 10_000;
            let parent = transaction(OutPoint::new([1; 32], index), OWNER, value_zat);
            inputs.push(OutPoint::new(*parent.txid().as_ref(), 0));
            state
                .transactions
                .insert(parent.txid().to_string(), document(&parent, Some(HEIGHT - 20)));
        }
        let merged = consolidation(inputs, OWNER, 100_000);
        let txid = merged.txid().to_string();
        state.transactions.insert(txid.clone(), document(&merged, Some(HEIGHT - 10)));
        state.history.insert(0, txid);
    }
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    let mut outcomes = Vec::new();
    for _ in 0..10 {
        let outcome =
            timed_pass(&node, &adapter, &sink).await.map(|progress| progress.is_history_complete);
        let is_complete = matches!(outcome, Ok(true));
        outcomes.push(outcome);
        if is_complete {
            break;
        }
    }
    assert!(
        matches!(outcomes.last(), Some(Ok(true))),
        "expected repeated 120 second passes to finish the history of an address holding one \
         300 input transaction, but none did: {outcomes:?}"
    );
}

#[tokio::test]
async fn truncated_or_forged_history_never_advances_the_cursor() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    node.state.lock().missing_history_count = 1;
    adapter.sync(Deadline::NEVER, &sink).await.unwrap_err();
    assert_eq!(node.cursors.advance_count(), 0);
    assert!(sink.is_empty());
    node.state.lock().missing_history_count = 0;
    let txid = node.funding.txid().to_string();
    node.state.lock().transactions.get_mut(&txid).unwrap()["hex"] = json!("00");
    adapter.sync(Deadline::NEVER, &sink).await.unwrap_err();
    assert_eq!(node.cursors.advance_count(), 0);
}

#[tokio::test]
async fn pages_of_whole_transactions_finish_a_long_history_without_reading_each_one() {
    let node = Node::new();
    seed_rewards(&node, 402);
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    assert_eq!(sink.records().len(), 403);
    assert_eq!(node.state.lock().single_reads, 0);
}

#[tokio::test]
async fn a_page_and_single_reads_give_the_same_records() {
    let mut seen = Vec::new();
    for has_history_txs in [true, false] {
        let node = Node::new();
        node.state.lock().has_history_txs = has_history_txs;
        let adapter = node.adapter().await;
        let sink = FakeEventSink::new();
        assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
        seen.push(sink.drain());
    }
    assert_eq!(seen[0], seen[1]);
}

#[tokio::test]
async fn bug_an_output_of_zero_to_the_address_does_not_stop_its_sync() {
    let node = Node::new();
    let empty = transaction(OutPoint::NULL, OWNER, 0);
    let txid = empty.txid().to_string();
    {
        let mut state = node.state.lock();
        state.transactions.insert(txid.clone(), document(&empty, Some(HEIGHT)));
        state.history.insert(0, txid);
    }
    let adapter = node.adapter().await;
    let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    // Consensus allows an output of zero zatoshis, and Blockbook lists it under its address.
    assert!(
        progress.as_ref().is_ok_and(|progress| progress.is_history_complete),
        "expected a mined transaction paying the address nothing to leave its history syncing, \
         got {progress:?}"
    );
}

#[tokio::test]
async fn bug_an_incoming_payment_that_expires_unmined_is_reported_as_never_landing() {
    let node = Node::new();
    let txid = node.funding.txid().to_string();
    node.state.lock().transactions.insert(txid.clone(), document(&node.funding, None));
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(sink.records().iter().any(|record| record.txid.value() == txid));
    {
        let mut state = node.state.lock();
        state.height += 180;
        state.history.clear();
        state.balance = String::from("0");
    }
    assert!(adapter.sync(Deadline::NEVER, &sink).await.unwrap().is_history_complete);
    let outcome = sink.records().last().map(|record| record.outcome);
    // ZIP 203: a transaction can't be mined after its expiry height, here sixty blocks back.
    assert!(
        matches!(outcome, Some(TxOutcome::Failed | TxOutcome::Replaced)),
        "expected a payment that expired in the mempool to be reported as ended, because an \
         unknown outcome leaves it pending in Activity for good, got {outcome:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn bug_repeated_passes_keep_reading_every_address_of_a_wallet_with_twenty() {
    let node = Node::new();
    let mut addresses = vec![watched()];
    for seed in 1..20u8 {
        let key = Secp256k1Key::from_secret_bytes(&[seed; 32]).unwrap().key_material();
        let address = ENTRY.address(&key, Some(ScriptKind::P2pkh)).unwrap();
        addresses.push(WatchedAddressBuilder::new(i64::from(seed) + 1, CHAIN, &address).build());
        node.state.lock().address_history.insert(address, Vec::new());
    }
    let adapter = paced(&node);
    adapter.set_watch_set(&addresses).await.unwrap();
    let sink = FakeEventSink::new();
    let mut outcomes = vec![timed_pass(&node, &adapter, &sink).await];
    sink.drain();
    for _ in 0..5 {
        outcomes.push(timed_pass(&node, &adapter, &sink).await);
    }
    let read: BTreeSet<i64> =
        balances(&sink.drain()).into_iter().map(|(address_id, ..)| address_id).collect();
    let unread: Vec<i64> =
        addresses.iter().map(|entry| entry.id).filter(|id| !read.contains(id)).collect();
    assert!(
        unread.is_empty(),
        "expected five more passes to refresh every balance, but those of addresses {unread:?} \
         were never read again: {outcomes:?}"
    );
}

fn crowd_address(id: u8) -> WatchedAddress {
    let key = Secp256k1Key::from_secret_bytes(&[id; 32]).expect("a small scalar").key_material();
    let address = ENTRY.address(&key, Some(ScriptKind::P2pkh)).expect("the key has an address");
    WatchedAddressBuilder::new(id.into(), CHAIN, &address).build()
}

/// Watches the owner last of `count` addresses, with a payment of its own in flight.
async fn paying_crowd(node: &Arc<Node>, adapter: &ZcashAdapter, count: u8) -> TxId {
    let signed = {
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.expect("the payment builds");
        let signed = adapter.sign_tx(&unsigned, &[key()]).expect("the payment signs");
        adapter.broadcast(&signed).await.expect("the endpoint takes it");
        signed
    };
    let mut addresses: Vec<WatchedAddress> = (2..=count).map(crowd_address).collect();
    for entry in &addresses {
        let address = entry.address.value().to_owned();
        node.state.lock().address_history.insert(address, Vec::new());
    }
    addresses.push(watched());
    adapter.set_watch_set(&addresses).await.expect("the addresses are watchable");
    signed.txid
}

#[tokio::test(start_paused = true)]
async fn bug_a_wallet_with_many_addresses_still_reads_its_histories_and_settles_its_payment() {
    for count in [40, 65, 130] {
        let node = Node::new();
        let adapter = paced(&node);
        let txid = paying_crowd(&node, &adapter, count).await;
        // Long past the expiry of the payment, which no block holds.
        node.state.lock().height += 500;
        let sink = FakeEventSink::new();
        let first = timed_pass(&node, &adapter, &sink).await.unwrap();
        assert!(!first.is_history_complete, "{count}: one pass can't reach every address");
        let events = sink.drain();
        let ended = records(&events).into_iter().find(|record| record.txid == txid);
        let outcome = ended.map(|record| record.outcome);
        assert_eq!(outcome, Some(TxOutcome::Failed), "{count}: the first pass follows it up");
        adapter.quote_fee(&request()).await.expect("its coins are free");

        let mut shown: BTreeSet<i64> =
            balances(&events).into_iter().map(|(address_id, ..)| address_id).collect();
        let mut passes = 1;
        while !timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete {
            passes += 1;
            assert!(passes < 20, "{count}: twenty passes leave a history unread");
        }
        shown.extend(balances(&sink.drain()).into_iter().map(|(address_id, ..)| address_id));
        assert_eq!(shown.len(), usize::from(count), "every balance shows");

        // From here on a pass only finds what is new, but can't reach every address.
        let mut complete_count = 0;
        for _ in 0..10 {
            node.state.lock().height += 2;
            let progress = timed_pass(&node, &adapter, &sink).await.unwrap();
            if progress.is_history_complete {
                complete_count += 1;
                assert!(progress.synced_height < progress.tip_height, "{count}: {progress:?}");
            }
        }
        assert!(complete_count >= 8, "{count}: complete after {complete_count} of 10 passes");
    }
}

#[tokio::test(start_paused = true)]
async fn a_payment_settles_in_a_pass_that_barely_holds_its_reads() {
    for (count, reads) in [(1, 6), (3, 8)] {
        let node = Node::new();
        let adapter = paced(&node);
        let txid = paying_crowd(&node, &adapter, count).await;
        node.state.lock().height += 500;
        let sink = FakeEventSink::new();
        let deadline = node.clock.deadline_in(READ_PACE * reads);
        adapter.sync(deadline, &sink).await.unwrap();
        let ended = sink.records().into_iter().find(|record| record.txid == txid);
        let outcome = ended.map(|record| record.outcome);
        assert_eq!(outcome, Some(TxOutcome::Failed), "{count} addresses, {reads} reads");
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_pass_of_a_few_reads_still_gets_to_every_history() {
    for reads in [4, 5, 6, 9, 14] {
        let node = Node::new();
        let adapter = paced(&node);
        let addresses: Vec<WatchedAddress> = (2..=11).map(crowd_address).collect();
        for entry in &addresses {
            receive_at(&node, entry);
        }
        adapter.set_watch_set(&addresses).await.unwrap();
        let sink = FakeEventSink::new();
        for _ in 0..60 {
            let deadline = node.clock.deadline_in(READ_PACE * reads);
            adapter.sync(deadline, &sink).await.unwrap();
        }
        let events = sink.drain();
        let shown: BTreeSet<i64> =
            balances(&events).into_iter().map(|(address_id, ..)| address_id).collect();
        let listed: BTreeSet<i64> =
            records(&events).into_iter().map(|record| record.address_id).collect();
        assert_eq!((shown.len(), listed.len()), (10, 10), "passes of {reads} reads");
    }
}

/// Mined below the tip, so the history has a page to read.
fn receive_at(node: &Node, entry: &WatchedAddress) {
    let address = entry.address.value().to_owned();
    let point = OutPoint::new(*node.funding.txid().as_ref(), 0);
    let paid = transaction(point, &address, 10_000);
    let txid = paid.txid().to_string();
    let mut state = node.state.lock();
    state.transactions.insert(txid.clone(), document(&paid, Some(HEIGHT - 20)));
    state.address_history.insert(address, vec![txid]);
}

#[tokio::test(start_paused = true)]
async fn bug_a_wallet_that_grew_by_sixty_addresses_still_reads_its_histories() {
    let node = Node::new();
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    assert!(timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    let mut addresses = vec![watched()];
    addresses.extend((2..=61).map(crowd_address));
    for entry in &addresses[1..] {
        let address = entry.address.value().to_owned();
        node.state.lock().address_history.insert(address, Vec::new());
    }
    adapter.set_watch_set(&addresses).await.unwrap();
    let mut passes = 1;
    while !timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete {
        passes += 1;
        assert!(passes < 12, "twelve passes leave a history unread");
    }
}

/// Paced like [`PacedNode`], but for one address, whose reads take most of a minute and can go
/// without an answer.
#[derive(Debug)]
struct UnevenNode {
    node: Arc<Node>,
    slow: String,
    is_silent: bool,
    slow_reads: Arc<AtomicUsize>,
}

#[async_trait]
impl ZcashNode for UnevenNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let is_slow = matches!(route, Route::History { address, .. } | Route::HistoryTxs { address, .. }
            if address == self.slow);
        self.slow_reads.fetch_add(usize::from(is_slow), Ordering::Relaxed);
        // In steps, so a read that is cut off still moves the clock.
        for _ in 0..if is_slow { 45 } else { READ_PACE.as_secs() } {
            sleep(Duration::from_secs(1)).await;
            self.node.clock.advance(Duration::from_secs(1));
        }
        if is_slow && self.is_silent {
            return Err(NetError::NoneReady { chain: CHAIN, operation: "Zcash read" }.into());
        }
        self.node.get(route).await
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.node.broadcast(raw_hex).await
    }
}

#[tokio::test(start_paused = true)]
async fn bug_one_slow_or_silent_address_starves_no_other() {
    const COUNT: u8 = 12;
    let other = crowd_address(6).address.value().to_owned();
    for slow in [OWNER, &other] {
        for is_silent in [false, true] {
            let node = Node::new();
            let slow_reads = Arc::new(AtomicUsize::new(0));
            let uneven = UnevenNode {
                node: Arc::clone(&node),
                slow: slow.to_owned(),
                is_silent,
                slow_reads: Arc::clone(&slow_reads),
            };
            let adapter = adapter_through(&node, uneven);
            let txid = paying_crowd(&node, &adapter, COUNT).await;
            for id in 2..=COUNT {
                receive_at(&node, &crowd_address(id));
            }
            node.state.lock().height += 500;
            let sink = FakeEventSink::new();
            let mut read_count = 0;
            for _ in 0..12 {
                slow_reads.store(0, Ordering::Relaxed);
                let _ = timed_pass(&node, &adapter, &sink).await;
                read_count = slow_reads.load(Ordering::Relaxed);
            }
            assert!(!is_silent || read_count <= 1, "{slow} is asked twice in a pass");
            let events = sink.drain();
            let is_settled = records(&events)
                .iter()
                .any(|record| record.txid == txid && record.outcome == TxOutcome::Failed);
            assert!(is_settled || slow == OWNER, "the payment beside {slow}, silent: {is_silent}");
            let shown: BTreeSet<i64> =
                balances(&events).into_iter().map(|(address_id, ..)| address_id).collect();
            let listed: BTreeSet<i64> =
                records(&events).into_iter().map(|record| record.address_id).collect();
            for id in 2..=COUNT {
                let address = crowd_address(id).address.value().to_owned();
                let is_read = shown.contains(&id.into()) && listed.contains(&id.into());
                assert!(is_read || address == slow, "{address} beside {slow}, silent: {is_silent}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bug_an_address_with_more_history_pages_than_one_pass_reads_still_shows_its_balance() {
    let node = Node::new();
    seed_rewards(&node, 80);
    node.state.lock().page_size = 1;
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    let mut outcomes = Vec::new();
    for _ in 0..5 {
        outcomes.push(timed_pass(&node, &adapter, &sink).await);
    }
    assert!(!balances(&sink.drain()).is_empty(), "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .any(|outcome| outcome.as_ref().is_ok_and(|progress| progress.is_history_complete)),
        "expected five passes, time enough for 300 reads, to get through 81 pages, but each one \
         started over: {outcomes:?}"
    );
}

#[derive(Debug)]
struct TiringNode {
    node: Arc<Node>,
}

#[async_trait]
impl ZcashNode for TiringNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        if matches!(route, Route::HistoryTxs { page: 2.., .. } | Route::Tx(_)) {
            return Err(NetError::NoneReady { chain: CHAIN, operation: "Zcash read" }.into());
        }
        self.node.get(route).await
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.node.broadcast(raw_hex).await
    }
}

#[tokio::test]
async fn bug_a_pass_a_failed_read_cuts_short_keeps_the_pages_it_read() {
    let node = Node::new();
    seed_rewards(&node, 60);
    let adapter = adapter_through(&node, TiringNode { node: Arc::clone(&node) });
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    let progress = adapter.sync(Deadline::NEVER, &sink).await;
    assert_eq!(
        sink.records().len(),
        50,
        "expected the fifty transactions of the page that was read to be kept when the next read \
         fails, so the next pass goes on from there: {progress:?}"
    );
}

/// Every server answers, and refuses one address.
#[derive(Debug)]
struct RefusingNode {
    node: Arc<Node>,
    refused: String,
    order: Mutex<Vec<String>>,
}

#[async_trait]
impl ZcashNode for RefusingNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let label = match route {
            Route::History { address, .. } if address == self.refused => {
                let attempts = vec![EndpointAttempt::new(endpoint(), FailureKind::Protocol, "")];
                let operation = "Zcash read";
                let refused =
                    NetError::AllFailed { chain: CHAIN, operation, attempts, has_sent: true };
                return Err(refused.into());
            }
            Route::History { address, .. } => format!("balance of {address}"),
            Route::HistoryTxs { address, .. } => format!("history of {address}"),
            Route::Status
            | Route::BlockHash(_)
            | Route::Block(_)
            | Route::Tx(_)
            | Route::Unspent(_) => return self.node.get(route).await,
        };
        self.order.lock().push(label);
        self.node.get(route).await
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.node.broadcast(raw_hex).await
    }
}

#[tokio::test]
async fn bug_every_balance_is_read_before_a_history_and_beside_an_address_no_server_reads() {
    let node = Node::new();
    let mut addresses = Vec::new();
    for id in 2..=3u8 {
        let key = Secp256k1Key::from_secret_bytes(&[id; 32]).unwrap().key_material();
        let address = ENTRY.address(&key, Some(ScriptKind::P2pkh)).unwrap();
        node.state.lock().address_history.insert(address.clone(), Vec::new());
        addresses.push(WatchedAddressBuilder::new(id.into(), CHAIN, &address).build());
    }
    let [refused, last] = addresses.try_into().unwrap();
    let through = Arc::new(RefusingNode {
        node: Arc::clone(&node),
        refused: refused.address.value().to_owned(),
        order: Mutex::default(),
    });
    let adapter = ZcashAdapter::new(
        Arc::<RefusingNode>::clone(&through),
        Arc::<MemoryCursorStore>::clone(&node.cursors),
        Arc::<FakeClock>::clone(&node.clock),
    );
    adapter.set_watch_set(&[watched(), refused, last.clone()]).await.unwrap();
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.expect_err("one address is unread");
    let events = sink.drain();
    let shown: Vec<i64> = balances(&events).into_iter().map(|(id, ..)| id).collect();
    assert_eq!(shown, [1, 3]);
    let owner = watched().address.value().to_owned();
    let expected = [
        format!("balance of {owner}"),
        format!("balance of {}", last.address.value()),
        format!("history of {owner}"),
    ];
    assert_eq!(through.order.lock()[..3], expected, "a balance is not read again for its history");
}

/// Holds a pass inside its first read of whole transactions.
#[derive(Debug)]
struct ParkedNode {
    node: Arc<Node>,
    parked: Notify,
    release: Notify,
}

#[async_trait]
impl ZcashNode for ParkedNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        if matches!(route, Route::HistoryTxs { .. }) {
            self.parked.notify_one();
            self.release.notified().await;
        }
        self.node.get(route).await
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.node.broadcast(raw_hex).await
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_quote_answers_while_a_pass_is_running() {
    let node = Node::new();
    let parked = Arc::new(ParkedNode {
        node: Arc::clone(&node),
        parked: Notify::new(),
        release: Notify::new(),
    });
    let adapter = ZcashAdapter::new(
        Arc::<ParkedNode>::clone(&parked),
        Arc::<MemoryCursorStore>::clone(&node.cursors),
        Arc::<FakeClock>::clone(&node.clock),
    );
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    let quoting = async {
        parked.parked.notified().await;
        let quote = timeout(Duration::from_secs(1), adapter.quote_fee(&request())).await;
        parked.release.notify_one();
        quote
    };
    let (pass, quote) = tokio::join!(adapter.sync(Deadline::NEVER, &sink), quoting);
    assert!(pass.unwrap().is_history_complete);
    quote.expect("the quote waits for the pass").unwrap();
}

#[tokio::test]
async fn bug_a_payment_mined_after_the_pass_read_its_tip_does_not_fail_the_pass() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.has_history_txs = false;
        let txid = node.funding.txid().to_string();
        state.transactions.insert(txid, document(&node.funding, Some(HEIGHT + 1)));
    }
    let adapter = node.adapter().await;
    let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    assert!(
        progress.is_ok(),
        "expected a payment mined one block after the pass read its tip to leave the pass \
         working when it is read on its own, as it does on a page, got {progress:?}"
    );
}

#[tokio::test]
async fn bug_an_address_whose_history_cannot_be_read_does_not_hide_the_next_ones_balance() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        let txid = node.funding.txid().to_string();
        state.transactions.get_mut(&txid).unwrap()["hex"] = json!("00");
        state.address_history.insert(RECIPIENT.to_owned(), Vec::new());
    }
    let adapter = node.adapter().await;
    let second = WatchedAddressBuilder::new(2, CHAIN, RECIPIENT).build();
    adapter.set_watch_set(&[watched(), second]).await.unwrap();
    let sink = FakeEventSink::new();
    let mut outcomes = Vec::new();
    for _ in 0..2 {
        outcomes.push(adapter.sync(Deadline::NEVER, &sink).await);
    }
    let reported: BTreeSet<i64> =
        balances(&sink.drain()).into_iter().map(|(address_id, ..)| address_id).collect();
    assert_eq!(
        reported,
        BTreeSet::from([1, 2]),
        "expected both addresses to report a balance while a transaction of the first one can't \
         be decoded: {outcomes:?}"
    );
}

#[tokio::test]
async fn an_endpoint_behind_the_last_tip_changes_nothing() {
    for (blocks_behind, block_age_secs) in [(1, 0), (8, 600), (2_000, 150_000)] {
        let node = Node::new();
        let adapter = node.adapter().await;
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        sink.drain();
        {
            let mut state = node.state.lock();
            state.height -= blocks_behind;
            state.block_age_secs = block_age_secs;
            state.history.clear();
            state.balance = String::from("0");
        }
        adapter.sync(Deadline::NEVER, &sink).await.unwrap_err();
        assert!(sink.is_empty(), "{blocks_behind}: {:?}", sink.drain());
    }
}

#[tokio::test]
async fn a_tip_the_chain_never_reached_does_not_stop_later_passes() {
    for false_lead_blocks in [5_000, 99, 8] {
        let node = Node::new();
        node.state.lock().height += false_lead_blocks;
        let adapter = node.adapter().await;
        let sink = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        sink.drain();
        node.state.lock().height -= false_lead_blocks;
        let progress = adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        assert_eq!(progress.synced_height, Some(u64::from(HEIGHT)));
        assert_eq!(sink.records().len(), 1);
    }
}

#[tokio::test]
async fn a_mined_payment_an_endpoint_leaves_out_stays_mined() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    sink.drain();
    let history = {
        let mut state = node.state.lock();
        state.height += 60;
        take(&mut state.history)
    };
    for _ in 0..2 {
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    }
    let events = sink.drain();
    let is_about_a_tx = |event: &WalletEvent| {
        matches!(
            event,
            WalletEvent::TxDetected(_) | WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_)
        )
    };
    assert!(!events.iter().any(is_about_a_tx), "{events:?}");
    node.state.lock().history = history;
    adapter.sync(Deadline::NEVER, &sink).await.unwrap();
    assert!(matches!(sink.records().as_slice(), [record] if record.confirmations == 66));
}

#[tokio::test]
async fn a_settled_payment_is_reported_once_a_session() {
    let node = Node::new();
    node.state.lock().height += 200;
    let adapter = node.adapter().await;
    let sink = FakeEventSink::new();
    let mut reported = Vec::new();
    for _ in 0..3 {
        adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        reported.push(sink.records().len());
        node.state.lock().height += 1;
    }
    assert_eq!(reported, [1, 0, 0]);

    let restarted = node.adapter().await;
    restarted.sync(Deadline::NEVER, &sink).await.unwrap();
    assert_eq!(sink.records().len(), 1, "a new session can't tell what became of the rows");
}

#[tokio::test]
async fn a_payment_taken_back_under_one_address_is_reported_again_under_the_other() {
    let other = WatchedAddressBuilder::new(2, CHAIN, RECIPIENT).build();
    for addresses in [[watched(), other.clone()], [other, watched()]] {
        let node = Node::new();
        let txid = node.funding.txid().to_string();
        {
            let mut state = node.state.lock();
            state.height += 200;
            state.address_history.insert(RECIPIENT.to_owned(), vec![txid.clone()]);
        }
        let adapter = node.adapter().await;
        adapter.set_watch_set(&addresses).await.unwrap();
        let sink = FakeEventSink::new();
        for _ in 0..2 {
            adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        }
        sink.drain();
        {
            let mut state = node.state.lock();
            state.hash = "cd".repeat(32);
            state.history.clear();
        }
        for _ in 0..2 {
            adapter.sync(Deadline::NEVER, &sink).await.unwrap();
        }
        let mut events = sink.drain().into_iter();
        let dropped = WalletEvent::TxDropped(TxId::new(CHAIN, &txid));
        assert!(events.any(|event| event == dropped));
        assert!(
            events.any(|event| matches!(event, WalletEvent::TxDetected(record)
                if record.address_id == 2 && record.height == Some(u64::from(HEIGHT - 5)))),
            "the other address still lists it"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_payment_a_reorg_undid_is_dropped_once_a_later_pass_reads_it_all() {
    let node = Node::new();
    let orphan = transaction(OutPoint::NULL, OWNER, 50_000);
    let txid = orphan.txid().to_string();
    {
        let mut state = node.state.lock();
        state.has_history_txs = false;
        state.transactions.insert(txid.clone(), document(&orphan, Some(HEIGHT)));
        state.history.insert(0, txid.clone());
    }
    seed_rewards(&node, 80);
    let adapter = paced(&node);
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let sink = FakeEventSink::new();
    while !timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete {}
    {
        let mut state = node.state.lock();
        state.hash = "cd".repeat(32);
        state.history.remove(0);
    }
    assert!(!timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    sink.drain();
    assert!(timed_pass(&node, &adapter, &sink).await.unwrap().is_history_complete);
    let last = sink.detected().into_iter().rfind(|record| record.txid.value() == txid);
    assert_eq!(
        last.map(|record| (record.outcome, record.height)),
        Some((TxOutcome::Unknown, None))
    );
}
