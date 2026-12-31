use std::fs;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{ChainId, ChainSyncProgress, Clock as _, CoreError, ErrorCode, TxId, WalletEvent};
use jelly_engine::{EngineConfig, StaleChain, TxQuery, test_util};
use tokio::sync::broadcast;
use tokio::time::{pause, sleep, timeout};

use crate::common::{
    self, Harness, add_synced_address, drain, harness, harness_with, next_detected, run_pass,
};

const CHAIN: ChainId = ChainId::Bitcoin;
const TIP: u64 = 100;

/// The new address has had its first pass, so only a test's own kick starts the next one.
async fn watching(harness: &Harness) -> (i64, i64) {
    harness.builder.install(&[CHAIN]);
    let created = harness.seed_wallet("syncing").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    let added = add_synced_address(harness, CHAIN).await;
    let state = harness.builder.state(CHAIN);
    state.tip.store(TIP, Ordering::SeqCst);
    state.emit_for(added.id);
    (created.wallet.id, added.id)
}

/// The pass announces confirmations only if the pump wrote the row before it looked, so
/// whatever it announced is dropped.
async fn record_first_row(harness: &Harness) -> broadcast::Receiver<Arc<WalletEvent>> {
    let mut events = harness.engine.subscribe();
    run_pass(harness, CHAIN).await;
    next_detected(&mut events).await;
    drain(&mut events);
    events
}

#[tokio::test]
async fn a_pass_persists_what_the_adapter_reports() {
    let harness = harness().await;
    let (_, address_id) = watching(&harness).await;
    let mut events = harness.engine.subscribe();

    let before = test_util::sync_passes(&harness.engine, CHAIN);
    assert_eq!(harness.engine.sync_now(Some(CHAIN)).await.unwrap(), vec![CHAIN]);
    next_detected(&mut events).await;
    test_util::wait_for_pass(&harness.engine, CHAIN, before).await;

    let balances = harness.engine.list_balances().await.unwrap();
    assert_eq!(balances.len(), 1);
    assert_eq!(balances[0].address_id, address_id);

    let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].confirmations, 1);

    assert_eq!(test_util::last_sync_failure(&harness.engine, CHAIN), None);
    assert_eq!(test_util::tip_height(&harness.engine, CHAIN), Some(TIP));
}

#[tokio::test]
async fn the_watch_set_hands_the_adapter_the_stored_address() {
    let harness = harness().await;
    let (_, address_id) = watching(&harness).await;
    let mut events = harness.engine.subscribe();
    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    next_detected(&mut events).await;

    let state = harness.builder.state(CHAIN);
    let watched = state.last_watch_set.lock().clone();
    assert_eq!(watched.len(), 1);
    assert_eq!(watched[0].id, address_id);
    let stored = harness.engine.list_addresses(Some(CHAIN)).await.unwrap();
    let stored = stored.iter().find(|row| row.id == address_id).expect("the address is listed");
    assert_eq!(
        watched[0].address.value(),
        stored.address,
        "an adapter is handed the stored address and nothing derived"
    );
}

#[tokio::test]
async fn every_pass_hands_over_the_public_key_of_each_ed25519_address() {
    const TON: ChainId = ChainId::Ton;
    let harness = harness().await;
    harness.builder.install(&[TON]);
    harness.seed_wallet("syncing").await;
    test_util::wait_for_pass(&harness.engine, TON, 0).await;
    let state = harness.builder.state(TON);
    let handed = || {
        let watched = state.last_watch_set.lock();
        watched.iter().map(|watched| watched.pubkey.expect("TON signs with ed25519")).collect()
    };

    add_synced_address(&harness, TON).await;
    let first: Vec<[u8; 32]> = handed();
    assert_eq!(first.len(), 1);
    run_pass(&harness, TON).await;
    assert_eq!(handed(), first);

    add_synced_address(&harness, TON).await;
    let both = handed();
    assert_eq!((both.len(), both[0]), (2, first[0]));
    assert_ne!(both[1], both[0]);
}

/// Every pass hands over its watch set first, so a second pass would show as a second
/// watch set.
#[tokio::test]
async fn concurrent_kicks_never_stack_a_second_pass() {
    let harness = harness().await;
    watching(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_sync.store(true, Ordering::SeqCst);
    let handed = state.watch_set_count();
    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    state.watch_sets_reach(handed + 1).await;
    pause();

    let (first, second) =
        tokio::join!(harness.engine.sync_now(Some(CHAIN)), harness.engine.sync_now(Some(CHAIN)));
    first.unwrap();
    second.unwrap();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(state.watch_set_count(), handed + 1, "a kick started a pass of its own");
}

/// The pump saves a cursor at the end of its flush window, and a kicked pass starts as soon
/// as the one before it returns.
#[tokio::test]
async fn a_pass_reads_the_cursor_the_pass_before_it_saved() {
    let harness = harness().await;
    let (_, address_id) = watching(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.count_passes_in_cursor(address_id);

    for _ in 0..3 {
        run_pass(&harness, CHAIN).await;
    }
    let counts = state.counts_read();
    let expected: Vec<usize> = (0..counts.len()).collect();
    assert!(counts.len() >= 3, "{counts:?}");
    assert_eq!(counts, expected, "a pass judged against a cursor the pass before it replaced");
}

#[tokio::test]
async fn a_pass_that_moves_the_tip_reannounces_confirmation_depths() {
    let harness = harness().await;
    watching(&harness).await;
    let mut events = record_first_row(&harness).await;

    // Stop new rows, so the announcement can't depend on whether the pump wrote one before
    // the pass read the store.
    let state = harness.builder.state(CHAIN);
    state.stop_emitting();
    state.tip.store(TIP + 1, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;

    let announced = confirmed_in(drain(&mut events));
    assert_eq!(announced.len(), 1, "the deeper count is announced once, unprompted");

    let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
    assert_eq!(page.rows.first().map(|row| row.confirmations), Some(2));

    run_pass(&harness, CHAIN).await;
    let has_repeat =
        drain(&mut events).into_iter().any(|event| matches!(event, WalletEvent::TxConfirmed(_)));
    assert!(!has_repeat, "an unmoved tip is not news");
}

#[tokio::test]
async fn a_tip_that_jumps_past_settled_announces_what_was_unsettled() {
    let harness = harness().await;
    watching(&harness).await;
    let mut events = record_first_row(&harness).await;

    let state = harness.builder.state(CHAIN);
    state.stop_emitting();
    state.tip.store(TIP + 50, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;

    assert_eq!(confirmed_in(drain(&mut events)).len(), 1);
}

#[tokio::test]
async fn history_read_before_the_adapters_are_built_counts_from_the_stored_height() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    record_first_row(&harness).await;

    let state = harness.builder.state(CHAIN);
    state.stop_emitting();
    state.tip.store(TIP + 99, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;

    harness.engine.lock_wallet().await;
    harness.builder.hold_next_build();
    let engine = harness.engine.clone();
    let unlocking = tokio::spawn(async move {
        engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await
    });
    harness.builder.build_started().await;

    let page = harness.engine.list_txs(TxQuery::default()).await;
    harness.builder.release();
    unlocking.await.unwrap().unwrap();
    assert_eq!(page.unwrap().rows.first().map(|row| row.confirmations), Some(100));
}

fn confirmed_in(events: Vec<WalletEvent>) -> Vec<TxId> {
    events
        .into_iter()
        .filter_map(|event| match event {
            WalletEvent::TxConfirmed(txid) => Some(txid),
            WalletEvent::BalanceChanged(_)
            | WalletEvent::TxUpdated(_)
            | WalletEvent::TxDetected(_)
            | WalletEvent::TxDropped(_)
            | WalletEvent::TxRetracted(_)
            | WalletEvent::SyncProgress(_) => None,
        })
        .collect()
}

#[tokio::test]
async fn a_failed_pass_records_its_failure() {
    let harness = harness().await;
    watching(&harness).await;
    harness.builder.state(CHAIN).should_fail_sync.store(true, Ordering::SeqCst);

    run_pass(&harness, CHAIN).await;

    let failure = test_util::last_sync_failure(&harness.engine, CHAIN).expect("the pass failed");
    assert!(failure.contains("refused"), "{failure}");
}

#[tokio::test]
async fn a_watch_set_failure_fails_the_pass_until_one_succeeds() {
    let harness = harness().await;
    watching(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.should_fail_watch_set.store(true, Ordering::SeqCst);

    for _ in 0..2 {
        run_pass(&harness, CHAIN).await;
        let failure =
            test_util::last_sync_failure(&harness.engine, CHAIN).expect("watch preparation failed");
        assert!(failure.contains("watch set"), "{failure}");
    }
    assert_eq!(state.sync_count(), 1, "only the pass of the new address");

    state.should_fail_watch_set.store(false, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    assert_eq!(test_util::last_sync_failure(&harness.engine, CHAIN), None);
}

#[tokio::test]
async fn an_adapter_that_never_returns_is_abandoned() {
    let budget = EngineConfig {
        pass_budget: Duration::from_millis(20),
        pass_grace: Duration::from_millis(20),
        ..test_util::config()
    };
    let harness = harness_with(budget).await;
    watching(&harness).await;
    harness.builder.state(CHAIN).should_hang_sync.store(true, Ordering::SeqCst);

    run_pass(&harness, CHAIN).await;

    let failure = test_util::last_sync_failure(&harness.engine, CHAIN).expect("the pass failed");
    assert!(failure.contains("a pass inside its budget"), "{failure}");
}

#[tokio::test]
async fn locking_does_not_wait_for_a_pass_in_flight() {
    let harness = harness().await;
    watching(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_sync.store(true, Ordering::SeqCst);

    let handed = state.watch_set_count();
    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    // The adapter takes the watch set just before it hangs.
    state.watch_sets_reach(handed + 1).await;

    harness.engine.lock_wallet().await;
    assert!(!harness.engine.lock_state_now().is_unlocked());
}

#[tokio::test]
async fn a_chain_with_no_addresses_is_already_synced() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("empty").await;

    run_pass(&harness, CHAIN).await;

    assert_eq!(test_util::last_sync_failure(&harness.engine, CHAIN), None);
    assert_eq!(harness.builder.state(CHAIN).sync_count(), 0, "the adapter was not asked");
}

#[tokio::test]
async fn a_chain_without_an_address_waits_until_one_is_added() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("empty").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    pause();
    sleep(Duration::from_hours(1)).await;
    assert_eq!(test_util::sync_passes(&harness.engine, CHAIN), passes);

    harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let state = harness.builder.state(CHAIN);
    timeout(Duration::from_secs(1), state.watch_sets_reach(1)).await.expect("no timer is due");
}

/// The pump publishes an in-flight report only after writing it to the board.
async fn through_partway(events: &mut broadcast::Receiver<Arc<WalletEvent>>) -> Vec<WalletEvent> {
    let mut received = Vec::new();
    loop {
        let event = Arc::unwrap_or_clone(events.recv().await.expect("an event"));
        let is_partway = matches!(
            event,
            WalletEvent::SyncProgress(progress) if !progress.is_history_complete
        );
        received.push(event);
        if is_partway {
            return received;
        }
    }
}

#[tokio::test]
async fn a_tip_first_reported_in_flight_is_still_announced() {
    let harness = harness().await;
    watching(&harness).await;
    let mut events = record_first_row(&harness).await;

    let state = harness.builder.state(CHAIN);
    state.stop_emitting();
    state.tip.store(TIP + 1, Ordering::SeqCst);
    let partway = ChainSyncProgress::at_tip(CHAIN, TIP + 1, false);
    test_util::event_sink(&harness.engine).emit(WalletEvent::SyncProgress(partway)).await;
    let mut received = through_partway(&mut events).await;

    run_pass(&harness, CHAIN).await;

    received.extend(drain(&mut events));
    let announced = confirmed_in(received);
    assert_eq!(announced.len(), 1, "the block this pass found was never announced");
}

#[tokio::test]
async fn the_synced_height_survives_a_lock() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    record_first_row(&harness).await;

    // Locking clears the status board, and with no pass finishing only the store can refill it.
    harness.engine.lock_wallet().await;
    harness.builder.state(CHAIN).should_hang_sync.store(true, Ordering::SeqCst);
    harness.engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await.unwrap();

    assert_eq!(test_util::tip_height(&harness.engine, CHAIN), Some(TIP));
}

#[tokio::test]
async fn a_tip_that_waits_for_its_write_survives_a_lock() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    record_first_row(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.tip.store(TIP + 1, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;

    harness.engine.lock_wallet().await;
    state.should_hang_sync.store(true, Ordering::SeqCst);
    harness.engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await.unwrap();

    assert_eq!(test_util::tip_height(&harness.engine, CHAIN), Some(TIP + 1));
}

#[tokio::test]
async fn a_pass_that_finds_only_a_new_block_writes_at_most_once_a_minute() {
    let harness = harness().await;
    watching(&harness).await;
    record_first_row(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.stop_emitting();
    let log = harness.scratch.path().join("jelly.sqlite-wal");
    let log_bytes = || fs::metadata(&log).unwrap().len();
    let find_block = async |tip: u64| {
        state.tip.store(tip, Ordering::SeqCst);
        run_pass(&harness, CHAIN).await;
        assert_eq!(test_util::tip_height(&harness.engine, CHAIN), Some(tip));
        log_bytes()
    };

    let written = log_bytes();
    for tip in TIP + 1..TIP + 4 {
        assert_eq!(find_block(tip).await, written, "a commit at {tip}");
    }
    harness.clock.advance(Duration::from_secs(60));
    assert!(find_block(TIP + 4).await > written);
}

#[tokio::test]
async fn a_chain_is_loading_until_a_pass_reads_all_its_history() {
    let harness = harness().await;
    watching(&harness).await;
    let loading = harness.engine.loading_chains();
    let is_loading_after_a_pass = async |is_behind: bool| {
        harness.builder.state(CHAIN).is_behind.store(is_behind, Ordering::SeqCst);
        run_pass(&harness, CHAIN).await;
        loading.borrow().contains_key(&CHAIN)
    };

    assert!(is_loading_after_a_pass(true).await);
    assert!(!is_loading_after_a_pass(false).await);

    assert!(is_loading_after_a_pass(true).await);
    harness.engine.lock_wallet().await;
    assert!(loading.borrow().is_empty(), "a locked wallet loads nothing");
}

#[tokio::test]
async fn bug_a_chain_whose_last_address_was_deleted_waits_out_its_poll_interval() {
    let harness = harness().await;
    let (_, address_id) = watching(&harness).await;
    harness.engine.delete_address(address_id).await.unwrap();
    harness.builder.state(CHAIN).has_unread_history.store(true, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;

    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    sleep(Duration::from_millis(500)).await;
    let ran = test_util::sync_passes(&harness.engine, CHAIN) - passes;
    assert!(ran <= 1, "a chain with nothing to sync must wait, but ran {ran} passes in 500 ms");
}

#[tokio::test]
async fn bug_a_chain_still_reading_its_history_is_loading_again_once_the_wallet_reopens() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    let state = harness.builder.state(CHAIN);
    state.is_behind.store(true, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    let loading = harness.engine.loading_chains();
    assert!(loading.borrow().contains_key(&CHAIN), "the pass left history unread");

    harness.engine.lock_wallet().await;
    state.should_hang_sync.store(true, Ordering::SeqCst);
    let handed = state.watch_set_count();
    harness.engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await.unwrap();
    state.watch_sets_reach(handed + 1).await;
    assert!(
        loading.borrow().contains_key(&CHAIN),
        "no pass has read all of the history yet, so the chain must count as loading"
    );
}

#[tokio::test]
async fn a_replaced_loop_leaves_what_its_successor_stored_about_the_history() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    // Its new tip still waits for its write when the loop ends.
    run_pass(&harness, CHAIN).await;
    let state = harness.builder.state(CHAIN);
    state.is_behind.store(true, Ordering::SeqCst);
    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    harness.engine.read_history_again(CHAIN).await.unwrap();
    test_util::wait_for_pass(&harness.engine, CHAIN, passes).await;

    harness.engine.lock_wallet().await;
    state.should_hang_sync.store(true, Ordering::SeqCst);
    let handed = state.watch_set_count();
    harness.engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await.unwrap();
    state.watch_sets_reach(handed + 1).await;
    assert!(harness.engine.loading_chains().borrow().contains_key(&CHAIN));
}

#[tokio::test]
async fn bug_progress_left_over_from_a_locked_wallet_hides_no_first_sync_of_the_next_one() {
    let config = EngineConfig { event_flush: Duration::from_secs(30), ..test_util::config() };
    let harness = harness_with(config).await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("first").await;
    let partway = ChainSyncProgress::at_tip(CHAIN, TIP, false);
    test_util::event_sink(&harness.engine).emit(WalletEvent::SyncProgress(partway)).await;
    harness.engine.lock_wallet().await;
    test_util::settled(&harness.engine).await;

    harness.builder.state(CHAIN).should_fail_sync.store(true, Ordering::SeqCst);
    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    harness.seed_wallet("second").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, passes).await;
    add_synced_address(&harness, CHAIN).await;
    assert!(
        harness.engine.loading_chains().borrow().contains_key(&CHAIN),
        "the second wallet never finished a pass, so the chain must count as loading"
    );
}

#[tokio::test]
async fn a_chain_that_keeps_failing_is_reported_until_it_recovers() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    let state = harness.builder.state(CHAIN);
    let stale = harness.engine.stale_chains();
    let is_stale = || !stale.borrow().is_empty();
    let keep_failing = async || {
        state.should_fail_sync.store(true, Ordering::SeqCst);
        run_pass(&harness, CHAIN).await;
        assert!(!is_stale(), "one failed pass shows nothing");
        run_pass(&harness, CHAIN).await;
        assert!(is_stale());
    };

    run_pass(&harness, CHAIN).await;
    let synced_at = harness.clock.now_secs().unwrap();
    keep_failing().await;
    let reported = stale.borrow().clone();
    assert_eq!(
        reported,
        [StaleChain { chain: CHAIN, code: ErrorCode::Rpc, last_synced_unix_secs: Some(synced_at) }]
    );
    harness.clock.advance(Duration::from_secs(60));
    run_pass(&harness, CHAIN).await;
    assert_eq!(*stale.borrow(), reported, "it still names the last good pass");
    state.should_fail_sync.store(false, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    assert!(!is_stale(), "a finished pass clears it");

    keep_failing().await;
    harness.engine.set_chain_enabled(CHAIN, false).await.unwrap();
    assert!(!is_stale(), "a chain that is off isn't out of date");
    state.should_fail_sync.store(false, Ordering::SeqCst);
    harness.engine.set_chain_enabled(CHAIN, true).await.unwrap();
    run_pass(&harness, CHAIN).await;

    keep_failing().await;
    harness.engine.lock_wallet().await;
    assert!(!is_stale(), "a locked wallet shows no chain");
    harness.engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await.unwrap();
    assert!(!is_stale());
}

/// No timer brings a pass forward for a day.
async fn poll_daily(harness: &Harness, chain: ChainId) {
    let passes = test_util::sync_passes(&harness.engine, chain);
    harness.engine.set_poll_interval(chain, Some(86_400)).await.expect("the interval is stored");
    test_util::wait_for_pass(&harness.engine, chain, passes).await;
}

#[tokio::test]
async fn only_a_chain_that_failed_tries_again_once_the_network_returns() {
    const OTHER: ChainId = ChainId::Litecoin;
    let harness = harness().await;
    harness.builder.install(&[CHAIN, OTHER]);
    harness.seed_wallet("syncing").await;
    for chain in [CHAIN, OTHER] {
        test_util::wait_for_pass(&harness.engine, chain, 0).await;
        add_synced_address(&harness, chain).await;
        poll_daily(&harness, chain).await;
    }
    harness.builder.state(CHAIN).should_fail_sync.store(true, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    let passes = |chain| test_util::sync_passes(&harness.engine, chain);
    let (failed, synced) = (passes(CHAIN), passes(OTHER));

    harness.engine.network_returned();
    pause();
    sleep(Duration::from_hours(1)).await;
    assert_eq!(passes(CHAIN), failed + 1);
    assert_eq!(passes(OTHER), synced, "a chain that is up to date was asked again");
}

#[tokio::test]
async fn a_network_that_returns_during_a_failing_pass_brings_one_more() {
    let harness = harness().await;
    watching(&harness).await;
    poll_daily(&harness, CHAIN).await;
    let state = harness.builder.state(CHAIN);
    // The pass fails once its budget runs out.
    state.should_hang_sync.store(true, Ordering::SeqCst);
    let handed = state.watch_set_count();
    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    state.watch_sets_reach(handed + 1).await;

    harness.engine.network_returned();
    pause();
    sleep(Duration::from_hours(1)).await;
    assert_eq!(state.watch_set_count(), handed + 2);
}

#[tokio::test]
async fn a_return_to_the_window_runs_a_pass_without_hurrying_it() {
    let harness = harness().await;
    watching(&harness).await;
    poll_daily(&harness, CHAIN).await;
    let state = harness.builder.state(CHAIN);
    let hurries = || state.hurries.load(Ordering::SeqCst);
    let hurries_before = hurries();
    let passes = test_util::sync_passes(&harness.engine, CHAIN);

    harness.engine.wake_chains().await.unwrap();
    test_util::wait_for_pass(&harness.engine, CHAIN, passes).await;
    assert_eq!(hurries(), hurries_before);

    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    assert_eq!(hurries(), hurries_before + 1, "the user asked for a sync");
}

#[tokio::test]
async fn a_locked_wallet_wakes_no_chain() {
    let harness = harness().await;
    watching(&harness).await;
    harness.engine.lock_wallet().await;

    let refused = harness.engine.wake_chains().await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
}

#[tokio::test]
async fn bug_a_chain_that_keeps_losing_rows_is_reported_until_they_are_stored() {
    let config = EngineConfig {
        write_attempts: NonZeroU32::MIN,
        event_flush: Duration::from_millis(10),
        ..test_util::config()
    };
    let harness = harness_with(config).await;
    watching(&harness).await;
    run_pass(&harness, CHAIN).await;
    let stale = harness.engine.stale_chains();
    let codes = || stale.borrow().iter().map(|row| row.code).collect::<Vec<_>>();

    harness.clock.set_broken(true);
    run_pass(&harness, CHAIN).await;
    run_pass(&harness, CHAIN).await;
    assert_eq!(codes(), [ErrorCode::Storage], "the adapter answers, but nothing is stored");
    harness.clock.set_broken(false);
    run_pass(&harness, CHAIN).await;
    assert!(codes().is_empty());
}

#[tokio::test]
async fn bug_a_chain_whose_pass_panicked_syncs_again() {
    const OTHER: ChainId = ChainId::Litecoin;
    let harness = harness().await;
    harness.builder.install(&[CHAIN, OTHER]);
    harness.seed_wallet("syncing").await;
    for chain in [CHAIN, OTHER] {
        test_util::wait_for_pass(&harness.engine, chain, 0).await;
        add_synced_address(&harness, chain).await;
    }
    let other = harness.builder.weak(OTHER);
    harness.builder.state(CHAIN).should_panic_next_sync.store(true, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    let failure = test_util::last_sync_failure(&harness.engine, CHAIN);
    assert_eq!(failure.as_deref(), Some("a sync pass panicked"));
    for chain in [CHAIN, OTHER] {
        run_pass(&harness, chain).await;
        assert_eq!(test_util::last_sync_failure(&harness.engine, chain), None);
    }
    assert!(other.upgrade().is_some(), "the other chain keeps its adapter");
}

#[tokio::test]
async fn bug_a_new_address_and_a_subaddress_paid_elsewhere_are_synced_at_once() {
    const MONERO: ChainId = ChainId::Monero;
    let harness = harness().await;
    harness.builder.install(&[MONERO]);
    harness.seed_wallet("syncing").await;
    test_util::wait_for_pass(&harness.engine, MONERO, 0).await;
    let state = harness.builder.state(MONERO);
    state.unlisted.lock().push((0, 0..=3));
    harness.engine.add_address(MONERO, None, None).await.unwrap();
    // The first pass lists the others, and the second one watches them.
    state.watch_sets_reach(2).await;
    assert_eq!(state.last_watch_set.lock().len(), 4);
}

#[tokio::test]
async fn a_failing_chain_keeps_its_last_balances_and_history() {
    let harness = harness().await;
    let (wallet_id, _) = watching(&harness).await;
    record_first_row(&harness).await;
    test_util::settled(&harness.engine).await;
    let state = harness.builder.state(CHAIN);
    let shown = async || {
        let engine = &harness.engine;
        (
            engine.list_balances().await.unwrap(),
            engine.list_balance_totals().await.unwrap(),
            engine.list_txs(TxQuery::default()).await.unwrap().rows,
        )
    };
    let before = shown().await;
    assert_eq!((before.0.len(), before.1.len(), before.2.len()), (1, 1, 1));

    state.should_fail_sync.store(true, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    assert_eq!(shown().await, before);
    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(wallet_id, common::secret(common::PASSWORD), None).await.unwrap();
    run_pass(&harness, CHAIN).await;
    assert_eq!(shown().await, before);

    state.should_fail_sync.store(false, Ordering::SeqCst);
    run_pass(&harness, CHAIN).await;
    test_util::settled(&harness.engine).await;
    let after = shown().await;
    assert_ne!(after.0, before.0, "the next good pass reports a new balance");
    assert_ne!(after.1, before.1);
    assert_eq!(after.2.len(), 2);
}

#[tokio::test]
async fn bug_a_payment_keeps_its_confirmations_after_an_unlock_while_history_still_loads() {
    for is_behind in [false, true] {
        let harness = harness().await;
        let (wallet_id, _) = watching(&harness).await;
        record_first_row(&harness).await;
        let state = harness.builder.state(CHAIN);
        state.stop_emitting();
        state.is_behind.store(is_behind, Ordering::SeqCst);
        state.tip.store(TIP + 499, Ordering::SeqCst);
        run_pass(&harness, CHAIN).await;

        // Locking clears the status board, and with no pass finishing only the store can refill it.
        harness.engine.lock_wallet().await;
        state.should_hang_sync.store(true, Ordering::SeqCst);
        let password = common::secret(common::PASSWORD);
        harness.engine.unlock_wallet(wallet_id, password, None).await.unwrap();

        let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
        assert_eq!(page.rows[0].confirmations, 500, "still loading: {is_behind}");
    }
}

#[tokio::test]
async fn bug_a_new_address_is_synced_at_once() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("syncing").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_sync.store(true, Ordering::SeqCst);

    harness.engine.add_address(CHAIN, None, None).await.unwrap();
    pause();
    timeout(Duration::from_secs(1), state.watch_sets_reach(1)).await.expect("no timer is due");
    assert!(harness.engine.loading_chains().borrow().contains_key(&CHAIN));
}
