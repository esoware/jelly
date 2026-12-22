use std::time::Duration;

use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CursorBytes, CursorScope,
    CursorStore as _, ScanStream, ScriptKind, TokenId, TxDirection, TxRecord, WalletEvent,
    test_util::{FakeEventSink, assert_refused},
};
use jelly_ton::Method;
use serde_json::{Value, json};
use tonlib_core::types::TonAddress;

use super::common::{
    Node, SECRET, USDT_OWNER, USDT_SECRET, USDT_WALLET, ZERO_HASH, history_watched, replay_usdt,
    watched, watched_as,
};

fn usdt_balances(events: &FakeEventSink) -> Vec<u128> {
    events
        .drain()
        .into_iter()
        .filter_map(|event| {
            if let WalletEvent::BalanceChanged(balance) = event
                && balance.asset == AssetId::Token(TokenId::UsdtJetton.into())
            {
                Some(balance.balance.base_units())
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn an_account_without_history_syncs_its_balances_and_reads_no_history() {
    let node = Node::new();
    node.state.lock().account_status = String::from("uninitialized");
    let adapter = node.adapter().await;
    let events = FakeEventSink::new();
    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(progress.is_history_complete);
    assert_eq!(progress.tip_height, Some(100));
    let drained = events.drain();
    assert!(drained.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(balance) if balance.balance.base_units() == 5_000_000_000)));
    for token in [TokenId::EnaJetton, TokenId::UsdtJetton, TokenId::XautJetton] {
        assert!(
            drained.iter().any(|event| matches!(event, WalletEvent::BalanceChanged(balance)
                if balance.asset == AssetId::Token(token.into()) && balance.balance.is_zero())),
            "an undeployed jetton wallet reads as zero"
        );
    }
    assert_eq!(node.count(Method::GetTransactions), 0);
}

#[tokio::test]
async fn jetton_wallets_are_resolved_once_and_read_only_when_they_change() {
    let node = Node::new();
    node.state.lock().jetton(TokenId::UsdtJetton).wallet =
        TonAddress::from_base64_url(USDT_WALLET).unwrap();
    let adapter = node.adapter().await;
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(node.count(Method::RunGet), 3, "one get_wallet_address per registry master");
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/usdt_wallet.json")).unwrap();
    {
        let mut state = node.state.lock();
        let jetton = state.jetton(TokenId::UsdtJetton);
        jetton.status = String::from("active");
        jetton.balance = 42;
        jetton.position = rows[0]["transaction_id"].clone();
        jetton.pages.push_back(json!(rows));
    }
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(node.count(Method::RunGet), 4, "a changed jetton wallet is read once");
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(node.count(Method::RunGet), 4, "an unchanged one is not read again");
    assert_eq!(usdt_balances(&events), [0, 42, 42]);
}

#[tokio::test]
async fn a_failed_jetton_lookup_holds_back_only_the_history_of_its_address() {
    let node = Node::new();
    let xaut = node.state.lock().jettons.remove(1);
    assert_eq!(xaut.token, TokenId::XautJetton.into());
    let adapter = node.adapter().await;
    let mut other = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    other.id = 2;
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    let events = FakeEventSink::new();

    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();

    assert!(!progress.is_history_complete);
    let gram_balances: Vec<i64> = events
        .drain()
        .into_iter()
        .filter_map(|event| {
            if let WalletEvent::BalanceChanged(balance) = event
                && balance.asset == AssetId::Native(ChainId::Ton)
            {
                Some(balance.address_id)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(gram_balances, [1, 2], "a later address still syncs");
    assert_eq!(node.count(Method::GetTransactions), 0, "no wallet walk without every jetton");

    node.state.lock().jettons.insert(1, xaut);
    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(progress.is_history_complete);
}

#[tokio::test]
async fn each_pass_starts_one_address_further_on() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut other = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    other.id = 2;
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    for order in [[1, 2], [2, 1], [1, 2]] {
        let events = FakeEventSink::new();
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
        let reached: Vec<i64> = events
            .drain()
            .into_iter()
            .filter_map(|event| {
                if let WalletEvent::BalanceChanged(update) = event
                    && update.asset == AssetId::Native(ChainId::Ton)
                {
                    Some(update.address_id)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(reached, order);
    }
}

#[tokio::test]
async fn a_frozen_jetton_wallet_keeps_its_verified_balance() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        let jetton = state.jetton(TokenId::UsdtJetton);
        jetton.status = String::from("active");
        jetton.balance = 42;
    }
    let adapter = node.adapter().await;
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    events.drain();
    node.state.lock().jetton(TokenId::UsdtJetton).status = String::from("frozen");
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(usdt_balances(&events), [42]);
}

#[tokio::test]
async fn paginated_history_resumes_from_linked_cells_without_skipping_transactions() {
    let node = Node::new();
    let adapter = node.adapter_watching(history_watched()).await;
    let rows: Vec<Value> = serde_json::from_str(include_str!("../fixtures/history.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.position = rows[0]["transaction_id"].clone();
        state.pages.push_back(json!([&rows[0]]));
        state.pages.push_back(json!([&rows[1]]));
    }
    let cursor = json!({
        "version": 2,
        "wallet": {"latest_lt": 50_377_299_000_002u64, "head_lt": 0, "stop_lt": 0, "next": null},
        "jettons": [],
        "returns": {"sends": [], "orphans": []},
    });
    node.cursors
        .advance(
            CursorScope::Address(1),
            ScanStream::TonTransactions,
            CursorBytes::new(serde_json::to_vec(&cursor).unwrap()),
        )
        .await
        .unwrap();
    let events = FakeEventSink::new();
    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(progress.is_history_complete);
    assert_eq!(events.records().len(), 2);
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(events.records().is_empty());
}

#[tokio::test]
async fn a_wallets_jetton_activity_is_read_from_both_histories() {
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    assert_eq!(watched.address.value(), USDT_OWNER);
    let node = Node::new();
    replay_usdt(&node, TokenId::UsdtJetton);
    let adapter = node.adapter_watching(watched).await;
    let events = FakeEventSink::new();
    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();
    assert!(progress.is_history_complete);
    let read = events.records();
    let usdt = AssetId::Token(TokenId::UsdtJetton.into());
    let gram: Vec<&TxRecord> =
        read.iter().filter(|record| record.asset == AssetId::Native(ChainId::Ton)).collect();
    assert_eq!(gram.len(), 1, "only the funding is a Gram record: {gram:?}");
    assert_eq!(gram[0].amount.base_units(), 220_000_000);
    let sent: Vec<(u128, u128)> = read
        .iter()
        .filter(|record| record.asset == usdt && record.direction == TxDirection::Outgoing)
        .map(|record| (record.amount.base_units(), record.fee.unwrap().base_units()))
        .collect();
    assert_eq!(sent, [(110_000, 7_458_233), (120_000, 16_191_619)]);
    let arrived: Vec<u128> = read
        .iter()
        .filter(|record| record.asset == usdt && record.direction == TxDirection::Incoming)
        .map(|record| record.amount.base_units())
        .collect();
    assert_eq!(arrived, [230_000]);
    adapter.sync(node.clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();
    assert!(events.records().is_empty(), "a second pass reads nothing new");
}

#[tokio::test]
async fn jetton_balances_do_not_wait_for_a_long_wallet_history() {
    let node = Node::new();
    replay_usdt(&node, TokenId::UsdtJetton);
    {
        let mut state = node.state.lock();
        let page = state.pages.pop_front().unwrap();
        state.pages = page.as_array().unwrap().iter().map(|row| json!([row])).collect();
        state.jetton(TokenId::UsdtJetton).balance = 42;
    }
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    for is_read in [false, true] {
        let events = FakeEventSink::new();
        let progress =
            adapter.sync(node.clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();
        assert_eq!(progress.is_history_complete, is_read);
        assert_eq!(usdt_balances(&events), [42]);
    }
}

#[tokio::test]
async fn missing_history_pages_are_errors_not_completed_scans() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.position = json!({"lt":"1000","hash":ZERO_HASH});
        state.pages.push_back(json!([]));
    }
    let adapter = node.adapter().await;
    let events = FakeEventSink::new();
    let error =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
}

#[tokio::test]
async fn watched_keys_must_derive_the_source_address() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut address = watched();
    address.pubkey = Some([9; 32]);
    assert_refused(
        &adapter.set_watch_set(&[address]).await.unwrap_err(),
        "The TON source address does not match its wallet key.",
    );
    for script in [ScriptKind::TonV4r2, ScriptKind::TonV3r2] {
        adapter.set_watch_set(&[watched_as(SECRET, script)]).await.unwrap();
    }
}
