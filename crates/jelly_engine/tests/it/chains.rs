use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainId, CoreError, KeyService, ProxySetting, SecretText, SkipReason,
    test_util::TxRequestBuilder,
};
use jelly_engine::test_util;
use tokio::time::{pause, sleep, timeout};

use crate::common::{Harness, PASSWORD, add_synced_address, harness, secret};

const CHAIN: ChainId = ChainId::Bitcoin;

#[tokio::test]
async fn a_rebuild_publishes_one_generation() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;

    let builds = harness.builder.builds();
    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    assert_eq!(harness.engine.sync_now(None).await.unwrap(), vec![CHAIN]);
    assert_eq!(harness.builder.builds(), builds + 1);

    let request = harness.builder.last_request();
    assert!(request.chains.contains(&CHAIN));
    assert!(request.account_key(ChainId::Monero).is_some(), "a seed wallet has a monero account");
}

#[tokio::test]
async fn only_the_chains_the_builder_built_are_synced() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN, ChainId::Solana, ChainId::Monero]);
    harness.builder.skip(ChainId::Solana, SkipReason::NoEndpoints);
    harness.builder.skip(ChainId::Monero, SkipReason::NoKeys);
    harness.seed_wallet("chains").await;

    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    assert_eq!(harness.engine.sync_now(None).await.unwrap(), vec![CHAIN]);

    let refused = harness.engine.sync_now(Some(ChainId::Solana)).await;
    assert!(
        matches!(
            refused,
            Err(CoreError::NoAdapter {
                chain: ChainId::Solana,
                reason: Some(SkipReason::NoEndpoints)
            })
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn disabling_a_chain_takes_its_adapter_out_of_the_set() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    assert!(harness.engine.list_enabled_chains().await.unwrap().contains(&CHAIN));

    harness.engine.set_chain_enabled(CHAIN, false).await.unwrap();
    assert!(!harness.engine.list_enabled_chains().await.unwrap().contains(&CHAIN));

    let refused = harness.engine.sync_now(Some(CHAIN)).await;
    assert!(
        matches!(refused, Err(CoreError::NoAdapter { chain: CHAIN, reason: None })),
        "{refused:?}"
    );

    harness.engine.set_chain_enabled(CHAIN, true).await.unwrap();
    assert_eq!(harness.engine.sync_now(Some(CHAIN)).await.unwrap(), vec![CHAIN]);
}

#[tokio::test]
async fn a_chain_without_an_adapter_is_built_when_another_one_changes() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    harness.builder.install(&[CHAIN, ChainId::Solana]);
    harness.engine.set_restore_height(ChainId::Monero, Some(3_000_000)).await.unwrap();
    test_util::adapter(&harness.engine, ChainId::Solana).unwrap();
    assert_eq!(harness.engine.sync_now(None).await.unwrap(), vec![CHAIN, ChainId::Solana]);
}

#[tokio::test]
async fn locking_retires_the_generation() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    let weak = harness.builder.weak(CHAIN);
    assert!(weak.upgrade().is_some(), "the fixture never built an adapter");

    harness.engine.lock_wallet().await;
    assert!(weak.upgrade().is_none(), "a key-bearing adapter outlived its session");
    assert!(matches!(
        test_util::adapter(&harness.engine, CHAIN),
        Err(CoreError::NoAdapter { reason: None, .. })
    ));
}

#[tokio::test]
async fn a_rebuild_that_outlives_its_session_publishes_nothing() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;

    harness.builder.hold_next_build();
    let engine = harness.engine.clone();
    let rebuilding = tokio::spawn(async move { test_util::rebuild_adapters(&engine).await });
    harness.builder.build_started().await;
    harness.engine.lock_wallet().await;
    harness.builder.release();

    let outcome = rebuilding.await.unwrap();
    assert!(matches!(outcome, Err(CoreError::Locked)), "{outcome:?}");
    assert!(matches!(
        test_util::adapter(&harness.engine, CHAIN),
        Err(CoreError::NoAdapter { reason: None, .. })
    ));
    assert!(
        harness.builder.weak(CHAIN).upgrade().is_none(),
        "a key-bearing adapter outlived the session it was built for"
    );
}

#[tokio::test]
async fn a_poll_interval_change_keeps_the_adapters() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    let builds = harness.builder.builds();
    let weak = harness.builder.weak(CHAIN);

    harness.engine.set_poll_interval(CHAIN, Some(5)).await.unwrap();
    assert_eq!(harness.builder.builds(), builds, "the adapters were rebuilt");
    assert!(weak.upgrade().is_some(), "the adapter survived");
    assert_eq!(harness.engine.sync_now(Some(CHAIN)).await.unwrap(), vec![CHAIN]);

    harness.engine.set_poll_interval(CHAIN, None).await.unwrap();
    assert_eq!(harness.builder.builds(), builds);
}

#[tokio::test]
async fn a_poll_interval_is_listed_with_its_wallet() {
    let harness = harness().await;
    harness.seed_wallet("chains").await;

    harness.engine.set_poll_interval(CHAIN, Some(5)).await.unwrap();
    let wallets = harness.engine.list_wallets().await.unwrap();
    assert_eq!(wallets[0].poll_secs, BTreeMap::from([(CHAIN, 5)]));

    harness.engine.set_poll_interval(CHAIN, None).await.unwrap();
    let wallets = harness.engine.list_wallets().await.unwrap();
    assert!(wallets[0].poll_secs.is_empty());
}

#[tokio::test]
async fn a_poll_interval_of_zero_is_refused_as_invalid_input() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;

    let refused = harness.engine.set_poll_interval(CHAIN, Some(0)).await;
    assert!(
        matches!(&refused, Err(CoreError::InvalidInput { detail })
            if detail == "Enter at least one second."),
        "{refused:?}"
    );
    harness.engine.set_poll_interval(CHAIN, Some(1)).await.unwrap();
}

async fn listed_restore_heights(harness: &Harness, wallet_id: i64) -> BTreeMap<ChainId, u64> {
    let wallets = harness.engine.list_wallets().await.expect("the wallets are listed");
    let wallet = wallets.into_iter().find(|wallet| wallet.id == wallet_id);
    wallet.expect("the wallet is listed").restore_heights
}

#[tokio::test]
async fn a_restore_height_is_remembered_and_rebuilds_the_adapters() {
    let harness = harness().await;
    let created = harness.seed_wallet("monero").await;
    assert!(created.wallet.restore_heights.is_empty());

    harness.engine.set_restore_height(ChainId::Monero, Some(3_000_000)).await.unwrap();
    let heights = listed_restore_heights(&harness, created.wallet.id).await;
    assert_eq!(heights, BTreeMap::from([(ChainId::Monero, 3_000_000)]));
    let request = harness.builder.last_request();
    assert_eq!(request.restore_height(ChainId::Monero), 3_000_000);

    harness.engine.set_restore_height(ChainId::Monero, None).await.unwrap();
    let heights = listed_restore_heights(&harness, created.wallet.id).await;
    assert!(heights.is_empty());
    let request = harness.builder.last_request();
    assert_eq!(request.restore_height(ChainId::Monero), 0);
}

#[tokio::test]
async fn a_rebuild_carries_the_stored_proxy_and_api_keys() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    let request = harness.builder.last_request();
    assert_eq!(request.proxy, None);
    request.with_api_key(KeyService::Etherscan, |key| assert_eq!(key, None));
    request.with_api_key(KeyService::TronGrid, |key| assert_eq!(key, None));

    harness.engine.set_proxy(Some(ProxySetting::System)).await.unwrap();
    harness
        .engine
        .set_etherscan_api_key(Some(SecretText::new("etherscan-key".to_owned())))
        .await
        .unwrap();
    harness
        .engine
        .set_trongrid_api_key(Some(SecretText::new("trongrid-key".to_owned())))
        .await
        .unwrap();
    test_util::rebuild_adapters(&harness.engine).await.unwrap();

    let request = harness.builder.last_request();
    assert_eq!(request.proxy, Some(ProxySetting::System));
    request.with_api_key(KeyService::Etherscan, |key| assert_eq!(key, Some("etherscan-key")));
    request.with_api_key(KeyService::TronGrid, |key| assert_eq!(key, Some("trongrid-key")));
}

#[tokio::test]
async fn endpoint_edits_are_debounced_into_one_rebuild() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    let builds = harness.builder.builds();
    pause();

    for _ in 0..5 {
        harness.engine.endpoints_changed(&[CHAIN]);
    }
    harness.builder.builds_reach(builds + 1).await;
    // Any extra rebuild would have run by now.
    sleep(Duration::from_millis(500)).await;
    assert_eq!(harness.builder.builds(), builds + 1);
}

#[tokio::test]
async fn bug_a_poll_interval_saved_during_a_rebuild_takes_effect() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;

    harness.builder.hold_next_build();
    let engine = harness.engine.clone();
    let rebuilding = tokio::spawn(async move { test_util::rebuild_adapters(&engine).await });
    harness.builder.build_started().await;
    harness.engine.set_poll_interval(CHAIN, Some(1)).await.unwrap();
    harness.builder.release();
    rebuilding.await.unwrap().unwrap();

    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    pause();
    sleep(Duration::from_secs(20)).await;
    let ran = test_util::sync_passes(&harness.engine, CHAIN) - passes;
    assert!(
        ran >= 10,
        "a chain polled every second must run about 20 passes in 20 seconds, not {ran}"
    );
}

#[tokio::test]
async fn bug_an_endpoint_edit_leaves_the_other_chains_alone() {
    const EDITED: ChainId = ChainId::Solana;
    let harness = harness().await;
    harness.builder.install(&[CHAIN, EDITED]);
    harness.seed_wallet("chains").await;
    for chain in [CHAIN, EDITED] {
        test_util::wait_for_pass(&harness.engine, chain, 0).await;
    }
    let from = add_synced_address(&harness, CHAIN).await.id;
    let (kept, replaced) = (harness.builder.weak(CHAIN), harness.builder.weak(EDITED));
    let to = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    let amount = Amount::from_base_units(10_000);
    let request = TxRequestBuilder::new(from, to, AssetId::Native(CHAIN), amount).build();
    let prepared = harness.engine.prepare_tx(request).await.unwrap();
    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    let builds = harness.builder.builds();

    harness.engine.endpoints_changed(&[EDITED]);
    harness.builder.builds_reach(builds + 1).await;
    let rebuilt = harness.builder.last_request().chains;
    assert!(rebuilt.contains(&EDITED) && !rebuilt.contains(&CHAIN), "{rebuilt:?}");
    while replaced.upgrade().is_some() {
        sleep(Duration::from_millis(1)).await;
    }
    assert!(kept.upgrade().is_some());
    assert_eq!(test_util::sync_passes(&harness.engine, CHAIN), passes);
    harness
        .engine
        .submit_tx(prepared.id, secret(PASSWORD), prepared.preview_digest)
        .await
        .expect("the review outlives an edit on another chain");
}

#[tokio::test]
async fn bug_a_new_poll_interval_lets_the_running_pass_finish() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    add_synced_address(&harness, CHAIN).await;
    let state = harness.builder.state(CHAIN);
    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    let started = state.sync_starts() + 1;
    state.should_park_sync.store(true, Ordering::SeqCst);
    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    state.sync_starts_reach(started).await;

    for poll_secs in [40, 50, 1] {
        harness.engine.set_poll_interval(CHAIN, Some(poll_secs)).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    assert_eq!(state.sync_starts(), started, "the pass goes on, and nothing runs beside it");
    state.should_park_sync.store(false, Ordering::SeqCst);
    state.unpark.notify_one();
    test_util::wait_for_pass(&harness.engine, CHAIN, passes).await;

    pause();
    sleep(Duration::from_secs(20)).await;
    let ran = test_util::sync_passes(&harness.engine, CHAIN) - passes;
    assert!(ran >= 10, "one second between passes makes about 20 in 20 seconds, not {ran}");
}

#[tokio::test]
async fn a_new_poll_interval_wakes_a_chain_that_waits_out_the_old_one() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("chains").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    harness.engine.set_poll_interval(CHAIN, Some(86_400)).await.unwrap();
    let passes = test_util::sync_passes(&harness.engine, CHAIN);
    harness.engine.set_poll_interval(CHAIN, Some(1)).await.unwrap();
    pause();
    let next = test_util::wait_for_pass(&harness.engine, CHAIN, passes);
    timeout(Duration::from_secs(5), next).await.expect("the day is over early");
}
