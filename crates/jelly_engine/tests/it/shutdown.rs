use std::fs;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainId, ChainSyncProgress, CoreError, CursorScope, ScanStream, SpkiPin, WalletEvent,
};
use jelly_engine::{
    EngineConfig, EngineDeps, StartupError, TxQuery, WalletEngine,
    test_util::{self, BreakableClock, NullAdapterBuilder},
};
use jelly_vault::test_util::MemoryKeyStore;

use crate::common::{self, PASSWORD, harness, harness_in, harness_with, record, secret};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_retires_the_adapters_of_a_wallet_with_chains_running() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Bitcoin]);
    harness.seed_wallet("running").await;
    harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    harness.engine.sync_now(Some(ChainId::Bitcoin)).await.unwrap();
    let weak = harness.builder.weak(ChainId::Bitcoin);

    harness.shut_down().await;
    assert!(weak.upgrade().is_none(), "an adapter outlived the shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_written_window_is_on_disk_after_shutdown() {
    let harness = harness().await;
    let created = harness.seed_wallet("closing").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();

    let sink = test_util::event_sink(&harness.engine);
    sink.emit(WalletEvent::TxDetected(record(added.id, "last-second"))).await;
    common::next_detected(&mut events).await;

    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;

    let reopened = harness_in(test_util::config(), scratch, keystore).await;
    reopened.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    assert_eq!(reopened.engine.list_txs(TxQuery::default()).await.unwrap().rows.len(), 1);
    reopened.shut_down().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_checkpoints_the_database_while_its_ports_live_on() {
    let harness = harness().await;
    let created = harness.seed_wallet("closing").await;
    let pins = harness.engine.pin_store();
    let cursors = test_util::cursors(&harness.engine, created.wallet.id);
    let log = harness.scratch.path().join("jelly.sqlite-wal");
    assert!(fs::metadata(&log).unwrap().len() > 0, "nothing was written to the log");

    let _scratch = harness.shut_down().await;
    let remaining = fs::metadata(&log).map_or(0, |found| found.len());
    assert_eq!(remaining, 0, "the log was left for the next open to replay");

    let pin = SpkiPin { sha256: [5u8; 32] };
    pins.put(ChainId::Bitcoin, "node.example", 50002, pin);
    assert_eq!(pins.get(ChainId::Bitcoin, "node.example", 50002), Some(pin));
    let refused = cursors.load_scan(CursorScope::Wallet, ScanStream::BitcoinElectrumStatus).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_locked_engine_still_shuts_down() {
    let harness = harness().await;
    let created = harness.seed_wallet("closing").await;
    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    harness.engine.lock_wallet().await;

    harness.shut_down().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bug_a_second_copy_cannot_open_the_same_data_directory() {
    let first = harness().await;
    let keystore = Arc::clone(&first.keystore);
    let deps = EngineDeps {
        data_dir: first.scratch.path().to_path_buf(),
        clock: Arc::new(BreakableClock::default()),
        keystore: Arc::<MemoryKeyStore>::clone(&keystore),
        builder: Arc::new(NullAdapterBuilder),
        table: jelly_chains::chains(),
    };
    let second = WalletEngine::start(test_util::config(), deps.clone()).await;
    let refused = second.expect_err("the first copy holds the directory");
    assert!(matches!(refused.error, StartupError::DatabaseLocked), "{refused:?}");

    let scratch = first.shut_down().await;
    let settings = scratch.path().join("settings.json");
    let saved = fs::read(&settings).unwrap();
    fs::write(&settings, b"{ not json").unwrap();
    WalletEngine::start(test_util::config(), deps).await.expect_err("the settings are broken");
    fs::write(&settings, saved).unwrap();
    harness_in(test_util::config(), scratch, keystore).await.shut_down().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bug_a_start_removes_what_a_crash_left_of_a_settings_or_vault_write() {
    let harness = harness().await;
    let id = harness.seed_wallet("kept").await.wallet.id;
    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    let vaults = test_util::vault_path(scratch.path(), id).with_file_name("");
    let leftovers = [scratch.path().join(".jelly-a.tmp"), vaults.join(".jelly-b.tmp")];
    for leftover in &leftovers {
        fs::write(leftover, b"{\"etherscanApiKey\":\"key\"").unwrap();
    }

    let harness = harness_in(test_util::config(), scratch, keystore).await;
    assert!(leftovers.iter().all(|leftover| !leftover.exists()));
    harness.engine.unlock_wallet(id, secret(PASSWORD), None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bug_rows_still_queued_at_shutdown_are_stored() {
    let config = EngineConfig { event_flush: Duration::from_millis(1), ..test_util::config() };
    let harness = harness_with(config).await;
    let created = harness.seed_wallet("closing").await;
    let id = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap().id;
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);

    // The first window waits out the retry delay, and the second row queues up behind it.
    harness.clock.set_broken(true);
    let progress = ChainSyncProgress::at_tip(ChainId::Bitcoin, 1, false);
    sink.emit(WalletEvent::TxDetected(record(id, "refused-at-first"))).await;
    sink.emit(WalletEvent::SyncProgress(progress)).await;
    while !matches!(events.recv().await.unwrap(), WalletEvent::SyncProgress(_)) {}
    sink.emit(WalletEvent::TxDetected(record(id, "queued"))).await;
    harness.clock.set_broken(false);

    let keystore = Arc::clone(&harness.keystore);
    let scratch = harness.shut_down().await;
    let reopened = harness_in(test_util::config(), scratch, keystore).await;
    reopened.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    assert_eq!(reopened.engine.list_txs(TxQuery::default()).await.unwrap().rows.len(), 2);
    reopened.shut_down().await;
}
