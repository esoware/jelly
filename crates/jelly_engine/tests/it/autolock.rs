use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, CoreError, PhraseLength, WalletColor, WalletEvent,
    duration_millis, test_util::FakeClock,
};
use jelly_engine::{
    EngineDeps, LockReason, LockState, PassphraseInput, TxQuery, WalletEngine, test_util,
};
use jelly_vault::test_util::MemoryKeyStore;
use tokio::time::{pause, sleep};

use crate::common::{PASSWORD, harness, record, secret};

const BACKGROUND_WRITES: usize = 100;

const IDLE: LockState = LockState::Locked { reason: LockReason::Idle };
const REQUESTED: LockState = LockState::Locked { reason: LockReason::Requested };

#[tokio::test]
async fn background_writes_do_not_hold_the_session_open() {
    let harness = harness().await;
    let created = harness.seed_wallet("busy").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    harness.engine.set_auto_lock_minutes(1).await.unwrap();

    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);
    for n in 0..BACKGROUND_WRITES {
        let detected = record(added.id, &format!("background-{n}"));
        sink.emit(WalletEvent::TxDetected(detected)).await;
        harness.clock.advance(Duration::from_millis(600));
    }
    for _ in 0..BACKGROUND_WRITES {
        events.recv().await.unwrap();
    }

    // Whether the idle watcher or this poll closes it, the reason is idle.
    test_util::poll_auto_lock(&harness.engine).await;
    assert_eq!(harness.engine.lock_state_now(), IDLE);

    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let page = harness.engine.list_txs(TxQuery { cursor, ..TxQuery::default() }).await.unwrap();
        rows.extend(page.rows);
        let Some(next) = page.next_cursor else { break };
        cursor = Some(next);
    }
    assert_eq!(rows.len(), BACKGROUND_WRITES);
}

#[tokio::test]
async fn the_timeout_can_be_retuned_including_from_off() {
    let harness = harness().await;
    harness.seed_wallet("tunable").await;

    harness.engine.set_auto_lock_minutes(0).await.unwrap();
    harness.clock.advance(Duration::from_secs(3600));
    assert!(
        !test_util::poll_auto_lock(&harness.engine).await,
        "auto-lock is off and must not fire"
    );
    assert!(harness.engine.lock_state_now().is_unlocked());

    harness.engine.set_auto_lock_minutes(1).await.unwrap();
    test_util::poll_auto_lock(&harness.engine).await;
    assert_eq!(harness.engine.lock_state_now(), IDLE);
}

#[tokio::test]
async fn user_activity_restarts_the_countdown() {
    let harness = harness().await;
    harness.seed_wallet("touched").await;
    harness.engine.set_auto_lock_minutes(1).await.unwrap();

    for _ in 0..4 {
        harness.clock.advance(Duration::from_secs(30));
        harness.engine.touch_session().await.unwrap();
    }
    assert!(!test_util::poll_auto_lock(&harness.engine).await, "every step was inside the window");

    harness.clock.advance(Duration::from_secs(61));
    test_util::poll_auto_lock(&harness.engine).await;
    assert_eq!(harness.engine.lock_state_now(), IDLE);
}

#[tokio::test]
async fn an_expired_session_is_refused_by_the_next_operation() {
    let harness = harness().await;
    harness.seed_wallet("expiring").await;
    harness.engine.set_auto_lock_minutes(1).await.unwrap();
    harness.clock.advance(Duration::from_secs(61));

    let refused = harness.engine.list_addresses(None).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
    assert_eq!(harness.engine.lock_state_now(), IDLE);
}

#[tokio::test]
async fn an_explicit_lock_is_not_reported_as_a_timeout() {
    let harness = harness().await;
    harness.seed_wallet("explicit").await;
    harness.engine.set_auto_lock_minutes(1).await.unwrap();
    harness.engine.lock_wallet().await;
    assert_eq!(harness.engine.lock_state_now(), REQUESTED);

    assert!(!test_util::poll_auto_lock(&harness.engine).await);
    assert_eq!(harness.engine.lock_state_now(), REQUESTED);
}

#[tokio::test]
async fn refreshing_after_a_background_event_does_not_hold_the_session_open() {
    let harness = harness().await;
    harness.seed_wallet("refreshing").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    harness.engine.set_auto_lock_minutes(1).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);

    for units in 1..=4u128 {
        harness.clock.advance(Duration::from_secs(30));
        sink.emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: added.id,
            asset: AssetId::Native(ChainId::Bitcoin),
            balance: Amount::from_base_units(units),
        }))
        .await;
        while !matches!(events.recv().await.unwrap(), WalletEvent::BalanceChanged(_)) {}
        let _ = harness.engine.list_balances().await;
    }

    test_util::poll_auto_lock(&harness.engine).await;
    assert_eq!(harness.engine.lock_state_now(), IDLE);
}

#[tokio::test]
async fn the_lock_state_channel_reports_every_transition() {
    let harness = harness().await;
    let mut states = harness.engine.lock_state();
    assert_eq!(states.borrow_and_update().clone(), REQUESTED);

    let created = harness.seed_wallet("watched").await;
    states.changed().await.unwrap();
    assert_eq!(
        states.borrow_and_update().clone(),
        LockState::Unlocked { wallet_id: created.wallet.id, wallet_name: "watched".to_owned() }
    );

    harness.engine.set_auto_lock_minutes(1).await.unwrap();
    harness.clock.advance(Duration::from_secs(61));
    test_util::poll_auto_lock(&harness.engine).await;
    states.changed().await.unwrap();
    assert_eq!(states.borrow_and_update().clone(), IDLE);
}

/// `std::time::Instant` stands still while macOS (`CLOCK_UPTIME_RAW`) or Linux
/// (`CLOCK_MONOTONIC`) is suspended, so only the wall clock sees the night.
#[tokio::test]
async fn bug_a_night_of_suspend_counts_toward_the_auto_lock() {
    let scratch = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::default());
    let deps = EngineDeps {
        data_dir: scratch.path().to_path_buf(),
        clock: Arc::<FakeClock>::clone(&clock),
        keystore: Arc::new(MemoryKeyStore::new()),
        builder: Arc::new(test_util::NullAdapterBuilder),
        table: jelly_chains::chains(),
    };
    let engine = WalletEngine::start(test_util::config(), deps).await.unwrap().engine;
    engine
        .create_seed_wallet(
            "asleep",
            WalletColor::default(),
            secret(PASSWORD),
            PhraseLength::Twelve,
            PassphraseInput::None,
        )
        .await
        .unwrap();
    engine.set_auto_lock_minutes(15).await.unwrap();

    let night_millis = duration_millis(Duration::from_hours(8));
    clock.set_unix_millis(FakeClock::DEFAULT_UNIX_MILLIS + night_millis);
    let touched = engine.touch_session().await;
    assert!(
        matches!(touched, Err(CoreError::Locked)),
        "eight idle hours are past a 15 minute auto-lock, so the wallet must be locked: {touched:?}"
    );
}

#[tokio::test]
async fn an_open_wallet_locks_by_itself_soon_after_a_suspend() {
    let harness = harness().await;
    harness.seed_wallet("asleep").await;
    harness.engine.set_auto_lock_minutes(15).await.unwrap();
    harness.clock.suspend(Duration::from_hours(8));

    pause();
    sleep(Duration::from_mins(1)).await;
    assert_eq!(harness.engine.lock_state_now(), IDLE);
}
