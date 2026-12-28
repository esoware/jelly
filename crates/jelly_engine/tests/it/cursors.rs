use std::fs;
use std::num::NonZeroU32;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, CoreError, CursorBytes, CursorScope, HeldReservation,
    ReservationSlot, ScanStream, SkipReason, TxOutcome, WalletEvent,
};
use jelly_engine::{
    EngineConfig, TxQuery,
    test_util::{self, settled},
};
use tokio::time::timeout;

use crate::common::{PASSWORD, harness, harness_with, record, secret};

const SECRET: ScanStream = ScanStream::MoneroScan;
const PLAIN: ScanStream = ScanStream::BitcoinElectrumStatus;
const SECRET_SLOT: ReservationSlot = ReservationSlot::MoneroSends;
const PLAIN_SLOT: ReservationSlot = ReservationSlot::EvmNonces;
const WALLET: CursorScope = CursorScope::Wallet;
const SEVENTH: CursorScope = CursorScope::Address(7);

fn is_holding(cursor: Option<CursorBytes>, expected: &[u8]) -> bool {
    cursor.is_some_and(|bytes| bytes.with_bytes(|read| read == expected))
}

#[tokio::test]
async fn a_secret_cursor_round_trips_through_the_vault() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    let created = harness.seed_wallet("scanning").await;
    let cursors = harness.builder.cursors();

    assert_eq!(cursors.load_scan(WALLET, SECRET).await.unwrap(), None);
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"scan state")).await.unwrap();
    settled(&harness.engine).await;
    assert!(is_holding(cursors.load_scan(WALLET, SECRET).await.unwrap(), b"scan state"));

    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"further along")).await.unwrap();
    settled(&harness.engine).await;
    assert!(is_holding(cursors.load_scan(WALLET, SECRET).await.unwrap(), b"further along"));

    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    let after = harness.builder.cursors();
    assert!(is_holding(after.load_scan(WALLET, SECRET).await.unwrap(), b"further along"));
}

#[tokio::test]
async fn a_secret_cursor_that_outlived_its_wallet_is_dropped() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    let first = harness.seed_wallet("one").await;
    let cursors = harness.builder.cursors();

    let second = harness.seed_wallet("two").await;
    assert_ne!(first.wallet.id, second.wallet.id);
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"scan state")).await.unwrap();
    settled(&harness.engine).await;

    let now = harness.builder.cursors();
    assert_eq!(
        now.load_scan(WALLET, SECRET).await.unwrap(),
        None,
        "one wallet's output keys must not reach another wallet's vault"
    );

    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(first.wallet.id, secret(PASSWORD), None).await.unwrap();
    let back = harness.builder.cursors();
    assert_eq!(back.load_scan(WALLET, SECRET).await.unwrap(), None, "it was dropped, not misfiled");
}

#[tokio::test]
async fn nothing_of_the_scan_state_reaches_the_database() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    harness.seed_wallet("scanning").await;
    let cursors = harness.builder.cursors();
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"scan state")).await.unwrap();
    cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"key images")).await.unwrap();
    settled(&harness.engine).await;
    assert!(is_holding(cursors.load_scan(WALLET, SECRET).await.unwrap(), b"scan state"));
    assert!(is_holding(
        cursors.load_reservation(WALLET, SECRET_SLOT).await.unwrap(),
        b"key images"
    ));

    let engine = &harness.engine;
    assert!(test_util::stored_scans(engine, &[WALLET], &[SECRET]).await.is_empty());
    assert!(test_util::stored_reservations(engine, &[WALLET], &[SECRET_SLOT]).await.is_empty());
}

#[tokio::test]
async fn bug_scan_state_never_rewrites_the_file_of_the_seed() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    let wallet = harness.seed_wallet("scanning").await.wallet;
    let cursors = harness.builder.cursors();
    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    let state = path.with_added_extension("state");
    let sealed = fs::read(&path).unwrap();
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"scan state")).await.unwrap();
    cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"key images")).await.unwrap();
    settled(&harness.engine).await;
    assert!(fs::read(&path).unwrap() == sealed, "a block or a send wrote it again");

    // A state that doesn't open may hold sends still in flight, so nothing goes on without it.
    harness.engine.lock_wallet().await;
    fs::write(&state, b"damaged").unwrap();
    harness.engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
    let cursors = harness.builder.cursors();
    cursors.load_reservation(WALLET, SECRET_SLOT).await.unwrap_err();
    cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"x")).await.unwrap_err();
    assert_eq!(fs::read(&state).unwrap(), b"damaged");

    harness.engine.delete_wallet(wallet.id, "scanning").await.unwrap();
    assert!(!state.exists());
}

#[tokio::test]
async fn a_scope_and_a_stream_are_both_part_of_the_key() {
    let harness = harness().await;
    harness.seed_wallet("scanning").await;
    let cursors = harness.builder.cursors();

    cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"zero")).await.unwrap();
    cursors.reserve(SEVENTH, SECRET_SLOT, CursorBytes::copied(b"seven")).await.unwrap();
    assert!(is_holding(cursors.load_reservation(WALLET, SECRET_SLOT).await.unwrap(), b"zero"));
    assert!(is_holding(cursors.load_reservation(SEVENTH, SECRET_SLOT).await.unwrap(), b"seven"));

    let rows = cursors.load_reservations(&[WALLET, SEVENTH], &[SECRET_SLOT]).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.slot == SECRET_SLOT));

    assert_eq!(cursors.load_scan(WALLET, SECRET).await.unwrap(), None);
    assert!(cursors.load_reservations(&[], &[SECRET_SLOT]).await.unwrap().is_empty());
    assert!(cursors.load_reservations(&[WALLET], &[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn one_read_answers_from_both_sides() {
    let harness = harness().await;
    harness.seed_wallet("scanning").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let id = added.id;
    let scope = CursorScope::Address(id);
    let cursors = harness.builder.cursors();

    cursors.advance(scope, PLAIN, CursorBytes::copied(b"electrum")).await.unwrap();
    cursors.advance(scope, SECRET, CursorBytes::copied(b"scan state")).await.unwrap();
    settled(&harness.engine).await;

    let mut rows = cursors.load_scans(&[scope], &[PLAIN, SECRET]).await.unwrap();
    assert_eq!(rows.len(), 2);
    rows.sort_by_key(|row| row.stream);
    assert_eq!(rows[0].stream, PLAIN);
    assert_eq!(rows[1].stream, SECRET);

    assert!(cursors.load_scans(&[], &[PLAIN]).await.unwrap().is_empty());
    assert!(cursors.load_scans(&[scope], &[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_reservation_is_durable_before_it_returns() {
    let harness = harness().await;
    harness.seed_wallet("scanning").await;
    let added = harness.engine.add_address(ChainId::Ethereum, None, None).await.unwrap();
    let id = added.id;
    let scope = CursorScope::Address(id);
    let cursors = harness.builder.cursors();

    cursors.reserve(scope, PLAIN_SLOT, CursorBytes::copied(b"nonce 7")).await.unwrap();
    let rows = test_util::stored_reservations(&harness.engine, &[scope], &[PLAIN_SLOT]).await;
    assert_eq!(rows.len(), 1, "a reservation is a row before the call returns");
    assert!(rows[0].payload.with_bytes(|read| read == b"nonce 7"));

    let refused =
        cursors.reserve(CursorScope::Address(987_654), PLAIN_SLOT, CursorBytes::copied(b"x")).await;
    assert!(matches!(refused, Err(CoreError::NotFound { entity: "address", .. })), "{refused:?}");
}

#[tokio::test]
async fn reservations_written_together_all_land_or_none_do() {
    let harness = harness().await;
    harness.seed_wallet("scanning").await;
    let first = harness.engine.add_address(ChainId::Zcash, None, None).await.unwrap();
    let second = harness.engine.add_address(ChainId::Zcash, None, None).await.unwrap();
    let scopes = [CursorScope::Address(first.id), CursorScope::Address(second.id)];
    let slot = ReservationSlot::ZcashSends;
    let row = |scope, payload: &[u8]| HeldReservation {
        scope,
        slot,
        payload: CursorBytes::copied(payload),
    };
    let cursors = harness.builder.cursors();

    let refused = cursors
        .reserve_all(vec![row(scopes[0], b"sent"), row(CursorScope::Address(987_654), b"sent")])
        .await;
    assert!(matches!(refused, Err(CoreError::NotFound { entity: "address", .. })), "{refused:?}");
    assert!(test_util::stored_reservations(&harness.engine, &scopes, &[slot]).await.is_empty());

    cursors.reserve_all(vec![row(scopes[0], b"one"), row(scopes[1], b"two")]).await.unwrap();
    let rows = test_util::stored_reservations(&harness.engine, &scopes, &[slot]).await;
    assert_eq!(rows.len(), 2, "both rows are durable before the call returns");
    assert!(is_holding(cursors.load_reservation(scopes[0], slot).await.unwrap(), b"one"));
    assert!(is_holding(cursors.load_reservation(scopes[1], slot).await.unwrap(), b"two"));

    let secret = HeldReservation {
        scope: WALLET,
        slot: SECRET_SLOT,
        payload: CursorBytes::copied(b"key images"),
    };
    cursors.reserve_all(vec![secret]).await.unwrap_err();
    assert_eq!(cursors.load_reservation(WALLET, SECRET_SLOT).await.unwrap(), None);
}

#[tokio::test]
async fn progress_commits_with_the_rows_that_justify_it() {
    let harness = harness().await;
    harness.seed_wallet("scanning").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let id = added.id;
    let scope = CursorScope::Address(id);
    let cursors = harness.builder.cursors();
    let sink = test_util::event_sink(&harness.engine);

    sink.emit(WalletEvent::TxDetected(record(id, "detected"))).await;
    cursors.advance(scope, PLAIN, CursorBytes::copied(b"past detected")).await.unwrap();

    settled(&harness.engine).await;
    assert!(is_holding(cursors.load_scan(scope, PLAIN).await.unwrap(), b"past detected"));
    let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
    assert_eq!(page.rows.len(), 1, "the cursor is durable and so is the row it came with");
}

#[tokio::test]
async fn a_read_waits_for_the_advances_queued_before_it() {
    let config = EngineConfig {
        write_attempts: NonZeroU32::MAX,
        retry_delay: Duration::from_millis(10),
        ..test_util::config()
    };
    let harness = harness_with(config).await;
    harness.seed_wallet("scanning").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let scope = CursorScope::Address(added.id);
    let cursors = harness.builder.cursors();

    cursors.advance(scope, PLAIN, CursorBytes::copied(b"first")).await.unwrap();
    assert!(
        is_holding(cursors.load_scan(scope, PLAIN).await.unwrap(), b"first"),
        "a read went ahead of the advance queued before it"
    );

    harness.clock.set_broken(true);
    cursors.advance(scope, PLAIN, CursorBytes::copied(b"second")).await.unwrap();
    let read = cursors.load_scan(scope, PLAIN);
    tokio::pin!(read);
    assert!(
        timeout(Duration::from_millis(200), &mut read).await.is_err(),
        "a read went ahead of a window the database refused"
    );
    harness.clock.set_broken(false);
    assert!(is_holding(read.await.unwrap(), b"second"));
}

#[tokio::test]
async fn a_refused_window_advances_no_cursor() {
    let config = EngineConfig { retry_delay: Duration::from_millis(10), ..test_util::config() };
    let harness = harness_with(config).await;
    harness.seed_wallet("scanning").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let id = added.id;
    let scope = CursorScope::Address(id);
    let cursors = harness.builder.cursors();
    let sink = test_util::event_sink(&harness.engine);

    // The database refuses a balance for an unknown address, taking down the window's row
    // and cursor.
    sink.emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
        987_654,
        AssetId::Native(ChainId::Bitcoin),
        Amount::from_base_units(1),
    )))
    .await;
    sink.emit(WalletEvent::TxDetected(record(id, "refused"))).await;
    cursors.advance(scope, PLAIN, CursorBytes::copied(b"past refused")).await.unwrap();

    assert!(
        cursors.load_scans(&[scope], &[PLAIN]).await.unwrap().is_empty(),
        "the cursor cannot outrun a row that was never written"
    );
    assert!(harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.is_empty());
}

#[tokio::test]
async fn a_dropped_window_keeps_critical_checkpoints_and_reservations() {
    let config = EngineConfig {
        write_attempts: NonZeroU32::MIN,
        retry_delay: Duration::from_millis(10),
        event_flush: Duration::from_millis(10),
        ..test_util::config()
    };
    let harness = harness_with(config).await;
    harness.seed_wallet("scanning").await;
    let added = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let id = added.id;
    let scope = CursorScope::Address(id);
    let cursors = harness.builder.cursors();
    let sink = test_util::event_sink(&harness.engine);

    cursors.advance(scope, PLAIN, CursorBytes::copied(b"earlier")).await.unwrap();
    settled(&harness.engine).await;
    cursors.reserve(scope, PLAIN_SLOT, CursorBytes::copied(b"held")).await.unwrap();
    let disposable = ScanStream::SolanaSignatures;
    for stream in [disposable, ScanStream::EvmLogScan, ScanStream::ZcashTransactions] {
        cursors.advance(scope, stream, CursorBytes::copied(b"checkpoint")).await.unwrap();
    }
    settled(&harness.engine).await;
    assert!(is_holding(cursors.load_scan(scope, disposable).await.unwrap(), b"checkpoint"));

    sink.emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
        987_654,
        AssetId::Native(ChainId::Bitcoin),
        Amount::from_base_units(1),
    )))
    .await;
    sink.emit(WalletEvent::TxDetected(record(id, "dropped"))).await;

    settled(&harness.engine).await;
    assert_eq!(cursors.load_scan(scope, disposable).await.unwrap(), None);
    assert!(is_holding(cursors.load_scan(scope, PLAIN).await.unwrap(), b"earlier"));
    for stream in [ScanStream::EvmLogScan, ScanStream::ZcashTransactions] {
        assert!(is_holding(cursors.load_scan(scope, stream).await.unwrap(), b"checkpoint"));
    }
    assert_eq!(cursors.load_reservations(&[scope], &[PLAIN_SLOT]).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_loss_on_another_chain_refuses_a_secret_cursor_until_its_scope_is_read_again() {
    let config = EngineConfig {
        write_attempts: NonZeroU32::MIN,
        event_flush: Duration::from_millis(10),
        retry_delay: Duration::from_millis(10),
        ..test_util::config()
    };
    let harness = harness_with(config).await;
    let created = harness.seed_wallet("cross-chain replay").await;
    let address = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
    let bitcoin = CursorScope::Address(address.id);
    let cursors = test_util::cursors(&harness.engine, created.wallet.id);
    let observer = test_util::cursors(&harness.engine, created.wallet.id);
    let sink = test_util::event_sink(&harness.engine);
    let disposable = ScanStream::SolanaSignatures;
    cursors.load_scan(WALLET, SECRET).await.unwrap();
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"committed secret scan")).await.unwrap();
    cursors.advance(bitcoin, disposable, CursorBytes::copied(b"loss sentinel")).await.unwrap();
    settled(&harness.engine).await;
    assert!(is_holding(observer.load_scan(bitcoin, disposable).await.unwrap(), b"loss sentinel"));
    assert!(is_holding(
        observer.load_scan(WALLET, SECRET).await.unwrap(),
        b"committed secret scan"
    ));

    sink.emit(WalletEvent::TxDetected(record(987_654, "invalid bitcoin address"))).await;
    sink.emit(WalletEvent::TxDetected(record(address.id, "lost bitcoin row"))).await;
    settled(&harness.engine).await;
    assert_eq!(observer.load_scan(bitcoin, disposable).await.unwrap(), None);
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"stale secret scan")).await.unwrap();
    settled(&harness.engine).await;
    assert!(is_holding(
        observer.load_scan(WALLET, SECRET).await.unwrap(),
        b"committed secret scan"
    ));

    assert!(is_holding(cursors.load_scan(WALLET, SECRET).await.unwrap(), b"committed secret scan"));
    sink.emit(WalletEvent::TxDetected(record(address.id, "replayed row"))).await;
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"replayed secret scan")).await.unwrap();
    settled(&harness.engine).await;
    assert!(is_holding(observer.load_scan(WALLET, SECRET).await.unwrap(), b"replayed secret scan"));
    assert_eq!(harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.len(), 1);
    assert!(test_util::stored_scans(&harness.engine, &[WALLET], &[SECRET]).await.is_empty());
}

#[tokio::test]
async fn a_locked_wallet_has_no_secret_cursors() {
    let harness = harness().await;
    harness.seed_wallet("scanning").await;
    let cursors = harness.builder.cursors();
    harness.engine.lock_wallet().await;

    assert!(matches!(cursors.load_scan(WALLET, SECRET).await, Err(CoreError::Locked)));
    assert!(matches!(cursors.load_scans(&[WALLET], &[SECRET]).await, Err(CoreError::Locked)));
    assert!(matches!(
        cursors.load_reservations(&[WALLET], &[SECRET_SLOT]).await,
        Err(CoreError::Locked)
    ));
    assert!(matches!(
        cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"x")).await,
        Err(CoreError::Locked)
    ));
}

#[tokio::test]
async fn a_cursor_store_holds_the_engine_weakly() {
    let cursors = {
        let harness = harness().await;
        let created = harness.seed_wallet("scanning").await;
        let cursors = test_util::cursors(&harness.engine, created.wallet.id);
        cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"state")).await.unwrap();
        cursors
    };
    assert!(matches!(cursors.load_scan(WALLET, SECRET).await, Err(CoreError::Locked)));
    assert!(matches!(
        cursors.advance(WALLET, PLAIN, CursorBytes::copied(b"x")).await,
        Err(CoreError::Locked)
    ));
}

fn failed(id: i64, txid: &str) -> WalletEvent {
    let mut record = record(id, txid);
    record.outcome = TxOutcome::Failed;
    WalletEvent::TxDetected(record)
}

/// An adapter reports how a payment ended and then forgets it. A crash in between must not leave
/// the payment pending for good.
#[tokio::test]
async fn bug_a_reservation_never_lands_before_the_rows_emitted_ahead_of_it() {
    let harness = harness().await;
    harness.seed_wallet("sending").await;
    let id = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap().id;
    let cursors = harness.builder.cursors();
    let sink = test_util::event_sink(&harness.engine);

    sink.emit(failed(id, "ended")).await;
    cursors.reserve(CursorScope::Address(id), PLAIN_SLOT, CursorBytes::copied(b"")).await.unwrap();
    let rows = harness.engine.list_txs(TxQuery::default()).await.unwrap().rows;
    assert_eq!(rows.iter().map(|row| row.outcome).collect::<Vec<_>>(), [TxOutcome::Failed]);
}

#[tokio::test]
async fn bug_a_payment_is_not_forgotten_after_the_row_of_its_end_was_lost() {
    let config = EngineConfig {
        write_attempts: NonZeroU32::MIN,
        event_flush: Duration::from_millis(10),
        ..test_util::config()
    };
    let harness = harness_with(config).await;
    harness.seed_wallet("sending").await;
    let id = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap().id;
    let other = harness.engine.add_address(ChainId::Bitcoin, None, None).await.unwrap().id;
    let scope = CursorScope::Address(id);
    let cursors = harness.builder.cursors();
    let sink = test_util::event_sink(&harness.engine);
    cursors.reserve(scope, PLAIN_SLOT, CursorBytes::copied(b"sent")).await.unwrap();

    // The database refuses a balance for an unknown address, and the row beside it.
    let refused =
        BalanceUpdate::new(987_654, AssetId::Native(ChainId::Bitcoin), Amount::from_base_units(1));
    sink.emit(WalletEvent::BalanceChanged(refused)).await;
    sink.emit(failed(id, "ended")).await;
    settled(&harness.engine).await;
    cursors
        .reserve(CursorScope::Address(other), PLAIN_SLOT, CursorBytes::copied(b"other"))
        .await
        .expect("no row of this address was lost");
    let forgotten = cursors.reserve(scope, PLAIN_SLOT, CursorBytes::copied(b"")).await;
    assert!(matches!(forgotten, Err(CoreError::Storage { .. })), "{forgotten:?}");
    assert!(is_holding(cursors.load_reservation(scope, PLAIN_SLOT).await.unwrap(), b"sent"));

    sink.emit(failed(id, "ended")).await;
    cursors.reserve(scope, PLAIN_SLOT, CursorBytes::copied(b"")).await.unwrap();
    assert_eq!(harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.len(), 1);
}

#[tokio::test]
async fn bug_damaged_scan_state_is_left_behind_with_a_new_restore_height() {
    const MONERO: ChainId = ChainId::Monero;
    let harness = harness().await;
    harness.builder.install(&[MONERO]);
    let wallet = harness.seed_wallet("scanning").await.wallet;
    let cursors = harness.builder.cursors();
    cursors.reserve(WALLET, SECRET_SLOT, CursorBytes::copied(b"key images")).await.unwrap();
    harness.engine.set_restore_height(MONERO, Some(3_000_000)).await.unwrap();
    let held = harness.builder.cursors().load_reservation(WALLET, SECRET_SLOT).await.unwrap();
    assert!(held.is_some(), "a height alone gives up no send");

    let path = test_util::vault_path(harness.scratch.path(), wallet.id);
    let state = path.with_added_extension("state");
    harness.engine.lock_wallet().await;
    let mut damaged = fs::read(&state).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&state, &damaged).unwrap();
    // As the real one does with cursors that can't be read.
    harness.builder.skip(MONERO, SkipReason::BuildFailed);
    harness.engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
    let refused = harness.engine.sync_now(Some(MONERO)).await;
    let reason = Some(SkipReason::StateDamaged);
    assert!(
        matches!(refused, Err(CoreError::NoAdapter { chain: MONERO, reason: found }) if found == reason),
        "{refused:?}"
    );
    let stale = harness.engine.stale_chains().borrow().clone();
    assert_eq!(stale.iter().map(|stale| stale.chain).collect::<Vec<_>>(), [MONERO]);

    harness.builder.install(&[MONERO]);
    harness.engine.set_restore_height(MONERO, Some(2_900_000)).await.unwrap();
    harness.engine.sync_now(Some(MONERO)).await.expect("the chain is back");
    assert!(harness.engine.stale_chains().borrow().is_empty());
    let kept = path.with_added_extension("state.damaged1");
    assert_eq!(fs::read(&kept).unwrap(), damaged, "the damaged file is kept");
    let cursors = harness.builder.cursors();
    assert!(cursors.load_reservation(WALLET, SECRET_SLOT).await.unwrap().is_none());
    cursors.advance(WALLET, SECRET, CursorBytes::copied(b"from the new height")).await.unwrap();
    settled(&harness.engine).await;

    harness.engine.lock_wallet().await;
    harness.engine.unlock_wallet(wallet.id, secret(PASSWORD), None).await.unwrap();
    let scan = harness.builder.cursors().load_scan(WALLET, SECRET).await.unwrap();
    assert!(scan.is_some(), "the new state opens");

    harness.engine.delete_wallet(wallet.id, "scanning").await.unwrap();
    assert!(!kept.exists());
}
