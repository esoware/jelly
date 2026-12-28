use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    ChainId, CoreError, KeyService, ProxySetting, SecretText, SkipReason, WalletColor,
};
use jelly_engine::{PassphraseInput, test_util};
use jelly_keypair::test_util::TEST_PHRASE;
use tokio::time::{pause, sleep};

use crate::common::{Harness, PASSWORD, harness, secret};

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
async fn a_new_wallet_starts_monero_near_the_tip_and_an_imported_one_does_not() {
    const BLOCKS_A_MONTH: u64 = 30 * 720;
    // What monerod's chain can have reached on 1 January 2026, where the test clock stands.
    const TIP: u64 = 3_577_645;
    let harness = harness().await;
    let created = harness.seed_wallet("new").await;
    let heights = &created.wallet.restore_heights;
    assert_eq!(heights.keys().collect::<Vec<_>>(), [&ChainId::Monero]);
    let height = heights[&ChainId::Monero];
    assert!((TIP - 4 * BLOCKS_A_MONTH..TIP - 2 * BLOCKS_A_MONTH).contains(&height), "{height}");
    assert_eq!(listed_restore_heights(&harness, created.wallet.id).await, *heights);
    assert_eq!(harness.builder.last_request().restore_height(ChainId::Monero), height);

    let imported = harness
        .engine
        .import_seed_wallet(
            "imported",
            WalletColor::default(),
            secret(PASSWORD),
            SecretText::new(TEST_PHRASE.to_owned()),
            PassphraseInput::None,
        )
        .await
        .unwrap();
    assert!(imported.restore_heights.is_empty(), "nothing says when its phrase is from");
}

#[tokio::test]
async fn a_restore_height_is_remembered_and_rebuilds_the_adapters() {
    let harness = harness().await;
    let created = harness.seed_wallet("monero").await;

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

async fn read_monero_tip(harness: &Harness) {
    harness.engine.add_address(ChainId::Monero, None, None).await.expect("an address");
    // A pass that began before the address was there reads nothing.
    while test_util::tip_height(&harness.engine, ChainId::Monero).is_none() {
        let passes = test_util::sync_passes(&harness.engine, ChainId::Monero);
        harness.engine.sync_now(Some(ChainId::Monero)).await.expect("the chain is synced");
        test_util::wait_for_pass(&harness.engine, ChainId::Monero, passes).await;
    }
}

#[tokio::test]
async fn bug_a_restore_height_no_block_has_reached_is_refused() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    let created = harness.seed_wallet("monero").await;
    let set = async |height| harness.engine.set_restore_height(ChainId::Monero, height).await;
    let stored = async || listed_restore_heights(&harness, created.wallet.id).await;
    let refused = |outcome: Result<(), CoreError>, wanted: &str| {
        assert!(
            matches!(outcome, Err(CoreError::InvalidInput { ref detail }) if detail == wanted),
            "{outcome:?}"
        );
    };

    // Before a node says how long the chain is, only the clock can tell.
    let birthday = stored().await;
    refused(set(Some(34_000_000)).await, "This block does not exist yet.");
    assert_eq!(stored().await, birthday, "the height in use stays");
    set(Some(3_500_000)).await.unwrap();

    let state = harness.builder.state(ChainId::Monero);
    state.tip.store(3_820_000, Ordering::SeqCst);
    read_monero_tip(&harness).await;
    let builds = harness.builder.builds();
    for height in [3_820_001, 34_000_000] {
        refused(
            set(Some(height)).await,
            "This block does not exist yet. The latest block is 3820000.",
        );
    }
    assert_eq!(stored().await, BTreeMap::from([(ChainId::Monero, 3_500_000)]));
    assert_eq!(harness.builder.builds(), builds, "the scan goes on");
    set(Some(3_820_000)).await.unwrap();
}

#[tokio::test]
async fn a_node_far_behind_does_not_limit_the_restore_height() {
    let harness = harness().await;
    harness.builder.install(&[ChainId::Monero]);
    harness.seed_wallet("monero").await;
    harness.builder.state(ChainId::Monero).tip.store(1_000_000, Ordering::SeqCst);
    read_monero_tip(&harness).await;
    harness.engine.set_restore_height(ChainId::Monero, Some(3_000_000)).await.unwrap();
}

#[tokio::test]
async fn a_restore_date_is_kept_as_a_height_from_before_it() {
    const MARCH_2024: i64 = 1_709_251_200;
    const BLOCK_THEN: u64 = 3_095_000;
    let harness = harness().await;
    let created = harness.seed_wallet("monero").await;
    harness.engine.set_restore_date(ChainId::Monero, MARCH_2024).await.unwrap();
    let height = listed_restore_heights(&harness, created.wallet.id).await[&ChainId::Monero];
    assert!((BLOCK_THEN - 70_000..BLOCK_THEN - 60_000).contains(&height), "{height}");

    let future = harness.engine.set_restore_date(ChainId::Monero, 2_000_000_000).await;
    assert!(
        matches!(future, Err(CoreError::InvalidInput { ref detail })
            if detail == "Enter a date that has passed."),
        "{future:?}"
    );
    let unscanned = harness.engine.set_restore_date(ChainId::Bitcoin, MARCH_2024).await;
    assert!(matches!(unscanned, Err(CoreError::Unsupported(_))), "{unscanned:?}");
    let stored = listed_restore_heights(&harness, created.wallet.id).await;
    assert_eq!(stored, BTreeMap::from([(ChainId::Monero, height)]));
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
        harness.engine.endpoints_changed();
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
