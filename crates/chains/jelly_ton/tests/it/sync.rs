use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CursorBytes, CursorScope,
    CursorStore as _, CustomToken, Deadline, ScanStream, ScriptKind, Token, TokenId, TxDirection,
    TxRecord, UnsignedTx, WalletEvent, WatchedAddress,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, assert_refused, balances},
};
use jelly_net::{NetError, PublicLink};
use jelly_ton::{Method, TonAdapter, TonError, TonNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::timeout;
use tonlib_core::cell::Cell;
use tonlib_core::tlb_types::block::message::CommonMsgInfo;
use tonlib_core::types::TonAddress;

use super::common::{
    ADDED_SEED, Ending, FakeJetton, NOT_CONTENT, Node, RECIPIENT, USDT_OWNER, USDT_SECRET,
    ZERO_HASH, history_watched, jetton_request, key, outbound, replay_usdt, request, row,
    three_passes, v5_message, watched, watched_as,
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
    let mut owner = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    owner.id = 2;
    for watch_set in [[watched(), owner.clone()], [owner, watched()]] {
        let node = Node::new();
        let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
        replay_usdt(&node, TokenId::UsdtJetton);
        let unread = TonAddress::from_base64_url(watched().address.value()).unwrap();
        node.state.lock().failures = vec![(unread, || TonError::Protocol)];
        adapter.set_watch_set(&watch_set).await.unwrap();
        for pass in 0..2 {
            let events = FakeEventSink::new();
            adapter.sync(Deadline::NEVER, &events).await.expect_err("one address is unread");
            let records = events.records().len();
            assert_eq!(records > 0, pass == 0, "its history is read once");
        }
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.unwrap_err();
        assert_eq!(gram_address_ids(&events), [2]);
    }
}

#[tokio::test]
async fn bug_a_pass_ends_at_an_address_nobody_answers_about_and_the_next_begins_with_the_others() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let other = WatchedAddress { id: 2, ..watched_as(USDT_SECRET, ScriptKind::TonV5r1) };
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    let silent = TonAddress::from_base64_url(watched().address.value()).unwrap();
    let down = || NetError::NoneReady { chain: ChainId::Ton, operation: "call" }.into();
    node.state.lock().failures = vec![(silent, down)];
    for reached in [&[][..], &[2]] {
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.expect_err("one address is unread");
        assert_eq!(gram_address_ids(&events), reached);
    }
}

#[tokio::test]
async fn bug_a_silent_address_with_a_payment_on_its_way_starves_no_other() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let other = WatchedAddress { id: 2, ..watched_as(USDT_SECRET, ScriptKind::TonV5r1) };
    adapter.set_watch_set(&[watched(), other]).await.unwrap();
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let silent = TonAddress::from_base64_url(watched().address.value()).unwrap();
    let down = || NetError::NoneReady { chain: ChainId::Ton, operation: "call" }.into();
    {
        let mut state = node.state.lock();
        state.failures = vec![(silent, down)];
        state.calls.clear();
    }
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.expect_err("one address is unread");
    assert_eq!(gram_address_ids(&events), [2]);
    let calls = take(&mut node.state.lock().calls);
    let asked = calls.iter().filter(|(_, params)| params["address"] == *watched().address.value());
    assert_eq!(asked.count(), 1, "each try can take a minute");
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

async fn has_more_at_once(adapter: &TonAdapter) -> bool {
    timeout(Duration::ZERO, adapter.wait_activity()).await.is_ok()
}

#[tokio::test]
async fn a_long_history_is_read_on_at_once_and_a_finished_or_refused_one_waits_for_the_poll() {
    // A pass reads three pages, so this history of six takes two.
    let long = async || {
        let node = Node::new();
        replay_usdt(&node, TokenId::UsdtJetton);
        {
            let mut state = node.state.lock();
            let page = state.pages.pop_front().unwrap();
            state.pages = page.as_array().unwrap().iter().map(|row| json!([row])).collect();
        }
        let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
        (node, adapter)
    };

    let (_, adapter) = long().await;
    assert!(!has_more_at_once(&adapter).await, "no pass has run");
    for is_read in [false, true, true] {
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(progress.is_history_complete, is_read);
        assert_eq!(has_more_at_once(&adapter).await, !is_read);
    }

    let (node, adapter) = long().await;
    {
        let mut state = node.state.lock();
        state.oldest_lt = state.position["lt"].as_str().unwrap().parse().unwrap();
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap_err();
    assert_eq!(node.count(Method::GetTransactions), 2, "a page and a refusal");
    assert!(!has_more_at_once(&adapter).await, "it would only be refused again");
}

#[tokio::test]
async fn a_pass_that_finds_nothing_new_leaves_the_stored_cursor_as_it_was() {
    let node = Node::new();
    replay_usdt(&node, TokenId::UsdtJetton);
    // Over an hour after its last send, which nothing can come back from any more.
    node.clock.set_unix_millis(1_723_490_000_000);
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let mut stored = Vec::new();
    for _ in 0..5 {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        let scope = CursorScope::Address(1);
        let cursor = node.cursors.load_scan(scope, ScanStream::TonTransactions).await.unwrap();
        stored.push(cursor.unwrap().with_bytes(<[u8]>::to_vec));
        node.clock.advance(Duration::from_secs(5));
        node.state.lock().tip += 2;
    }
    let settled = &stored[1];
    assert!(stored[2..].iter().all(|cursor| cursor == settled), "only the time has changed");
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
async fn the_wallet_of_an_added_jetton_is_asked_for_again_by_a_payment_and_after_a_restart() {
    let right = TonAddress::new(0, [ADDED_SEED; 32].into());
    // One node made up the active one.
    for (status, first_balance) in [("uninitialized", 0), ("active", 10_000)] {
        let node = Node::new();
        {
            let mut state = node.state.lock();
            state.content = Some(NOT_CONTENT.to_owned());
            state.jettons.push(FakeJetton::new(added().into(), 7));
            state.jetton(added()).status = String::from(status);
            state.jetton(added()).balance = first_balance;
        }
        let events = FakeEventSink::new();
        let adapter = node.adapter_carrying(&[added()], watched()).await;
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        assert_eq!(balances_of(&events, added()), [first_balance]);
        {
            let mut state = node.state.lock();
            let jetton = state.jetton(added());
            jetton.wallet = right.clone();
            jetton.status = String::from("active");
            jetton.balance = 42;
        }
        let tx = adapter.build_tx(&jetton_request(added(), 10)).await.unwrap();
        assert_eq!(called(&adapter, &tx), right);

        let adapter = node.adapter_carrying(&[added()], watched()).await;
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        assert_eq!(balances_of(&events, added()), [42]);
    }
}

#[tokio::test]
async fn bug_one_wrong_answer_about_an_added_jetton_lasts_one_pass() {
    let node = Node::new();
    let [right, wrong] = [(ADDED_SEED, 42), (7, 10_000)].map(|(seed, balance)| FakeJetton {
        status: String::from("active"),
        balance,
        ..FakeJetton::new(added().into(), seed)
    });
    node.state.lock().jettons.extend([right, wrong]);
    let events = FakeEventSink::new();
    // The second start knows the right wallet.
    for _ in 0..2 {
        let adapter = node.adapter_carrying(&[added()], watched()).await;
        for balance in [10_000, 42] {
            // The first of the two is the one its master names.
            node.state.lock().jettons.reverse();
            adapter.sync(Deadline::NEVER, &events).await.unwrap();
            assert_eq!(balances_of(&events, added()), [balance]);
        }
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
async fn a_node_behind_the_last_one_never_brings_an_old_jetton_balance_back() {
    let node = Node::new();
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/usdt_wallet.json")).unwrap();
    let events = FakeEventSink::new();
    for (tip, newest, balance, announced) in
        [(100, 1, 10, &[10][..]), (110, 0, 42, &[42]), (105, 1, 10, &[])]
    {
        {
            let mut state = node.state.lock();
            state.tip = tip;
            let jetton = state.jetton(TokenId::UsdtJetton);
            jetton.status = String::from("active");
            jetton.balance = balance;
            jetton.position = rows[newest]["transaction_id"].clone();
            jetton.pages = [json!(rows[newest..])].into();
        }
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        assert_eq!(usdt_balances(&events), announced, "at block {tip}");
    }
}

#[tokio::test]
async fn a_slow_clock_does_not_let_a_node_behind_the_last_one_bring_an_old_balance_back() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.lag_secs = -90;
        state.position = row["transaction_id"].clone();
        state.pages.push_back(json!([row]));
    }
    for _ in 0..2 {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        node.clock.advance(Duration::from_secs(30));
    }
    {
        // Its block is five seconds older than the first one with the transaction.
        let mut state = node.state.lock();
        state.lag_secs = -25;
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
async fn a_node_behind_the_last_one_is_refused_again_once_a_slow_clock_is_set_right() {
    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    for is_restarted in [false, true] {
        let node = Node::new();
        let adapter = node.adapter().await;
        {
            let mut state = node.state.lock();
            state.lag_secs = -90;
            state.position = row["transaction_id"].clone();
            state.pages.push_back(json!([row]));
        }
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        let adapter = if is_restarted { node.adapter().await } else { adapter };
        // The clock is set right, and five seconds pass.
        node.clock.advance(Duration::from_secs(95));
        node.state.lock().lag_secs = 0;
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        {
            // Its block is ten seconds older than the first one with the transaction.
            let mut state = node.state.lock();
            state.lag_secs = 15;
            state.tip -= 1;
            state.position = json!({"lt":"0","hash":ZERO_HASH});
            state.balance_nanogram = 1;
        }
        let events = FakeEventSink::new();
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        let read = events.drain();
        assert!(read.is_empty(), "restarted: {is_restarted}, {read:?}");
    }
}

#[tokio::test]
async fn an_old_jetton_balance_is_refused_again_once_a_slow_clock_is_set_right() {
    let node = Node::new();
    let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/usdt_wallet.json")).unwrap();
    let events = FakeEventSink::new();
    for (passed_secs, lag_secs, tip, newest, balance, announced) in
        [(0, -90, 100, 0, 42, &[42][..]), (95, 0, 101, 0, 42, &[42]), (0, 15, 99, 1, 10, &[])]
    {
        node.clock.advance(Duration::from_secs(passed_secs));
        {
            let mut state = node.state.lock();
            state.lag_secs = lag_secs;
            state.tip = tip;
            let jetton = state.jetton(TokenId::UsdtJetton);
            jetton.status = String::from("active");
            jetton.balance = balance;
            jetton.position = rows[newest]["transaction_id"].clone();
            jetton.pages = [json!(rows[newest..])].into();
        }
        adapter.sync(Deadline::NEVER, &events).await.unwrap();
        assert_eq!(usdt_balances(&events), announced, "at block {tip}");
    }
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

#[tokio::test]
async fn bug_an_account_the_server_reports_with_the_number_0_is_an_empty_account() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.has_number_for_zero = true;
        state.recipient_status = String::from("uninitialized");
    }
    let adapter = node.adapter().await;
    let mut unused = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    unused.id = 2;
    adapter.set_watch_set(&[watched(), unused]).await.unwrap();
    let events = FakeEventSink::new();
    assert!(adapter.sync(Deadline::NEVER, &events).await.unwrap().is_history_complete);
    let read = balances(&events.drain());
    assert_eq!(read.len(), 8, "Gram and three jettons for each address: {read:?}");
    assert!(read.iter().filter(|(id, ..)| *id == 2).all(|(_, _, balance)| balance.is_zero()));

    let mut request = request();
    request.to = TonAddress::from_base64_url(RECIPIENT).unwrap().to_hex();
    let tx = adapter.build_tx(&request).await.unwrap();
    let friendly = TonAddress::from_base64_url(RECIPIENT).unwrap().to_base64_url_flags(true, false);
    assert_eq!(tx.preview.to, friendly, "the raw address belongs to no contract yet");
}

/// Names another wallet for the master of a listed jetton, which says what the caller sets.
fn lie_about(node: &Node, token: TokenId, wallet: TonAddress, balance: u128) {
    let master = CustomToken::new(ChainId::Ton, token.contract(), 6).expect("a spelled master");
    let mut wrong = FakeJetton::new(master.into(), 8);
    wrong.wallet = wallet;
    wrong.status = String::from("active");
    wrong.balance = balance;
    node.state.lock().jettons.insert(0, wrong);
}

/// The contract that the signed transfer goes to.
fn called(adapter: &TonAdapter, tx: &UnsignedTx) -> TonAddress {
    let signed = adapter.sign_tx(tx, &[key()]).expect("the payment signs");
    let (message, _) = v5_message(signed.raw.as_bytes());
    let CommonMsgInfo::Int(info) = message.info else {
        panic!("expected an internal message");
    };
    TonAddress::from_msg_address(info.dest).expect("a contract")
}

#[tokio::test]
async fn bug_a_jetton_wallet_one_node_made_up_is_neither_read_nor_paid_from() {
    let node = Node::new();
    let made_up = TonAddress::new(0, [8; 32].into());
    let own_wallet = {
        let mut state = node.state.lock();
        let usdt = state.jetton(TokenId::UsdtJetton);
        usdt.status = String::from("active");
        usdt.balance = 42;
        usdt.wallet.clone()
    };
    // It names the right owner and master.
    lie_about(&node, TokenId::UsdtJetton, made_up.clone(), 10_000_000_000);
    let adapter = node.adapter().await;
    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    assert_eq!(usdt_balances(&events), [42]);
    let tx = adapter.build_tx(&jetton_request(TokenId::UsdtJetton, 10)).await.unwrap();
    assert_eq!(called(&adapter, &tx), own_wallet);

    node.state.lock().jettons.remove(0);
    // What Jelly 0.5.0 stored after it believed such a node.
    let walk = json!({"latest_lt":0,"head_lt":0,"stop_lt":0,"next":null});
    let cursor = json!({"version":2,"wallet":walk,"returns":{"sends":[],"orphans":[]},
        "jettons":[{"token":"usdt_jetton","wallet":made_up.to_hex(),"is_confirmed":true,
            "balance":"10000000000","balance_lt":7,"walk":walk}]});
    let bytes = CursorBytes::new(serde_json::to_vec(&cursor).unwrap());
    node.cursors
        .advance(CursorScope::Address(1), ScanStream::TonTransactions, bytes)
        .await
        .unwrap();
    node.adapter().await.sync(Deadline::NEVER, &events).await.unwrap();
    assert_eq!(usdt_balances(&events), [42], "the stored lie is replaced");
}

/// A well-formed transaction of `owner` that no chain has.
fn made_up_row(node: &Node, owner: &TonAddress) -> Value {
    let unix_secs = u32::try_from(node.clock.now_secs().expect("the clock reads"));
    let at = (1 << 63, unix_secs.expect("the time fits"));
    let payer = TonAddress::from_base64_url(RECIPIENT).expect("the payer parses");
    let paid =
        outbound(&payer, owner, 5, Cell::default().to_arc(), at).expect("the message serializes");
    let first = json!({"lt": "0", "hash": ZERO_HASH});
    row(owner, &paid, Vec::new(), &first, at, Ending::Done).expect("the row serializes")
}

#[tokio::test]
async fn bug_one_wrong_transaction_does_not_end_the_history() {
    for is_jetton_wallet in [false, true] {
        let node = Node::new();
        let adapter = node.adapter_watching(watched_as(USDT_SECRET, ScriptKind::TonV5r1)).await;
        {
            let mut state = node.state.lock();
            let owner = if is_jetton_wallet {
                state.jetton(TokenId::UsdtJetton).wallet.clone()
            } else {
                state.sender.clone()
            };
            let lie = made_up_row(&node, &owner);
            let position = lie["transaction_id"].clone();
            if is_jetton_wallet {
                let jetton = state.jetton(TokenId::UsdtJetton);
                jetton.status = String::from("active");
                jetton.position = position;
                jetton.pages = [json!([lie])].into();
            } else {
                state.position = position;
                state.pages = [json!([lie])].into();
            }
        }
        let events = FakeEventSink::new();
        assert!(adapter.sync(Deadline::NEVER, &events).await.unwrap().is_history_complete);
        events.drain();

        replay_usdt(&node, TokenId::UsdtJetton);
        {
            // The pass that finds the jetton wallet's lie has read the other history already.
            let mut state = node.state.lock();
            let page = state.pages[0].clone();
            state.pages.push_back(page);
        }
        node.clock.advance(Duration::from_secs(10));
        node.state.lock().tip += 2;
        three_passes(&adapter, &events).await.pop().unwrap().unwrap();
        let records = events.records();
        let received = |asset: AssetId, units: u128| {
            records.iter().any(|record| {
                (record.asset, record.direction) == (asset, TxDirection::Incoming)
                    && record.amount.base_units() == units
            })
        };
        assert!(received(AssetId::Native(ChainId::Ton), 220_000_000), "{is_jetton_wallet}");
        assert!(
            received(AssetId::Token(TokenId::UsdtJetton.into()), 230_000),
            "{is_jetton_wallet}"
        );
    }
}

/// Twenty wallets with a transaction each, on a node that takes a second for every request.
#[derive(Debug)]
struct Crowd {
    clock: Arc<FakeClock>,
    /// The newest transaction of each wallet.
    rows: BTreeMap<String, Value>,
    calls: Mutex<Vec<(Method, String)>>,
}

impl Crowd {
    fn watched() -> Vec<WatchedAddress> {
        let one = |id: u8| {
            let mut entry = watched_as(&hex::encode([id; 32]), ScriptKind::TonV5r1);
            entry.id = id.into();
            entry
        };
        (1..=20).map(one).collect()
    }

    fn new() -> Self {
        let clock = Arc::new(FakeClock::default());
        let unix_secs = u32::try_from(clock.now_secs().expect("the clock reads"));
        let at = (7, unix_secs.expect("the time fits") - 60);
        let payer = TonAddress::from_base64_url(RECIPIENT).expect("the payer parses");
        let first = json!({"lt": "0", "hash": ZERO_HASH});
        let received = |entry: &WatchedAddress| {
            let owner = TonAddress::from_base64_url(entry.address.value()).expect("it parses");
            let paid = outbound(&payer, &owner, 5, Cell::default().to_arc(), at)
                .expect("the message serializes");
            let row = row(&owner, &paid, Vec::new(), &first, at, Ending::Done);
            (entry.address.value().to_owned(), row.expect("the row serializes"))
        };
        let rows = Self::watched().iter().map(received).collect();
        Self { clock, rows, calls: Mutex::default() }
    }
}

#[async_trait]
impl TonNode for Crowd {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError> {
        self.clock.advance(Duration::from_secs(1));
        let address = params["address"].as_str().unwrap_or_default().to_owned();
        self.calls.lock().push((method, address.clone()));
        let row = self.rows.get(&address);
        match method {
            Method::GetAddressInformation => {
                let position = row.map_or_else(
                    || json!({"lt": "0", "hash": ZERO_HASH}),
                    |row| row["transaction_id"].clone(),
                );
                // A block every five seconds.
                let newest = 100 + self.clock.elapsed_millis() / 5_000;
                let block = params["seqno"].as_u64().unwrap_or(newest);
                Ok(json!({"balance": if row.is_some() { "5" } else { "0" }, "code": "", "data": "",
                    "state": "uninitialized", "block_id": {"seqno": block},
                    "sync_utime": self.clock.now_secs()?, "last_transaction_id": position}))
            }
            Method::GetTransactions => Ok(json!([row.expect("only a wallet has a history")])),
            Method::GetMasterchainInfo | Method::RunGet | Method::EstimateFee | Method::SendBoc => {
                panic!("a sync of new wallets sends no {method} call")
            }
        }
    }

    async fn broadcast(&self, _boc: &str) -> Result<(), TonError> {
        panic!("a sync sends nothing")
    }

    async fn metadata(&self, _link: &PublicLink) -> Result<Vec<u8>, TonError> {
        panic!("a sync reads no metadata")
    }
}

#[tokio::test]
async fn bug_every_balance_of_a_large_wallet_shows_before_any_history_is_read() {
    let crowd = Arc::new(Crowd::new());
    let adapter = TonAdapter::new(
        Arc::<Crowd>::clone(&crowd),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&crowd.clock),
        Vec::new(),
    );
    adapter.set_watch_set(&Crowd::watched()).await.unwrap();
    let mut histories = Vec::new();
    for pass in 1..=5 {
        let events = FakeEventSink::new();
        // The twenty accounts, and three jetton wallets and a page for each of five addresses.
        let deadline = crowd.clock.deadline_in(Duration::from_secs(40));
        let progress = adapter.sync(deadline, &events).await.unwrap();
        assert_eq!(progress.is_history_complete, pass >= 4, "pass {pass}");
        let mut shown = gram_address_ids(&events);
        shown.sort_unstable();
        assert_eq!(shown, (1..=20).collect::<Vec<i64>>(), "pass {pass}");
        let calls = take(&mut *crowd.calls.lock());
        assert!(calls[..20].iter().all(|(method, _)| *method == Method::GetAddressInformation));
        let read = calls.into_iter().filter(|(method, _)| *method == Method::GetTransactions);
        histories.extend(read.map(|(_, address)| address));
    }
    let every: Vec<String> =
        Crowd::watched().iter().map(|entry| entry.address.value().to_owned()).collect();
    assert_eq!(histories, every, "each history is read once, from where the last pass stopped");
}

#[tokio::test]
async fn bug_a_pass_too_short_for_every_balance_still_reads_them_all_and_every_history() {
    // An address takes up to five requests, which don't fit in the shortest pass.
    for (budget_secs, least_complete) in [(4, 0), (7, 30), (19, 75), (21, 75), (90, 85)] {
        let crowd = Arc::new(Crowd::new());
        let adapter = TonAdapter::new(
            Arc::<Crowd>::clone(&crowd),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&crowd.clock),
            Vec::new(),
        );
        adapter.set_watch_set(&Crowd::watched()).await.unwrap();
        let events = FakeEventSink::new();
        let mut read = BTreeSet::new();
        let mut complete_count = 0;
        for _ in 0..90 {
            let deadline = crowd.clock.deadline_in(Duration::from_secs(budget_secs));
            let progress = adapter.sync(deadline, &events).await.unwrap();
            let calls = take(&mut *crowd.calls.lock());
            read.extend(
                calls
                    .iter()
                    .filter(|(method, _)| *method == Method::GetTransactions)
                    .map(|(_, address)| address.clone()),
            );
            if progress.is_history_complete {
                complete_count += 1;
                assert_eq!(read.len(), 20, "{budget_secs} s");
            }
        }
        let shown: BTreeSet<i64> = gram_address_ids(&events).into_iter().collect();
        assert_eq!((shown.len(), read.len()), (20, 20), "balances and histories, {budget_secs} s");
        assert!(
            complete_count >= least_complete,
            "{budget_secs} s: complete after {complete_count} of 90 passes"
        );
    }
}
