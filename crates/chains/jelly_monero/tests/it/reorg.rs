use std::time::Duration;

use jelly_core::{
    Amount, ChainAdapter as _, ChainId, Clock as _, TxId, WalletEvent,
    test_util::{FakeEventSink, records},
};
use jelly_monero::test_util::{account_balance, key_images};
use monero_interface::ScannableBlock;
use monero_wallet::WalletOutput;

use crate::common::{
    CHAIN_BLOCKS, ChainBuilder, ENDPOINT, Harness, OTHER_ENDPOINT, PRIMARY_ID, balances_announced,
    base_chain, config, owned_in, recorded, recorded_block, reopen, rings_in, synced_height,
};

/// Shares the recorded block and `shared` blocks above it, then runs `extra` blocks past
/// the old tip.
fn diverging(height: u64, shared: u64, extra: u64, salt: u8) -> (Vec<ScannableBlock>, u64) {
    let forked_at = height + 1 + shared;
    let after = CHAIN_BLOCKS - shared + extra;
    let blocks = ChainBuilder::default()
        .recorded(recorded_block(&recorded()))
        .run(height + 1, shared, 1)
        .run(forked_at, after, salt)
        .finish();
    (blocks, height + CHAIN_BLOCKS + extra)
}

fn replaced(height: u64, extra: u64, salt: u8) -> (Vec<ScannableBlock>, u64) {
    let count = CHAIN_BLOCKS + 1 + extra;
    let blocks = ChainBuilder::default().run(height, count, salt).finish();
    (blocks, height + count - 1)
}

#[tokio::test]
async fn a_shallow_reorganization_is_located_without_rescanning_the_wallet() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();
    assert!(held > Amount::ZERO, "the payment was found");
    let a_whole_rescan = harness.node.block_calls();

    let (blocks, tip) = diverging(harness.height, CHAIN_BLOCKS - 4, 4, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);

    let before = harness.node.block_calls();
    let (progress, events) = harness.sync().await;
    assert_eq!(synced_height(progress), Some(tip));
    assert!(progress.is_history_complete);
    assert_eq!(
        account_balance(&harness.adapter, 0).total(),
        held,
        "the payment is in the block both chains share"
    );
    assert!(records(&events).is_empty(), "nothing new happened on either chain");
    let spent = harness.node.block_calls() - before;
    assert!(
        spent < a_whole_rescan,
        "locating a shallow fork cost {spent} requests; a rescan costs {a_whole_rescan}"
    );
}

#[tokio::test]
async fn a_fork_is_found_with_one_request_for_the_ids_of_the_remembered_blocks() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();

    let (blocks, tip) = diverging(harness.height, CHAIN_BLOCKS - 6, 2, 5);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);

    let before = harness.node.blocks_served();
    let (progress, _) = harness.sync().await;
    assert_eq!(synced_height(progress), Some(tip));
    assert_eq!(account_balance(&harness.adapter, 0).total(), held);
    let remembered = harness.tip - 127..=harness.tip;
    assert_eq!(harness.node.hash_calls(), [(ENDPOINT.to_owned(), remembered)]);
    assert_eq!(harness.node.blocks_served() - before, 2 + 8, "the new blocks, then the branch");
}

#[tokio::test]
async fn a_payment_a_reorganization_removed_stops_counting() {
    let harness = Harness::new().await;
    assert!(account_balance(&harness.adapter, 0).total() > Amount::ZERO);

    let (blocks, tip) = replaced(harness.height, 4, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);

    let (gave_up, mut events) = harness.sync().await;
    assert_eq!(
        synced_height(gave_up),
        Some(harness.height),
        "a fork it cannot locate rewinds to the wallet birthday"
    );
    assert_eq!(
        account_balance(&harness.adapter, 0).total(),
        Amount::ZERO,
        "a payment on a chain that no longer exists is not a balance"
    );

    let (rescanned, rescan_events) = harness.sync().await;
    assert_eq!(synced_height(rescanned), Some(tip));
    assert!(records(&rescan_events).is_empty(), "there is no payment on this chain");
    assert_eq!(account_balance(&harness.adapter, 0).total(), Amount::ZERO);
    events.extend(rescan_events);
    assert_eq!(
        balances_announced(&events, PRIMARY_ID).last(),
        Some(&Amount::ZERO),
        "the interface was last told the address held the vanished payment"
    );
}

#[tokio::test]
async fn a_chain_that_shrank_resumes_from_its_new_tip() {
    let harness = Harness::new().await;
    let shorter = harness.height + 50;
    harness.node.set_tip(shorter);
    harness.node.serve(
        ChainBuilder::default()
            .recorded(recorded_block(&recorded()))
            .run(harness.height + 1, 50, 1)
            .finish(),
    );

    let (progress, _) = harness.sync().await;
    assert_eq!(synced_height(progress), Some(shorter));
    assert_eq!(progress.tip_height, Some(shorter));
    assert!(
        account_balance(&harness.adapter, 0).total() > Amount::ZERO,
        "the payment is still where it was"
    );
}

#[tokio::test]
async fn a_pass_over_the_same_chain_downloads_only_the_new_blocks() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();
    for round in 0..3 {
        let grown = CHAIN_BLOCKS + round * 2 + 2;
        harness.node.serve(
            ChainBuilder::default()
                .recorded(recorded_block(&recorded()))
                .run(harness.height + 1, grown, 1)
                .finish(),
        );
        harness.node.set_tip(harness.height + grown);
        let before = harness.node.blocks_served();
        let (_, events) = harness.sync().await;
        assert_eq!(
            harness.node.blocks_served() - before,
            2,
            "round {round} downloaded more than the two new blocks"
        );
        assert!(records(&events).is_empty(), "round {round} reported something twice");
        assert_eq!(account_balance(&harness.adapter, 0).total(), held);
    }
}

#[tokio::test]
async fn a_node_one_block_behind_does_not_bring_a_spent_coin_back() {
    let harness = Harness::new().await;
    let images = harness.own_key_images();
    let spent = images[0];
    let landed = harness.tip + 1;
    harness
        .node
        .serve(base_chain(harness.height).spending(landed, 1, [0xee; 32], &[spent], 900).finish());
    harness.node.set_tip(landed);
    harness.sync().await;
    let one_output = Amount::from(harness.recorded.output_amount);
    assert_eq!(account_balance(&harness.adapter, 0).total(), one_output, "one coin was spent");

    harness.node.set_tip(harness.tip);
    harness.sync().await;
    let after = account_balance(&harness.adapter, 0);
    assert_eq!(
        after.total(),
        one_output,
        "expected the coin spent in block {landed} to stay spent after a node one block behind \
         answered, but the wallet now holds {:?} with {:?} spendable",
        after.total(),
        after.spendable()
    );
}

#[tokio::test]
async fn a_reorganization_deeper_than_the_window_drops_a_payment_the_new_chain_lacks() {
    let harness = Harness::new().await;
    assert!(account_balance(&harness.adapter, 0).total() > Amount::ZERO, "the payment was found");

    let (blocks, tip) = replaced(harness.height, 4, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);
    harness.sync().await;
    harness.sync().await;

    let after = account_balance(&harness.adapter, 0);
    assert_eq!(
        after.total(),
        Amount::ZERO,
        "expected a rescan from the birthday to drop the payment the new chain does not \
         contain, but the wallet still counts {:?}",
        after.total()
    );
}

#[tokio::test]
async fn bug_a_reorganization_past_the_window_unconfirms_a_payment_until_it_is_found_again() {
    for is_on_new_chain in [false, true] {
        let harness = Harness::new().await;
        let paid = TxId::new(ChainId::Monero, &harness.recorded.tx_hash);
        let (blocks, tip) = if is_on_new_chain {
            diverging(harness.height, 100, 4, 9)
        } else {
            replaced(harness.height, 4, 9)
        };
        harness.node.serve(blocks);
        harness.node.set_tip(tip);

        let (_, events) = harness.sync().await;
        assert!(
            events.contains(&WalletEvent::TxDropped(paid.clone())),
            "expected the payment to lose its block, since no remembered block shows that the \
             chain still holds it, but nothing corrected its history: {events:?}"
        );

        let (_, events) = harness.sync().await;
        assert_eq!(
            records(&events).iter().any(|row| row.txid == paid),
            is_on_new_chain,
            "the rescan reports the payment only if the new chain holds it: {events:?}"
        );
    }
}

#[tokio::test]
async fn a_payment_below_a_raised_birthday_keeps_its_block_because_no_rescan_reads_it_again() {
    let harness = Harness::new().await;
    let (blocks, tip) = replaced(harness.height, 4, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);

    let birthday = harness.height + 1;
    let adapter = reopen(&harness, harness.account.clone(), birthday, config()).await;
    let events = FakeEventSink::new();
    let deadline = harness.clock.deadline_in(Duration::from_secs(30));
    let progress = adapter.sync(deadline, &events).await.unwrap();
    assert_eq!(synced_height(progress), Some(birthday), "the reorganization forced a rescan");
    let events = events.drain();
    assert!(
        !events.iter().any(|event| matches!(event, WalletEvent::TxDropped(_))),
        "nothing would ever report the payment again: {events:?}"
    );
}

#[tokio::test]
async fn bug_a_transaction_a_reorganization_removed_is_reported_as_no_longer_in_a_block() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    let (_, events) = harness.sync().await;
    assert!(
        records(&events)
            .iter()
            .any(|row| row.txid == signed.txid && row.height.value() == Some(landed)),
        "the send was reported in block {landed}"
    );

    harness.node.serve(base_chain(harness.height).run(landed, 3, 9).finish());
    harness.node.set_tip(landed + 2);
    let (_, events) = harness.sync().await;
    // Without a `TxDropped` the engine counts confirmations up from the stored height.
    assert!(
        events.contains(&WalletEvent::TxDropped(signed.txid.clone())),
        "expected the send to lose its block, since block {landed} was replaced by one without \
         it, but nothing corrected its history: {events:?}"
    );
}

#[tokio::test]
async fn bug_a_node_far_behind_does_not_lock_coins_the_wallet_saw_unlock() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).spendable();
    assert!(held > Amount::ZERO, "the coins are unlocked");

    harness.node.set_tip(harness.height + 4);
    let (_, events) = harness.sync().await;
    let announced = balances_announced(&events, PRIMARY_ID);
    assert!(
        announced.iter().all(|balance| *balance == held),
        "expected the balance to stay at {held:?}, since the wallet has scanned {CHAIN_BLOCKS} \
         blocks above the payment itself, but a lagging node changed it to {announced:?}"
    );
}

#[tokio::test]
async fn bug_a_send_whose_block_was_reorganized_away_still_holds_its_coins() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    harness.sync().await;

    // monerod's `pop_block_from_blockchain` returns the block's transactions to its pool.
    harness.node.serve(base_chain(harness.height).run(landed, 3, 9).finish());
    harness.node.set_tip(landed + 2);
    harness.sync().await;

    let unsigned = harness.adapter.build_tx(&harness.request(Some(2_000))).await.unwrap();
    let next = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let held = key_images(&signed);
    assert!(
        key_images(&next).iter().all(|image| !held.contains(image)),
        "expected the next payment to leave the coin of a send that is back in the mempool, but \
         both spend it, so the network keeps only one of them"
    );
}

#[tokio::test]
async fn a_reorganization_of_eighteen_blocks_is_followed_without_a_rescan() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();

    // Mainnet replaced 18 blocks at height 3499659 in September 2025.
    let (blocks, tip) = diverging(harness.height, CHAIN_BLOCKS - 18, 1, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);
    let before = harness.node.blocks_served();
    let (progress, events) = harness.sync().await;
    assert_eq!(synced_height(progress), Some(tip));
    assert!(events.iter().all(|event| !matches!(event, WalletEvent::TxDropped(_))), "{events:?}");
    assert_eq!(account_balance(&harness.adapter, 0).total(), held);
    let read = harness.node.blocks_served() - before;
    assert_eq!(read, 1 + 19, "the new block, then the branch");
    assert_eq!(harness.node.hash_calls().len(), 1, "one node's word is enough");
}

#[tokio::test]
async fn bug_a_deep_reorganization_only_one_node_knows_of_leaves_the_wallet_alone() {
    // Twenty-one blocks are deeper than any reorganization yet. The other fork is below every
    // block the wallet remembers.
    for shared in [CHAIN_BLOCKS - 21, 100] {
        let harness = Harness::new().await;
        let held = account_balance(&harness.adapter, 0).total();
        let (blocks, tip) = diverging(harness.height, shared, 4, 9);
        harness.node.serve(blocks);
        harness.node.set_tip(tip);
        let grown = harness.tip + 1;
        harness.node.serve_elsewhere(base_chain(harness.height).run(grown, 1, 1).finish());

        let events = FakeEventSink::new();
        let deadline = harness.clock.deadline_in(Duration::from_secs(30));
        let refused = harness.adapter.sync(deadline, &events).await;
        assert!(refused.is_err(), "the pass goes no further: {refused:?}");
        let dropped = |events: &[WalletEvent]| {
            events.iter().any(|event| matches!(event, WalletEvent::TxDropped(_)))
        };
        assert!(
            !dropped(&events.drain()),
            "expected a second node's word before a payment loses its block"
        );
        assert_eq!(account_balance(&harness.adapter, 0).total(), held);

        let (progress, events) = harness.sync().await;
        assert_eq!(progress.tip_height, Some(grown), "the other node is asked from then on");
        assert_eq!(synced_height(progress), Some(grown));
        assert!(!dropped(&events), "{events:?}");
        assert_eq!(account_balance(&harness.adapter, 0).total(), held);
    }
}

#[tokio::test]
async fn a_deep_reorganization_is_followed_when_no_other_node_denies_it() {
    let fork = CHAIN_BLOCKS - 21;
    for has_other_node in [true, false] {
        let harness = Harness::new().await;
        let held = account_balance(&harness.adapter, 0).total();
        if !has_other_node {
            harness.node.leave_no_other_node();
        }
        let (blocks, tip) = diverging(harness.height, fork, 4, 9);
        harness.node.serve(blocks);
        harness.node.set_tip(tip);
        let (progress, _) = harness.sync().await;
        assert_eq!(synced_height(progress), Some(tip), "another node: {has_other_node}");
        assert_eq!(account_balance(&harness.adapter, 0).total(), held);
        let calls = harness.node.hash_calls();
        let first_replaced = harness.height + 1 + fork;
        let confirmed = (OTHER_ENDPOINT.to_owned(), first_replaced..=first_replaced);
        assert_eq!(calls[1..], if has_other_node { vec![confirmed] } else { Vec::new() });
    }
}

#[tokio::test]
async fn a_transaction_mined_again_in_another_block_moves_with_it() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let paid = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let first = harness.tip + 1;
    // Ten blocks on top unlock what it paid.
    let chain = |landed: u64, salt: u8| {
        base_chain(harness.height)
            .run(first, landed - first, salt)
            .landed(landed, salt, &paid)
            .run(landed + 1, 10, salt)
            .finish()
    };
    let register = |blocks: &[ScannableBlock], landed: u64| {
        let block = blocks.iter().find(|block| block.block.number() as u64 == landed).unwrap();
        let outputs = owned_in(&harness.recorded, block.clone(), &[]);
        for output in &outputs {
            harness.node.register_real(output);
        }
        outputs.iter().map(WalletOutput::index_on_blockchain).collect::<Vec<_>>()
    };

    let blocks = chain(first, 1);
    let old_places = register(&blocks, first);
    harness.node.serve(blocks);
    harness.node.set_tip(first + 10);
    harness.sync().await;
    let held = account_balance(&harness.adapter, 0);
    let sweep = async || {
        harness.clock.advance(Duration::from_secs(601));
        let unsigned = harness.adapter.build_tx(&harness.request(None)).await.unwrap();
        rings_in(&harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap())
    };
    let before = sweep().await;
    let holds = |rings: &[Vec<u64>], place: u64| rings.iter().any(|ring| ring.contains(&place));
    assert!(old_places.iter().any(|&place| holds(&before, place)), "a coin of {first} is spent");

    let second = first + 1;
    let blocks = chain(second, 9);
    let new_places = register(&blocks, second);
    assert_ne!(old_places, new_places);
    harness.node.serve(blocks);
    harness.node.set_tip(second + 10);
    let (_, events) = harness.sync().await;
    let heights: Vec<_> = records(&events)
        .into_iter()
        .filter(|record| record.txid == paid.txid)
        .map(|record| record.height.value())
        .collect();
    assert_eq!(heights, [Some(second)], "history names the new block once");
    let moved = account_balance(&harness.adapter, 0);
    assert_eq!((moved.total(), moved.spendable()), (held.total(), held.spendable()));

    let after = sweep().await;
    assert_eq!(after.len(), before.len());
    assert!(new_places.iter().any(|&place| holds(&after, place)), "the ring holds the new place");
}
