use std::time::Duration;

use jelly_core::{
    AddressControl, Amount, AssetId, BalanceUpdate, ChainId, ChainSyncProgress, Clock as _,
    ControlUpdate, ErrorCode, TxDirection, TxHeight, TxId, TxOutcome, TxRecord, TxSource,
    WalletEvent,
};
use jelly_engine::{EngineConfig, TxQuery, test_util};
use tokio::sync::broadcast;
use tokio::time::timeout;

use crate::common::{self, PASSWORD, harness, harness_with, record, secret};

const CHAIN: ChainId = ChainId::Bitcoin;

const fn asset() -> AssetId {
    AssetId::Native(CHAIN)
}

#[tokio::test]
async fn balance_updates_coalesce_to_the_latest_in_the_window() {
    let harness = harness().await;
    harness.seed_wallet("coalescing").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);

    for units in 1u128..=3 {
        sink.emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
            added.id,
            asset(),
            Amount::from_base_units(units),
        )))
        .await;
    }
    sink.emit(WalletEvent::TxDetected(record(added.id, "coalescing-marker"))).await;

    assert!(matches!(events.recv().await.unwrap(), WalletEvent::TxDetected(_)));
    let received = events.recv().await.unwrap();
    let WalletEvent::BalanceChanged(update) = received else {
        panic!("expected the coalesced balance, got {received:?}");
    };
    assert_eq!(update.balance, Amount::from_base_units(3));
    assert!(events.try_recv().is_err(), "the window should carry one balance");
}

#[tokio::test]
async fn every_detected_transaction_survives_its_window() {
    let harness = harness().await;
    harness.seed_wallet("lossless").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);

    for n in 0..5 {
        sink.emit(WalletEvent::TxDetected(record(added.id, &format!("tx-{n}")))).await;
    }
    let mut seen = Vec::new();
    while seen.len() < 5 {
        if let WalletEvent::TxDetected(record) = events.recv().await.unwrap() {
            seen.push(record.txid.value().to_owned());
        }
    }
    assert_eq!(seen, vec!["tx-0", "tx-1", "tx-2", "tx-3", "tx-4"]);

    let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
    assert_eq!(page.rows.len(), 5);
}

async fn next_sightings(
    events: &mut broadcast::Receiver<WalletEvent>,
    count: usize,
) -> Vec<(&'static str, String)> {
    let mut sightings = Vec::new();
    while sightings.len() < count {
        match events.recv().await.expect("an event") {
            WalletEvent::TxDetected(record) => {
                sightings.push(("detected", record.txid.value().to_owned()));
            }
            WalletEvent::TxUpdated(record) => {
                sightings.push(("updated", record.txid.value().to_owned()));
            }
            WalletEvent::BalanceChanged(_)
            | WalletEvent::ControlChanged(_)
            | WalletEvent::TxConfirmed(_)
            | WalletEvent::TxDropped(_)
            | WalletEvent::TxRetracted(_)
            | WalletEvent::SyncProgress(_) => {}
        }
    }
    sightings
}

#[tokio::test]
async fn only_the_first_sighting_of_a_transaction_is_announced_as_detected() {
    let harness = harness().await;
    harness.seed_wallet("sightings").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);

    let seen = |height: u64| {
        let mut seen = record(added.id, "seen");
        seen.height = TxHeight::Block(height);
        WalletEvent::TxDetected(seen)
    };
    sink.emit(WalletEvent::TxDetected(record(added.id, "seen"))).await;
    sink.emit(seen(100)).await;
    assert_eq!(
        next_sightings(&mut events, 2).await,
        vec![("detected", String::from("seen")), ("updated", String::from("seen"))]
    );

    sink.emit(seen(100)).await;
    sink.emit(seen(101)).await;
    sink.emit(WalletEvent::TxDetected(record(added.id, "new"))).await;
    assert_eq!(
        next_sightings(&mut events, 2).await,
        vec![("updated", String::from("seen")), ("detected", String::from("new"))],
        "a sighting that says nothing new isn't announced"
    );
    test_util::settled(&harness.engine).await;
    events.try_recv().unwrap_err();
}

#[tokio::test]
async fn bug_a_balance_stated_again_is_not_announced() {
    let harness = harness().await;
    harness.seed_wallet("restated").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);
    for (units, is_news) in [(5, true), (5, false), (6, true), (6, false)] {
        let balance = Amount::from_base_units(units);
        let update = BalanceUpdate::new(added.id, asset(), balance);
        sink.emit(WalletEvent::BalanceChanged(update.clone())).await;
        test_util::settled(&harness.engine).await;
        let announced = common::drain(&mut events);
        let expected = is_news.then_some(WalletEvent::BalanceChanged(update));
        assert_eq!(announced, Vec::from_iter(expected), "{units}");
    }
}

#[tokio::test]
async fn a_confirmation_is_forwarded_without_a_row() {
    let harness = harness().await;
    harness.seed_wallet("confirming").await;
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);

    sink.emit(WalletEvent::TxConfirmed(TxId::new(CHAIN, "somewhere"))).await;
    let received = events.recv().await.unwrap();
    assert_eq!(received, WalletEvent::TxConfirmed(TxId::new(CHAIN, "somewhere")));
    assert!(harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.is_empty());
}

#[tokio::test]
async fn an_evm_reorg_clears_the_mined_position_from_history() {
    let harness = harness().await;
    harness.seed_wallet("reorg").await;
    for chain in [ChainId::Ethereum, ChainId::Bsc] {
        let added = harness.engine.add_address(chain, None, None).await.unwrap();
        let mut events = harness.engine.subscribe();
        let sink = test_util::event_sink(&harness.engine);
        let txid = format!("0x{}", "11".repeat(32));
        let mined = TxRecord::builder(
            AssetId::Native(chain),
            added.id,
            TxId::new(chain, &txid),
            TxDirection::Outgoing,
            Amount::from_base_units(1_000),
        )
        .confirmed_at(100, Some(1_700_000_000), 110)
        .build();
        sink.emit(WalletEvent::SyncProgress(ChainSyncProgress::at_tip(chain, 110, true))).await;
        let first_stored = harness.clock.now_secs().unwrap();
        sink.emit(WalletEvent::TxDetected(mined)).await;
        assert_eq!(common::next_detected(&mut events).await, txid);
        let query = TxQuery { chain: Some(chain), txid: Some(txid.clone()), ..TxQuery::default() };
        let page = harness.engine.list_txs(query.clone()).await.unwrap();
        let before = page.rows.first().unwrap();
        assert_eq!(
            (before.height, before.timestamp_unix_secs, before.confirmations),
            (Some(100), Some(1_700_000_000), 11)
        );

        harness.clock.advance(Duration::from_secs(60));
        sink.emit(WalletEvent::TxDropped(TxId::new(chain, &txid))).await;
        loop {
            if let WalletEvent::TxDropped(dropped) = events.recv().await.unwrap() {
                assert_eq!(dropped, TxId::new(chain, &txid));
                break;
            }
        }

        let page = harness.engine.list_txs(query).await.unwrap();
        assert_eq!(page.rows.len(), 1);
        let after = &page.rows[0];
        assert_eq!(
            (after.height, after.timestamp_unix_secs, after.confirmations),
            (None, Some(first_stored), 0),
            "a disappeared receipt must remove its obsolete inclusion from {chain} history and \
             leave its first sighting"
        );
    }
}

#[tokio::test]
async fn a_zcash_reorg_clears_the_orphaned_mined_position_from_history() {
    let harness = harness().await;
    harness.seed_wallet("reorg").await;
    let chain = ChainId::Zcash;
    let added = harness.engine.add_address(chain, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);
    let txid = "22".repeat(32);
    let transfer = TxRecord::builder(
        AssetId::Native(chain),
        added.id,
        TxId::new(chain, &txid),
        TxDirection::Incoming,
        Amount::from_base_units(50_000),
    );
    let mined = transfer.clone().confirmed_at(100, Some(1_700_000_000), 110).build();
    sink.emit(WalletEvent::TxDetected(mined)).await;
    assert_eq!(common::next_detected(&mut events).await, txid);

    sink.emit(WalletEvent::TxDropped(TxId::new(chain, &txid))).await;
    let orphaned = transfer
        .seen_at(1_700_000_000)
        .outcome(TxOutcome::Unknown)
        .source(TxSource::Broadcast)
        .build();
    sink.emit(WalletEvent::TxDetected(orphaned)).await;
    test_util::settled(&harness.engine).await;

    let query = TxQuery { chain: Some(chain), txid: Some(txid.clone()), ..TxQuery::default() };
    let page = harness.engine.list_txs(query).await.unwrap();
    let after = page.rows.first().unwrap();
    assert_eq!(
        (after.height, after.confirmations),
        (None, 0),
        "a zcash block that was reorganized away must stop counting as the transaction's \
         inclusion, but history still shows it mined at {:?} with {} confirmations",
        after.height,
        after.confirmations
    );
}

/// The payer's last window can still be queued when the payee's wallet opens.
#[tokio::test]
async fn bug_a_reorg_one_wallet_saw_leaves_the_block_of_another_wallets_row() {
    let harness = harness().await;
    let txid = TxId::new(CHAIN, "shared");
    let mut wallet_ids = Vec::new();
    let mut sinks = Vec::new();
    for name in ["payer", "payee"] {
        wallet_ids.push(harness.seed_wallet(name).await.wallet.id);
        let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
        let sink = test_util::event_sink(&harness.engine);
        let mut mined = record(added.id, txid.value());
        mined.height = TxHeight::Block(100);
        sink.emit(WalletEvent::TxDetected(mined)).await;
        test_util::settled(&harness.engine).await;
        sinks.push(sink);
    }

    sinks[0].emit(WalletEvent::TxDropped(txid)).await;
    test_util::settled(&harness.engine).await;

    let mut heights = Vec::new();
    for wallet_id in wallet_ids {
        harness.engine.lock_wallet().await;
        harness.engine.unlock_wallet(wallet_id, secret(PASSWORD), None).await.unwrap();
        let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
        heights.push(page.rows.first().expect("one row").height);
    }
    assert_eq!(
        heights,
        [None, Some(100)],
        "only the payer's wallet read that the block is gone, and nothing reports it to the payee's \
         again"
    );
}

#[tokio::test]
async fn bug_deleting_an_address_discards_no_result_of_another_chain() {
    let config = EngineConfig { retry_delay: Duration::from_millis(10), ..test_util::config() };
    let harness = harness_with(config).await;
    harness.seed_wallet("deleting").await;
    let deleted = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let kept = harness.engine.add_address(ChainId::Ethereum, None, None).await.unwrap();
    harness.engine.delete_address(deleted.id).await.unwrap();

    let sink = test_util::event_sink(&harness.engine);
    let balance = Amount::from_base_units(7);
    for update in [
        BalanceUpdate::new(deleted.id, asset(), balance),
        BalanceUpdate::new(kept.id, AssetId::Native(ChainId::Ethereum), balance),
    ] {
        sink.emit(WalletEvent::BalanceChanged(update)).await;
    }
    test_util::settled(&harness.engine).await;

    let balances = harness.engine.list_balances().await.unwrap();
    assert_eq!(
        balances.iter().map(|row| (row.address_id, row.amount)).collect::<Vec<_>>(),
        vec![(kept.id, balance)],
        "a late balance of the deleted {CHAIN} address must not take the Ethereum one down with it"
    );
}

#[tokio::test]
async fn bug_a_row_the_database_never_takes_holds_up_no_other_chain() {
    let config = EngineConfig { retry_delay: Duration::from_hours(1), ..test_util::config() };
    let harness = harness_with(config).await;
    harness.seed_wallet("poisoned").await;
    let lied_to = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let honest = harness.engine.add_address(ChainId::Ethereum, None, None).await.unwrap();

    let sink = test_util::event_sink(&harness.engine);
    let mut unstorable = record(lied_to.id, "beyond any block");
    unstorable.height = TxHeight::Block(u64::MAX);
    sink.emit(WalletEvent::TxDetected(unstorable)).await;
    let update = BalanceUpdate::new(
        honest.id,
        AssetId::Native(ChainId::Ethereum),
        Amount::from_base_units(7),
    );
    sink.emit(WalletEvent::BalanceChanged(update)).await;
    timeout(Duration::from_secs(30), test_util::settled(&harness.engine))
        .await
        .expect("another try could not go better");

    let balances = harness.engine.list_balances().await.unwrap();
    assert_eq!(balances.iter().map(|row| row.address_id).collect::<Vec<_>>(), [honest.id]);
    assert!(harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.is_empty());
}

#[tokio::test]
async fn a_disk_that_fills_up_is_reported_until_rows_are_stored_again() {
    let config = EngineConfig { retry_delay: Duration::from_millis(1), ..test_util::config() };
    let harness = harness_with(config).await;
    harness.seed_wallet("full").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let sink = test_util::event_sink(&harness.engine);
    let mut stale = harness.engine.stale_chains();
    let receive = async || {
        for n in 0..300 {
            sink.emit(WalletEvent::TxDetected(record(added.id, &format!("{n:064}")))).await;
        }
        test_util::settled(&harness.engine).await;
    };

    test_util::set_disk_full(&harness.engine, true).await;
    receive().await;
    let codes: Vec<ErrorCode> = stale.borrow_and_update().iter().map(|chain| chain.code).collect();
    assert_eq!(codes, [ErrorCode::Storage]);
    assert!(harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.is_empty());

    test_util::set_disk_full(&harness.engine, false).await;
    receive().await;
    assert!(stale.borrow_and_update().is_empty());
    assert!(!harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.is_empty());
}

#[tokio::test]
async fn rows_refused_for_what_they_hold_say_nothing_about_the_disk() {
    let harness = harness().await;
    harness.seed_wallet("poisoned").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let mut unstorable = record(added.id, "beyond any block");
    unstorable.height = TxHeight::Block(u64::MAX);
    let sink = test_util::event_sink(&harness.engine);
    sink.emit(WalletEvent::TxDetected(unstorable)).await;
    test_util::settled(&harness.engine).await;
    assert!(harness.engine.stale_chains().borrow().is_empty());
}

#[tokio::test]
async fn who_can_move_an_address_is_listed_with_it_until_the_wallet_locks() {
    let harness = harness().await;
    harness.seed_wallet("shared").await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let sink = test_util::event_sink(&harness.engine);
    let mut controls = harness.engine.address_controls();
    let told = async |control: AddressControl| {
        let update = ControlUpdate { chain: CHAIN, address_id: added.id, control };
        sink.emit(WalletEvent::ControlChanged(update)).await;
        test_util::settled(&harness.engine).await;
        let listed = harness.engine.list_addresses(Some(CHAIN)).await.unwrap();
        let listed = listed.iter().find(|record| record.id == added.id).unwrap().control;
        (listed, controls.has_changed().unwrap())
    };
    assert_eq!(told(AddressControl::Sole).await, (AddressControl::Sole, false));
    assert_eq!(told(AddressControl::Shared).await, (AddressControl::Shared, true));
    assert_eq!(told(AddressControl::Sole).await, (AddressControl::Sole, true));
    assert_eq!(told(AddressControl::Lost).await, (AddressControl::Lost, true));

    assert_eq!(controls.borrow_and_update().len(), 1);
    harness.engine.lock_wallet().await;
    assert!(controls.has_changed().unwrap());
    assert!(controls.borrow().is_empty());
}
