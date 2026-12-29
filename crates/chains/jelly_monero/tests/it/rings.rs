use std::future::ready;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{ChainAdapter as _, Clock as _, SignedTx, test_util::FakeEventSink};
use monero_wallet::WalletOutput;
use parking_lot::Mutex;

use crate::common::{
    CHAIN_BLOCKS, ChainBuilder, Harness, base_chain, config, recorded_block, reopen, rings_in,
    stored_sends,
};

async fn abandoned(harness: &Harness, amount: u64) -> SignedTx {
    let unsigned =
        harness.adapter.build_tx(&harness.request(Some(amount))).await.expect("it builds");
    harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs")
}

#[tokio::test]
async fn a_rebuild_offers_each_output_the_ring_it_was_first_offered_with() {
    let harness = Harness::new().await;
    let first = rings_in(&abandoned(&harness, 1_000).await);
    assert_eq!(first.len(), 1, "one input");
    assert_eq!(first[0].len(), 16);

    let again = rings_in(&abandoned(&harness, 2_000).await);
    assert_eq!(again, first, "the same output goes out with the same ring");

    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    let unsigned = reopened.build_tx(&harness.request(Some(3_000))).await.unwrap();
    let signed = reopened.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    assert_eq!(rings_in(&signed), first, "the ring outlives a lock and unlock");
}

#[tokio::test]
async fn a_ring_is_durable_before_the_transaction_carrying_it_leaves_the_adapter() {
    let harness = Harness::new().await;
    assert!(stored_sends(&*harness.cursors).await.unwrap().is_none(), "nothing reserved yet");
    harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let held = stored_sends(&*harness.cursors).await.unwrap().expect("the ring was stored");
    let images = harness.own_key_images();
    assert!(
        held.with_bytes(|bytes| {
            images.iter().any(|image| bytes.windows(32).any(|window| window == image))
        }),
        "the ring is stored under the key image of the output it surrounds"
    );
}

#[tokio::test]
async fn a_ring_the_chain_no_longer_holds_is_drawn_again_and_kept() {
    let harness = Harness::new().await;
    let first = rings_in(&abandoned(&harness, 1_000).await);
    let real: Vec<u64> = harness.outputs.iter().map(WalletOutput::index_on_blockchain).collect();
    let decoy = first[0].iter().copied().find(|position| !real.contains(position)).unwrap();
    harness.node.drop_member(decoy);

    let redrawn = rings_in(&abandoned(&harness, 1_000).await);
    assert_ne!(redrawn, first, "a ring with a member the node no longer has is not reused");
    assert!(!redrawn[0].contains(&decoy));
    assert!(redrawn[0].iter().any(|position| real.contains(position)), "it still spends ours");

    let after = rings_in(&abandoned(&harness, 1_000).await);
    assert_eq!(after, redrawn, "the ring drawn in its place is the one offered from then on");
}

#[tokio::test]
async fn reusing_a_ring_asks_only_the_node_the_distribution_came_from() {
    let harness = Harness::new().await;
    abandoned(&harness, 1_000).await;
    let asked = harness.node.ring_endpoints().len();
    abandoned(&harness, 1_000).await;
    let endpoints = harness.node.ring_endpoints();
    assert_eq!(endpoints.len(), asked + 1, "one request validates the ring");
    assert!(endpoints.windows(2).all(|pair| pair[0] == pair[1]));
}

async fn misplaced() -> Harness {
    let harness = Harness::unsynced(config()).await;
    // monero-interface's `ScannableBlock` says that nothing checks this index.
    let mut misplaced = recorded_block(&harness.recorded);
    let index = misplaced.output_index_for_first_ringct_output.expect("the block holds outputs");
    misplaced.output_index_for_first_ringct_output = Some(index + 1_000);
    harness.node.serve(
        ChainBuilder::default()
            .recorded(misplaced)
            .run(harness.height + 1, CHAIN_BLOCKS, 1)
            .finish(),
    );
    let events = FakeEventSink::new();
    let deadline = harness.clock.deadline_in(Duration::from_secs(30));
    let _ = harness.adapter.sync(deadline, &events).await;

    harness.node.serve(base_chain(harness.height).finish());
    harness.sync().await;
    harness
}

#[tokio::test]
async fn bug_a_misplaced_coin_no_node_answered_for_is_checked_again_on_the_next_pass() {
    let harness = misplaced().await;
    let request = harness.request(Some(1_000));
    harness.adapter.build_tx(&request).await.expect_err("the ring node has no such coin there");

    harness.node.time_out_blocks_when(|_| true);
    harness.sync().await;
    harness.node.time_out_blocks_when(|_| false);
    harness.sync().await;
    let built = harness.adapter.build_tx(&request).await;
    assert!(
        built.is_ok(),
        "expected the coin to be placed right once a node answers for it, got {:?}",
        built.err()
    );
}

#[tokio::test]
async fn bug_failed_requests_never_narrow_a_recheck_to_the_block_of_the_coin() {
    let harness = misplaced().await;
    let request = harness.request(Some(1_000));
    harness.adapter.build_tx(&request).await.expect_err("the ring node has no such coin there");

    harness.node.serve(
        ChainBuilder::default()
            .recorded(recorded_block(&harness.recorded))
            .run(harness.height + 1, CHAIN_BLOCKS + 1, 1)
            .finish(),
    );
    harness.node.set_tip(harness.tip + 1);
    harness.node.time_out_blocks_when(|_| true);
    for _ in 0..10 {
        let deadline = harness.clock.deadline_in(Duration::from_secs(30));
        harness.adapter.sync(deadline, &FakeEventSink::new()).await.expect_err("no block arrives");
    }
    harness.node.time_out_blocks_when(|_| false);
    let asked: Arc<Mutex<Vec<RangeInclusive<u64>>>> = Arc::default();
    let seen = Arc::clone(&asked);
    harness.node.hook_blocks(move |range| {
        seen.lock().push(range.clone());
        Box::pin(ready(()))
    });
    harness.sync().await;
    let rechecks: Vec<u64> = asked
        .lock()
        .iter()
        .filter(|range| range.contains(&harness.height))
        .map(|range| range.end() - range.start() + 1)
        .collect();
    assert!(!rechecks.is_empty(), "the coin in doubt was not checked again");
    assert!(
        rechecks.iter().all(|&count| count == config().batch_blocks),
        "after ten failed requests the node was asked for {rechecks:?} blocks around the coin"
    );
}

#[tokio::test]
async fn bug_a_ring_that_loses_a_member_keeps_the_others() {
    let harness = Harness::new().await;
    let first = rings_in(&abandoned(&harness, 1_000).await).swap_remove(0);
    let real: Vec<u64> = harness.outputs.iter().map(WalletOutput::index_on_blockchain).collect();
    let decoy = first.iter().copied().find(|position| !real.contains(position)).unwrap();
    harness.node.drop_member(decoy);
    let second = rings_in(&abandoned(&harness, 1_000).await).swap_remove(0);
    assert_eq!(second.len(), 16);
    let shared = first.iter().filter(|position| second.contains(position)).count();
    assert_eq!(shared, 15, "whoever saw both finds the coin among what they share");
}

#[tokio::test]
async fn bug_a_retry_after_a_failed_request_asks_for_the_same_ring() {
    let harness = Harness::new().await;
    harness.node.time_out_rings_until_distribution(2);
    let request = harness.request(Some(1_000));
    harness.adapter.build_tx(&request).await.expect_err("the node took the request and hung up");
    let seen = harness.node.ring_requests().swap_remove(0);
    assert_eq!(rings_in(&abandoned(&harness, 1_000).await), [seen]);
}

#[tokio::test]
async fn bug_a_distribution_that_does_not_reach_the_coin_is_refused() {
    let harness = Harness::new().await;
    // The coin would be the newest member of its ring for everyone to see.
    harness.node.distribute(|_| 0);
    harness.adapter.build_tx(&harness.request(Some(1_000))).await.expect_err("no ring hides it");
    assert!(harness.node.ring_requests().is_empty(), "no node hears of a ring");
}
