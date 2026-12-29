use std::collections::BTreeMap;
use std::time::Duration;

use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CursorBytes, CursorScope,
    CursorStore as _, CustomToken, Deadline, ScanStream, ScriptKind, Token, TokenId, TxDirection,
    TxRecord, WalletEvent, WatchedAddress,
    test_util::{FakeEventSink, assert_refused, balances},
};
use jelly_net::NetError;
use jelly_ton::{Method, TonError};
use serde_json::{Value, json};
use tonlib_core::types::TonAddress;

use super::common::{
    ADDED_SEED, FakeJetton, Node, USDT_OWNER, USDT_SECRET, ZERO_HASH, history_watched, key,
    replay_usdt, request, three_passes, watched, watched_as,
};

fn balances_of(events: &FakeEventSink, token: impl Into<Token>) -> Vec<u128> {
    let wanted = AssetId::Token(token.into());
    balances(&events.drain())
        .into_iter()
        .filter(|(_, asset, _)| *asset == wanted)
        .map(|(_, _, balance)| balance.base_units())
        .collect()
}

fn usdt_balances(events: &FakeEventSink) -> Vec<u128> {
    balances_of(events, TokenId::UsdtJetton)
}

/// A jetton the user added.
fn added() -> CustomToken {
    let master = TonAddress::new(0, [5; 32].into()).to_base64_url();
    CustomToken::new(ChainId::Ton, &master, 9).expect("a spelled master")
}

/// The addresses a pass reached, in order.
fn gram_address_ids(events: &FakeEventSink) -> Vec<i64> {
    balances(&events.drain())
        .into_iter()
        .filter(|(_, asset, _)| *asset == AssetId::Native(ChainId::Ton))
        .map(|(address_id, _, _)| address_id)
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
async fn listed_jetton_wallets_are_never_asked_for_and_read_only_when_they_change() {
    let node = Node::new();
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let events = FakeEventSink::new();
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(node.count(Method::RunGet), 0, "Jelly works out where they are");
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
    assert_eq!(node.count(Method::RunGet), 1, "a changed jetton wallet is read once");
    adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(node.count(Method::RunGet), 1, "an unchanged one is not read again");
    assert_eq!(usdt_balances(&events), [0, 42, 42]);
}

#[tokio::test]
async fn a_failed_jetton_lookup_holds_back_only_the_history_of_its_address() {
    let node = Node::new();
    let master = TonAddress::from_base64_url(added().contract()).unwrap();
    {
        let mut state = node.state.lock();
        state.jettons.push(FakeJetton::new(added().into(), ADDED_SEED));
        // No endpoint takes a call to it.
        let unreachable = || NetError::NoneReady { chain: ChainId::Ton, operation: "call" }.into();
        state.failures = vec![(master, unreachable)];
    }
    let adapter = node.adapter_carrying(&[added()], watched()).await;
    let mut other = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    other.id = 2;
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    let events = FakeEventSink::new();

    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();

    assert!(!progress.is_history_complete);
    assert_eq!(gram_address_ids(&events), [1, 2], "a later address still syncs");
    assert_eq!(node.count(Method::GetTransactions), 0, "no wallet walk without every jetton");

    node.state.lock().failures.clear();
    let progress =
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(progress.is_history_complete);
}

#[tokio::test]
async fn bug_every_balance_is_read_before_a_history_and_what_a_pass_left_out_goes_first() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut addresses = Vec::new();
    for id in 2..=4u8 {
        let other = watched_as(&hex::encode([id; 32]), ScriptKind::TonV5r1);
        addresses.push(WatchedAddress { id: id.into(), ..other });
    }
    addresses.push(watched());
    adapter.set_watch_set(&addresses).await.unwrap();
    node.state.lock().call_secs = 1;
    let mut orders = Vec::new();
    for pass in 0..3 {
        if pass == 2 {
            let tx = adapter.build_tx(&request()).await.unwrap();
            let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
            adapter.broadcast(&signed).await.unwrap();
        }
        // The four accounts, and the three jetton wallets of two of them.
        let deadline = node.clock.deadline_in(Duration::from_secs(10));
        let events = FakeEventSink::new();
        adapter.sync(deadline, &events).await.unwrap();
        orders.push(gram_address_ids(&events));
    }
    let after_a_payment = [1, 2, 3, 4];
    assert_eq!(orders, [[2, 3, 4, 1], [4, 1, 2, 3], after_a_payment]);
}

#[tokio::test]
async fn bug_an_account_the_node_cannot_read_leaves_the_other_addresses_alone() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let other = WatchedAddress { id: 2, ..watched_as(USDT_SECRET, ScriptKind::TonV5r1) };
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    let unread = TonAddress::from_base64_url(watched().address.value()).unwrap();
    let down = || NetError::NoneReady { chain: ChainId::Ton, operation: "call" }.into();
    // Without an answer the pass ends there, and the next one begins with the other address. Four
    // are its Gram and the listed jettons.
    for (failure, balance_count) in
        [(down as fn() -> TonError, 0), (down, 4), (|| TonError::Protocol, 4)]
    {
        node.state.lock().failures = vec![(unread.clone(), failure)];
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.expect_err("one address is unread");
        assert_eq!(balances(&events.drain()).len(), balance_count);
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
        "version": 3,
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
}

#[tokio::test]
async fn history_no_endpoint_could_serve_is_read_once_one_can_and_adds_up() {
    let node = Node::new();
    replay_usdt(&node, TokenId::UsdtJetton);
    let page = node.state.lock().pages.pop_front().unwrap();
    let rows = page.as_array().unwrap();
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let events = FakeEventSink::new();
    // The newest row is the excess of the send below it.
    for (row, is_served) in [(&rows[1], false), (&rows[0], false), (&rows[0], true)] {
        {
            let mut state = node.state.lock();
            state.position = row["transaction_id"].clone();
            if is_served {
                state.oldest_lt = 0;
                state.pages = [json!(rows[2..])].into();
            } else {
                state.oldest_lt =
                    rows[1]["transaction_id"]["lt"].as_str().unwrap().parse().unwrap();
                state.pages = [json!([row])].into();
            }
        }
        let outcome = adapter.sync(Deadline::NEVER, &events).await;
        assert_eq!(outcome.is_ok_and(|progress| progress.is_history_complete), is_served);
    }
    let usdt = AssetId::Token(TokenId::UsdtJetton.into());
    let mut fees = BTreeMap::new();
    for record in events.records() {
        if record.asset == usdt && record.direction == TxDirection::Outgoing {
            fees.insert(record.amount.base_units(), record.fee.unwrap().base_units());
        }
    }
    assert_eq!(fees, [(110_000, 7_458_233), (120_000, 16_191_619)].into());
}

#[tokio::test]
async fn the_wallet_of_an_added_jetton_is_asked_for_again_after_a_restart() {
    // One node made up the active one.
    for status in ["uninitialized", "active"] {
        let node = Node::new();
        node.state.lock().jettons.push(FakeJetton::new(added().into(), 7));
        node.state.lock().jetton(added()).status = String::from(status);
        let adapter = node.adapter_carrying(&[added()], watched()).await;
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        {
            let mut state = node.state.lock();
            let jetton = state.jetton(added());
            jetton.wallet = TonAddress::new(0, [ADDED_SEED; 32].into());
            jetton.status = String::from("active");
            jetton.balance = 42;
        }
        let events = FakeEventSink::new();
        let adapter = node.adapter_carrying(&[added()], watched()).await;
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        assert_eq!(balances_of(&events, added()), [42]);
    }
}

#[tokio::test]
async fn bug_a_history_page_the_node_cannot_serve_does_not_hide_the_jetton_balances() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.position = json!({"lt":"1000","hash":ZERO_HASH});
        state.oldest_lt = 2_000;
        let jetton = state.jetton(TokenId::UsdtJetton);
        jetton.status = String::from("active");
        jetton.balance = 42;
    }
    let adapter = node.adapter().await;
    let events = FakeEventSink::new();
    let outcomes = three_passes(&adapter, &events).await;
    assert!(
        usdt_balances(&events).contains(&42),
        "the balances don't wait for the history: {outcomes:?}"
    );
}

#[tokio::test]
async fn bug_a_page_the_node_no_longer_holds_does_not_hold_back_newer_history() {
    let node = Node::new();
    let adapter = node.adapter_watching(history_watched()).await;
    let rows: Vec<Value> = serde_json::from_str(include_str!("../fixtures/history.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.position = rows[1]["transaction_id"].clone();
        state.oldest_lt = state.position["lt"].as_str().unwrap().parse().unwrap();
        state.pages = [json!([rows[1]])].into();
    }
    let _ = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    {
        let mut state = node.state.lock();
        state.position = rows[0]["transaction_id"].clone();
        state.pages = vec![json!(rows[..2]); 9].into();
    }
    let events = FakeEventSink::new();
    let outcomes = three_passes(&adapter, &events).await;
    assert!(
        events.records().iter().any(|record| record.amount.base_units() == 1_490_072_745),
        "only the older history waits for a node that holds it: {outcomes:?}"
    );
}

#[tokio::test]
async fn bug_a_node_behind_the_last_one_never_brings_an_old_balance_back() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.position = row["transaction_id"].clone();
        state.pages.push_back(json!([row]));
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    {
        let mut state = node.state.lock();
        state.tip -= 1;
        state.position = json!({"lt":"0","hash":ZERO_HASH});
        state.balance_nanogram = 1;
    }
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let read = events.drain();
    assert!(read.is_empty(), "this is from before a transaction the last pass read: {read:?}");
}

#[tokio::test]
async fn bug_a_wrong_jetton_wallet_from_one_node_does_not_hide_the_balance_for_good() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        let mut wrong = FakeJetton::new(added().into(), 8);
        wrong.status = String::from("active");
        wrong.owner = Some(TonAddress::new(0, [7; 32].into()));
        let mut right = FakeJetton::new(added().into(), ADDED_SEED);
        right.status = String::from("active");
        right.balance = 42;
        state.jettons.splice(0..0, [wrong, right]);
    }
    let adapter = node.adapter_carrying(&[added()], watched()).await;
    let _ = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
    node.state.lock().jettons.rotate_left(1);
    let events = FakeEventSink::new();
    let outcomes = three_passes(&adapter, &events).await;
    assert!(
        balances_of(&events, added()).contains(&42),
        "every node now names the right wallet, but nobody asks again: {outcomes:?}"
    );
}
