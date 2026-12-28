use std::time::Duration;

use jelly_core::{ChainId, ChainSyncProgress, PassphrasePolicy, WalletColor};
use jelly_store::{ChainStateRow, NewWallet, Store, StoreError, WalletRow};

use crate::common;

async fn only_state(store: &Store, wallet_id: i64) -> ChainStateRow {
    let states = store.list_chain_states(wallet_id).await.expect("the chain states load");
    let [state] = <[ChainStateRow; 1]>::try_from(states)
        .unwrap_or_else(|states| panic!("expected one chain state, got {states:?}"));
    state
}

#[tokio::test]
async fn a_new_wallet_comes_back_with_its_settings() {
    let harness = common::harness().await;
    let created = harness
        .store
        .insert_wallet(NewWallet {
            color: WalletColor::parse("#a855f7").unwrap(),
            passphrase_policy: PassphrasePolicy::Prompt,
            ..common::new_wallet("main")
        })
        .await
        .unwrap();

    assert_eq!(created.name, "main");
    assert_eq!(created.color.as_str(), "#a855f7");
    assert_eq!(harness.store.get_wallet(created.id).await.unwrap(), created);

    let settings = harness.store.get_wallet_settings(created.id).await.unwrap();
    assert_eq!(settings.passphrase_policy, PassphrasePolicy::Prompt);
}

#[tokio::test]
async fn wallets_list_in_creation_order() {
    let harness = common::harness().await;
    common::wallet(&harness.store, "first").await;
    common::wallet(&harness.store, "second").await;
    let names: Vec<String> =
        harness.store.list_wallets().await.unwrap().into_iter().map(|row| row.name).collect();
    assert_eq!(names, vec![String::from("first"), String::from("second")]);
}

#[tokio::test]
async fn editing_a_wallet_leaves_its_creation_time_alone() {
    let harness = common::harness().await;
    let created = common::wallet(&harness.store, "old").await;
    harness.clock.advance(Duration::from_secs(60));

    let color = WalletColor::parse("#a855f7").unwrap();
    let edited =
        harness.store.update_wallet(created.id, String::from("new"), color.clone()).await.unwrap();
    assert_eq!(edited, WalletRow { name: String::from("new"), color, ..created });
    assert_eq!(harness.store.get_wallet(created.id).await.unwrap(), edited);
}

#[tokio::test]
async fn a_missing_wallet_is_not_found_rather_than_a_database_failure() {
    let harness = common::harness().await;
    let error = harness.store.get_wallet(404).await.expect_err("no such wallet");
    assert!(matches!(error, StoreError::NotFound { entity: "wallet", .. }), "{error:?}");

    let error = harness.store.delete_wallet(404).await.expect_err("no such wallet");
    assert!(matches!(error, StoreError::NotFound { entity: "wallet", .. }), "{error:?}");

    let error = harness
        .store
        .update_wallet(404, String::from("x"), WalletColor::default())
        .await
        .expect_err("no such wallet");
    assert!(matches!(error, StoreError::NotFound { entity: "wallet", .. }), "{error:?}");
}

#[tokio::test]
async fn deleting_a_wallet_takes_its_addresses_with_it() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "doomed").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qaddress").await;

    harness.store.delete_wallet(wallet.id).await.unwrap();

    let error = harness.store.get_address(address.id).await.expect_err("cascaded");
    assert!(matches!(error, StoreError::NotFound { entity: "address", .. }), "{error:?}");
}

#[tokio::test]
async fn wallet_settings_go_with_their_wallet() {
    let harness = common::harness().await;
    let created = common::wallet(&harness.store, "fixed").await;
    harness.store.get_wallet_settings(created.id).await.unwrap();

    harness.store.delete_wallet(created.id).await.unwrap();
    let error = harness.store.get_wallet_settings(created.id).await.expect_err("cascaded");
    assert!(matches!(error, StoreError::NotFound { entity: "wallet settings", .. }), "{error:?}");
}

#[tokio::test]
async fn each_chain_setting_leaves_the_others_alone() {
    const CHAIN: ChainId = ChainId::Monero;
    let harness = common::harness().await;
    let store = &harness.store;
    let id = common::wallet(store, "chains").await.id;
    let mut expected = ChainStateRow {
        chain: CHAIN,
        enabled: true,
        poll_secs: Some(30),
        restore_height: None,
        tip_height: None,
        is_history_complete: false,
    };
    store.set_poll_secs(id, CHAIN, Some(30)).await.unwrap();
    assert_eq!(only_state(store, id).await, expected, "a new row starts from the defaults");

    store.set_chain_progress(id, ChainSyncProgress::at_tip(CHAIN, 2_999_999, true)).await.unwrap();
    expected = ChainStateRow { tip_height: Some(2_999_999), is_history_complete: true, ..expected };
    assert_eq!(only_state(store, id).await, expected);
    store.set_restore_height(id, CHAIN, Some(3_000_000)).await.unwrap();
    expected.restore_height = Some(3_000_000);
    assert_eq!(only_state(store, id).await, expected);
    store.set_chain_enabled(id, CHAIN, false).await.unwrap();
    expected.enabled = false;
    assert_eq!(only_state(store, id).await, expected);

    store.set_poll_secs(id, CHAIN, None).await.unwrap();
    store.set_restore_height(id, CHAIN, None).await.unwrap();
    expected = ChainStateRow { poll_secs: None, restore_height: None, ..expected };
    assert_eq!(only_state(store, id).await, expected);
}

#[tokio::test]
async fn progress_without_a_tip_keeps_the_last_one() {
    let harness = common::harness().await;
    let id = common::wallet(&harness.store, "tips").await.id;
    let seen = ChainSyncProgress::at_tip(ChainId::Bitcoin, 900_000, false);
    let unseen = ChainSyncProgress { tip_height: None, is_history_complete: true, ..seen };
    for progress in [seen, unseen] {
        harness.store.set_chain_progress(id, progress).await.unwrap();
    }
    let state = only_state(&harness.store, id).await;
    assert_eq!((state.tip_height, state.is_history_complete), (Some(900_000), true));
}

#[tokio::test]
async fn chain_state_under_a_wallet_that_is_not_there_is_refused() {
    let harness = common::harness().await;
    let store = &harness.store;
    let progress = ChainSyncProgress::at_tip(ChainId::Bitcoin, 900_000, true);
    for outcome in [
        store.set_chain_enabled(404, ChainId::Bitcoin, true).await,
        store.set_poll_secs(404, ChainId::Bitcoin, Some(30)).await,
        store.set_restore_height(404, ChainId::Bitcoin, Some(1)).await,
        store.set_chain_progress(404, progress).await,
    ] {
        let error = outcome.expect_err("no such wallet");
        assert!(matches!(error, StoreError::NotFound { entity: "wallet", .. }), "{error:?}");
    }
}

#[tokio::test]
async fn chain_states_list_for_one_wallet_only() {
    let harness = common::harness().await;
    let mine = common::wallet(&harness.store, "mine").await;
    let other = common::wallet(&harness.store, "other").await;
    for chain in [ChainId::Bitcoin, ChainId::Solana] {
        harness.store.set_chain_enabled(mine.id, chain, true).await.unwrap();
    }
    harness.store.set_chain_enabled(other.id, ChainId::Tron, true).await.unwrap();

    let chains: Vec<ChainId> = harness
        .store
        .list_chain_states(mine.id)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.chain)
        .collect();
    assert_eq!(chains, vec![ChainId::Bitcoin, ChainId::Solana]);
}
