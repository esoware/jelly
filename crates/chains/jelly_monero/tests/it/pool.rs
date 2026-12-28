use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainId, Clock as _, HeldReason, SignedTx,
    TxDirection, TxRecord, TxRetraction, UnsignedTx, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, records},
};
use jelly_monero::{
    MoneroAccount, MoneroAdapter,
    test_util::{account_balance, coins_in_use},
};
use monero_wallet::transaction::{NotPruned, Pruned, Transaction};

use crate::common::{
    ChainBuilder, FakeNode, Harness, PRIMARY_ID, balance_updates, base_chain, config, payment,
    stranger, watched,
};

async fn sync(harness: &Harness, adapter: &MoneroAdapter) -> Vec<WalletEvent> {
    let events = FakeEventSink::new();
    let deadline = harness.clock.deadline_in(Duration::from_secs(30));
    adapter.sync(deadline, &events).await.expect("a sync");
    events.drain()
}

/// A wallet that has read nothing yet, with its primary address alone.
async fn wallet_of(harness: &Harness, account: MoneroAccount) -> MoneroAdapter {
    let primary = account.address(0, 0);
    let adapter = MoneroAdapter::new(
        Arc::<FakeNode>::clone(&harness.node),
        account,
        config(),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&harness.clock),
        harness.height,
    )
    .await
    .expect("the adapter builds");
    let rows = [watched(PRIMARY_ID, 0, 0, &primary)];
    adapter.set_watch_set(&rows).await.expect("the watch set is taken");
    adapter
}

async fn paid_to_stranger(harness: &Harness, amount: u64) -> (UnsignedTx, SignedTx) {
    let request = payment(&stranger().address(0, 0), amount);
    let unsigned = harness.adapter.build_tx(&request).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs");
    harness.adapter.broadcast(&signed).await.expect("it broadcasts");
    (unsigned, signed)
}

fn unmined(events: &[WalletEvent]) -> Vec<TxRecord> {
    records(events).into_iter().filter(|record| record.height.value().is_none()).collect()
}

fn retracted(events: &[WalletEvent]) -> Vec<TxRetraction> {
    let of_event = |event: &WalletEvent| match event {
        WalletEvent::TxRetracted(retraction) => Some(retraction.clone()),
        WalletEvent::BalanceChanged(_)
        | WalletEvent::ControlChanged(_)
        | WalletEvent::TxDetected(_)
        | WalletEvent::TxUpdated(_)
        | WalletEvent::TxConfirmed(_)
        | WalletEvent::TxDropped(_)
        | WalletEvent::SyncProgress(_) => None,
    };
    events.iter().filter_map(of_event).collect()
}

fn pruned(signed: &SignedTx) -> ([u8; 32], Transaction<Pruned>) {
    let transaction =
        Transaction::<NotPruned>::read(&mut signed.raw.as_bytes()).expect("it decodes");
    (transaction.hash(), transaction.into())
}

/// Replaces the chain, which ends at its last block.
fn serve(harness: &Harness, chain: ChainBuilder) {
    let last = chain.blocks().last().expect("a block");
    harness.node.set_tip(last.block.number() as u64);
    harness.node.serve(chain.finish());
}

/// The harness's chain and `blocks` more, none of which hold a transaction.
fn go_on(harness: &Harness, blocks: u64) {
    serve(harness, base_chain(harness.height).run(harness.tip + 1, blocks, 1));
}

#[tokio::test]
async fn bug_a_send_from_another_device_holds_its_coins_before_a_block_has_it() {
    let harness = Harness::new().await;
    let running = wallet_of(&harness, harness.account.clone()).await;
    sync(&harness, &running).await;
    let held = account_balance(&running, 0).total();
    let (unsigned, signed) = paid_to_stranger(&harness, 1_000).await;
    let restored = wallet_of(&harness, harness.account.clone()).await;

    for (case, adapter) in [("running", &running), ("restored", &restored)] {
        let events = sync(&harness, adapter).await;
        let [record] = <[TxRecord; 1]>::try_from(unmined(&events)).expect("a pending send");
        assert_eq!((record.txid, record.address_id), (signed.txid.clone(), PRIMARY_ID), "{case}");
        assert_eq!(
            (record.direction, record.amount, record.fee),
            (TxDirection::Outgoing, Amount::from(1_000), Some(unsigned.preview.fee)),
            "{case}"
        );
        let balance = account_balance(adapter, 0);
        assert_eq!(balance.total(), held, "{case}: nothing has moved yet");
        let native = AssetId::Native(ChainId::Monero);
        let told = BalanceUpdate::new(PRIMARY_ID, native, held)
            .holding(HeldReason::Sending, coins_in_use(adapter));
        assert_eq!(balance_updates(&events), [told], "{case}");
        assert!(balance.spendable() < held, "{case}: the node would refuse these coins");
        assert!(records(&sync(&harness, adapter).await).is_empty(), "{case}: it shows once");
    }
    let own = harness.sync().await.1;
    assert!(records(&own).is_empty(), "the sender has a row for it already: {own:?}");

    // No pool holds it anymore, and no block ever did.
    harness.node.forget(&pruned(&signed).0);
    sync(&harness, &running).await;
    assert!(account_balance(&running, 0).spendable() < held, "another node may still have it");
    go_on(&harness, 10);
    let gone = retracted(&sync(&harness, &running).await);
    assert_eq!(gone, [TxRetraction { address_id: PRIMARY_ID, txid: signed.txid }]);
    assert_eq!(account_balance(&running, 0).spendable(), held, "the coins are free again");
}

#[tokio::test]
async fn bug_a_payment_shows_before_a_block_has_it() {
    let harness = Harness::new().await;
    let payee = wallet_of(&harness, stranger()).await;
    sync(&harness, &payee).await;
    let (_, signed) = paid_to_stranger(&harness, 600).await;

    let events = sync(&harness, &payee).await;
    let [record] = <[TxRecord; 1]>::try_from(unmined(&events)).unwrap();
    assert_eq!((&record.txid, record.address_id), (&signed.txid, PRIMARY_ID));
    assert_eq!(balance_updates(&events), [], "nothing checked that it can ever be mined");
    assert_eq!((record.direction, record.amount), (TxDirection::Incoming, Amount::from(600)));
    assert_eq!(account_balance(&payee, 0).total(), Amount::ZERO, "it can't be spent yet");

    // Mined, and then taken back out by a reorganization.
    let mined = harness.tip + 1;
    let base = || base_chain(harness.height);
    serve(&harness, base().landed(mined, 1, &signed).run(mined + 1, 1, 1));
    let events = sync(&harness, &payee).await;
    let [record] = <[TxRecord; 1]>::try_from(records(&events)).unwrap();
    assert_eq!((&record.txid, record.height.value()), (&signed.txid, Some(mined)));
    serve(&harness, base().run(mined, 3, 2));
    let events = sync(&harness, &payee).await;
    assert!(events.contains(&WalletEvent::TxDropped(signed.txid.clone())), "{events:?}");
    serve(&harness, base().run(mined, 20, 2));
    let events = sync(&harness, &payee).await;
    assert!(retracted(&events).is_empty(), "a pool has it, so it may still be mined: {events:?}");

    harness.node.forget(&pruned(&signed).0);
    serve(&harness, base().run(mined, 30, 2));
    let gone = retracted(&sync(&harness, &payee).await);
    assert_eq!(gone, [TxRetraction { address_id: PRIMARY_ID, txid: signed.txid }]);
}

#[tokio::test]
async fn every_transaction_in_the_pool_is_asked_for_once() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let (own, transaction) = pruned(&signed);
    // A hundred more under made-up ids, which a node wouldn't list.
    for made_up in 0..=99 {
        harness.node.relay([made_up; 32], transaction.clone());
    }
    let before = harness.node.pool_requests().len();
    harness.sync().await;
    harness.sync().await;
    let requests = harness.node.pool_requests().split_off(before);
    let sizes: Vec<usize> = requests.iter().map(Vec::len).collect();
    assert_eq!(sizes, [100, 1], "a restricted node takes a hundred at once");
    assert!(requests.concat().contains(&own), "leaving out its own would point it out");

    // A pass that fails may have lost what it read.
    go_on(&harness, 1);
    harness.node.time_out_blocks_when(|_| true);
    let deadline = harness.clock.deadline_in(Duration::from_secs(30));
    harness.adapter.sync(deadline, &FakeEventSink::new()).await.expect_err("no block arrives");
    harness.node.time_out_blocks_when(|_| false);
    let before = harness.node.pool_requests().len();
    harness.sync().await;
    assert_eq!(harness.node.pool_requests().split_off(before).concat().len(), 101);
}

#[tokio::test]
async fn bug_a_send_of_another_device_keeps_its_row_for_as_long_as_it_holds_its_coins() {
    // monerod's `CRYPTONOTE_MEMPOOL_TX_FROM_ALT_BLOCK_LIVETIME`, a week.
    const WEEK: u64 = 5_040;
    let harness = Harness::new().await;
    let copy = wallet_of(&harness, harness.account.clone()).await;
    sync(&harness, &copy).await;
    let (_, signed) = paid_to_stranger(&harness, 1_000).await;
    let mined = harness.tip + 1;
    let base = || base_chain(harness.height);
    serve(&harness, base().landed(mined, 1, &signed).run(mined + 1, 1, 1));
    sync(&harness, &copy).await;

    // The other branch lacks it, and so does every pool the wallet reads.
    harness.node.forget(&pruned(&signed).0);
    serve(&harness, base().run(mined, 3, 2));
    sync(&harness, &copy).await;
    // The last block is `mined - 1` and the count, and the week starts at `mined`.
    for (blocks, is_held) in [(20, true), (WEEK, true), (WEEK + 1, false)] {
        serve(&harness, base().run(mined, blocks, 2));
        let gone = retracted(&sync(&harness, &copy).await);
        let reserved = coins_in_use(&copy);
        assert_eq!(reserved > Amount::ZERO, is_held, "after {blocks} blocks");
        assert_eq!(gone.is_empty(), is_held, "after {blocks} blocks, the row says why");
    }
}

/// A copy of the wallet that saw both of its coins leave in a sweep, which a reorganization then
/// took out for good: from the returned block on, another transaction has one of them.
async fn displaced_elsewhere() -> (Harness, MoneroAdapter, SignedTx, u64) {
    let harness = Harness::new().await;
    let copy = wallet_of(&harness, harness.account.clone()).await;
    sync(&harness, &copy).await;
    let (_, sweep) = harness.send(None).await;
    let mined = harness.tip + 1;
    let chain = base_chain(harness.height).landed(mined, 1, &sweep);
    serve(&harness, chain.run(mined + 1, 1, 1));
    sync(&harness, &copy).await;
    harness.node.forget(&pruned(&sweep).0);
    (harness, copy, sweep, mined)
}

/// The chain with the other transaction, and `blocks` on top of it.
fn displacing(harness: &Harness, mined: u64, blocks: u64) -> ChainBuilder {
    let spent = harness.own_key_images()[0];
    let chain = base_chain(harness.height).spending(mined, 1, [0xee; 32], &[spent], 900);
    chain.run(mined + 1, blocks, 2)
}

#[tokio::test]
async fn bug_a_send_of_another_device_that_can_never_be_mined_again_lets_go_of_its_coins() {
    let (harness, copy, sweep, mined) = displaced_elsewhere().await;
    let coin = Amount::from(harness.recorded.output_amount);
    // The deepest reorganization on mainnet took 18 blocks.
    for blocks in [3, 19] {
        serve(&harness, displacing(&harness, mined, blocks));
        assert!(retracted(&sync(&harness, &copy).await).is_empty(), "after {blocks} blocks");
        assert_eq!(coins_in_use(&copy), coin, "after {blocks} blocks");
    }
    serve(&harness, displacing(&harness, mined, 20));
    let gone = retracted(&sync(&harness, &copy).await);
    assert_eq!(gone, [TxRetraction { address_id: PRIMARY_ID, txid: sweep.txid }]);
    assert_eq!(coins_in_use(&copy), Amount::ZERO, "the other coin is free");
    assert_eq!(account_balance(&copy, 0).spendable(), coin);
    assert!(retracted(&sync(&harness, &copy).await).is_empty(), "the row goes once");
}

#[tokio::test]
async fn one_node_alone_does_not_free_the_coins_of_a_send_of_another_device() {
    let (harness, copy, sweep, mined) = displaced_elsewhere().await;
    let coin = Amount::from(harness.recorded.output_amount);
    let still_mined = |blocks| {
        let chain = base_chain(harness.height).landed(mined, 1, &sweep);
        chain.run(mined + 1, blocks, 1).finish()
    };
    serve(&harness, displacing(&harness, mined, 200));
    for (case, elsewhere) in [
        ("the other node has the send in a block", still_mined(200)),
        ("the other node is behind", displacing(&harness, mined, 3).finish()),
    ] {
        harness.node.serve_elsewhere(elsewhere);
        assert!(retracted(&sync(&harness, &copy).await).is_empty(), "{case}");
        assert_eq!(coins_in_use(&copy), coin, "{case}");
    }

    harness.node.leave_no_other_node();
    assert_eq!(retracted(&sync(&harness, &copy).await).len(), 1, "a user may run just one node");
    assert_eq!(coins_in_use(&copy), Amount::ZERO);
}
