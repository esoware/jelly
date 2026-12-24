use jelly_core::{Amount, ChainAdapter as _, WalletEvent, test_util::records};
use jelly_monero::{
    MoneroConfig,
    test_util::{account_balance, key_images},
};
use monero_interface::ScannableBlock;

use crate::common::{
    CHAIN_BLOCKS, ChainBuilder, Harness, PRIMARY_ID, balances_announced, base_chain, config,
    recorded, recorded_block,
};

/// Shares the recorded block and `shared` blocks above it, then runs `extra` blocks past
/// the old tip.
fn diverging(height: u64, shared: u64, extra: u64, salt: u8) -> (Vec<ScannableBlock>, u64) {
    let forked_at = height + 1 + shared;
    let after = CHAIN_BLOCKS - shared + extra;
    let blocks = ChainBuilder::new([0; 32])
        .recorded(recorded_block(&recorded()))
        .run(height + 1, shared, 1)
        .run(forked_at, after, salt)
        .finish();
    (blocks, height + CHAIN_BLOCKS + extra)
}

fn replaced(height: u64, extra: u64, salt: u8) -> (Vec<ScannableBlock>, u64) {
    let count = CHAIN_BLOCKS + 1 + extra;
    let blocks = ChainBuilder::new([0; 32]).run(height, count, salt).finish();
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
    assert_eq!(progress.synced_height, Some(tip));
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
async fn a_fork_below_the_first_probe_is_found_by_widening_it() {
    let harness = Harness::with(MoneroConfig { reorg_overlap_blocks: 1, ..config() }).await;
    let held = account_balance(&harness.adapter, 0).total();

    let (blocks, tip) = diverging(harness.height, CHAIN_BLOCKS - 6, 2, 5);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);

    let before = harness.node.block_calls();
    let (progress, _) = harness.sync().await;
    assert_eq!(progress.synced_height, Some(tip));
    assert_eq!(account_balance(&harness.adapter, 0).total(), held);
    let spent = harness.node.block_calls() - before;
    assert!(spent >= 3, "the overlap had to widen more than once, and did: {spent}");
}

#[tokio::test]
async fn a_payment_a_reorganization_removed_stops_counting() {
    let harness = Harness::new().await;
    assert!(account_balance(&harness.adapter, 0).total() > Amount::ZERO);

    let (blocks, tip) = replaced(harness.height, 4, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);

    let (gave_up, _) = harness.sync().await;
    assert_eq!(
        gave_up.synced_height,
        Some(harness.height),
        "a fork it cannot locate rewinds to the wallet birthday"
    );
    assert_eq!(
        account_balance(&harness.adapter, 0).total(),
        Amount::ZERO,
        "a payment on a chain that no longer exists is not a balance"
    );

    let (rescanned, events) = harness.sync().await;
    assert_eq!(rescanned.synced_height, Some(tip));
    assert!(records(&events).is_empty(), "there is no payment on this chain");
    assert_eq!(account_balance(&harness.adapter, 0).total(), Amount::ZERO);
}

#[tokio::test]
async fn a_chain_that_shrank_resumes_from_its_new_tip() {
    let harness = Harness::new().await;
    let shorter = harness.height + 50;
    harness.node.set_tip(shorter);
    harness.node.serve(
        ChainBuilder::new([0; 32])
            .recorded(recorded_block(&recorded()))
            .run(harness.height + 1, 50, 1)
            .finish(),
    );

    let (progress, _) = harness.sync().await;
    assert_eq!(progress.synced_height, Some(shorter));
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
            ChainBuilder::new([0; 32])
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
async fn a_payment_a_reorganization_removed_announces_the_empty_balance_it_left() {
    let harness = Harness::new().await;
    assert!(account_balance(&harness.adapter, 0).spendable() > Amount::ZERO);

    let (blocks, tip) = replaced(harness.height, 4, 9);
    harness.node.serve(blocks);
    harness.node.set_tip(tip);
    let (_, mut events) = harness.sync().await;
    let (_, rescanned) = harness.sync().await;
    events.extend(rescanned);

    assert_eq!(account_balance(&harness.adapter, 0).total(), Amount::ZERO);
    assert_eq!(
        balances_announced(&events, PRIMARY_ID).last(),
        Some(&Amount::ZERO),
        "the interface was last told the address held the vanished payment"
    );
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
    let shipped = MoneroConfig::default().reorg_overlap_blocks;
    let harness = Harness::with(MoneroConfig { reorg_overlap_blocks: shipped, ..config() }).await;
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
async fn bug_a_transaction_a_reorganization_removed_is_reported_as_no_longer_in_a_block() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    let (_, events) = harness.sync().await;
    assert!(
        records(&events).iter().any(|row| row.txid == signed.txid && row.height == Some(landed)),
        "the send was reported in block {landed}"
    );

    harness.node.serve(base_chain(harness.height).run(landed, 3, 9).finish());
    harness.node.set_tip(landed + 2);
    let (_, events) = harness.sync().await;
    // The engine clears a row's block on a `TxConfirmed` of zero confirmations, and counts
    // confirmations up from the stored height otherwise.
    assert!(
        events.iter().any(|event| matches!(event, WalletEvent::TxConfirmed(depth)
            if depth.txid == signed.txid && depth.confirmations == 0)),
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

    // monerod's `pop_block_from_blockchain` returns the block's transactions to its pool, where
    // wallet2 counts their inputs as spent.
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
