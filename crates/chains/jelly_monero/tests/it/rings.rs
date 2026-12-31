use std::collections::BTreeSet;
use std::future::ready;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    ChainAdapter as _, Clock as _, FeeLevel, FeeSelection, SignedTx, test_util::FakeEventSink,
};
use monero_wallet::WalletOutput;
use parking_lot::Mutex;

use crate::common::{
    CHAIN_BLOCKS, ChainBuilder, ENDPOINT, Harness, base_chain, config, owned_in, recorded_block,
    reopen, rings_in, stored_sends,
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
async fn bug_a_ring_that_could_not_be_stored_is_stored_before_a_node_hears_of_it() {
    let harness = Harness::new().await;
    harness.cursors.reservation_refusal().store(true, Ordering::SeqCst);
    harness.adapter.build_tx(&harness.request(Some(1_000))).await.expect_err("the write failed");
    assert!(harness.node.ring_requests().is_empty(), "the ring was asked for");
    harness.cursors.reservation_refusal().store(false, Ordering::SeqCst);
    let offered = rings_in(&abandoned(&harness, 1_000).await);

    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    let unsigned = reopened.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = reopened.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    assert_eq!(rings_in(&signed), offered, "a second ring would reveal the coin");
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
    let shared = redrawn[0].iter().filter(|position| first[0].contains(position)).count();
    assert_eq!(shared, 15, "whoever sees both finds the coin among what they share");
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
async fn bug_a_retry_after_a_failed_request_asks_for_the_same_ring() {
    let harness = Harness::new().await;
    harness.node.time_out_rings_until_distribution(2);
    let request = harness.request(Some(1_000));
    harness.adapter.build_tx(&request).await.expect_err("the node took the request and hung up");
    let [ring] = &rings_in(&abandoned(&harness, 1_000).await)[..] else { panic!("one input") };
    let requests = harness.node.ring_requests();
    assert!(requests.iter().all(|seen| ring.iter().all(|position| seen.contains(position))));
}

#[tokio::test]
async fn a_build_replaces_the_node_of_a_read_ahead_that_has_gone_and_keeps_the_ring() {
    let harness = Harness::new().await;
    harness.adapter.read_ahead(&harness.request(Some(1_000))).await;
    harness.node.time_out_rings_until_distribution(2);
    let [ring] = &rings_in(&abandoned(&harness, 1_000).await)[..] else { panic!("one input") };
    let requests = harness.node.ring_requests();
    assert_eq!((requests.len(), harness.node.distribution_calls()), (2, 2));
    assert!(requests.iter().all(|seen| ring.iter().all(|position| seen.contains(position))));
}

#[tokio::test]
async fn a_build_does_not_wait_for_the_node_of_a_read_ahead_to_cool_down() {
    let harness = Harness::new().await;
    let request = harness.request(Some(1_000));
    harness.adapter.read_ahead(&request).await;
    harness.node.cool_ring_node_down();
    harness.adapter.build_tx(&request).await.expect("another node serves the ring");
    assert_eq!(harness.node.distribution_calls(), 2, "the counts come from the node asked");
}

#[tokio::test]
async fn bug_members_a_node_denies_are_replaced_without_asking_again() {
    let harness = Harness::new().await;
    let real: Vec<u64> = harness.outputs.iter().map(WalletOutput::index_on_blockchain).collect();
    let is_denied = |position: &u64| position.is_multiple_of(3) && !real.contains(position);
    (0..CHAIN_BLOCKS * 4).filter(is_denied).for_each(|position| harness.node.drop_member(position));

    let first = rings_in(&abandoned(&harness, 1_000).await);
    assert_eq!(harness.node.ring_requests().len(), 1, "a second one shows what the ring keeps");
    assert_eq!(first[0].len(), 16);
    assert!(!first[0].iter().any(is_denied));
    assert_eq!(rings_in(&abandoned(&harness, 1_000).await), first);
}

#[tokio::test]
async fn members_with_torsion_are_left_out_of_a_ring() {
    let harness = Harness::new().await;
    let real: Vec<u64> = harness.outputs.iter().map(WalletOutput::index_on_blockchain).collect();
    let is_twisted = |position: &u64| position.is_multiple_of(3) && !real.contains(position);
    let twisted = (0..CHAIN_BLOCKS * 4).filter(is_twisted);
    twisted.for_each(|position| harness.node.twist_member(position));

    let [ring] = &rings_in(&abandoned(&harness, 1_000).await)[..] else { panic!("one input") };
    assert_eq!(ring.len(), 16);
    assert!(!ring.iter().any(is_twisted), "wallet2 takes no such member: {ring:?}");
}

#[tokio::test]
async fn bug_a_node_that_denies_a_coin_is_not_asked_for_the_blocks_around_it() {
    let harness = Harness::new().await;
    for output in &harness.outputs {
        harness.node.drop_member(output.index_on_blockchain());
    }
    let request = harness.request(Some(1_000));
    harness.adapter.build_tx(&request).await.expect_err("the ring node denies the coin");
    let before = harness.node.block_calls();
    harness.sync().await;
    let asked = harness.node.block_endpoints().split_off(before);
    assert!(!asked.is_empty(), "the coin in doubt was not checked again");
    assert!(!asked.contains(&ENDPOINT.to_owned()), "another node answers: {asked:?}");
}

#[tokio::test]
async fn a_rebuild_with_one_more_input_keeps_the_ring_of_the_first() {
    let harness = Harness::new().await;
    let mut offered = Vec::new();
    // At the slow rate one coin of 10,000 covers 1,000 and its fee.
    for (amount, inputs) in [(1_000, 1), (12_000, 2), (12_500, 2)] {
        let mut request = harness.request(Some(amount));
        request.fee = FeeSelection::Level { level: FeeLevel::Slow };
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
        let rings: BTreeSet<Vec<u64>> = rings_in(&signed).into_iter().collect();
        assert_eq!(rings.len(), inputs, "for {amount}");
        offered.push(rings);
    }
    assert!(offered[1].is_superset(&offered[0]), "the first coin keeps its ring: {offered:?}");
    assert_eq!(offered[2], offered[1], "both rings are kept from then on");
}

/// Puts the recorded coins where `first` says, on the chain and for the node that serves rings.
async fn placed_at(first: u64) -> Harness {
    let harness = Harness::unsynced(config()).await;
    let mut paid = recorded_block(&harness.recorded);
    paid.output_index_for_first_ringct_output = Some(first);
    for output in owned_in(&harness.recorded, paid.clone(), &[]) {
        harness.node.register_real(&output);
    }
    harness.node.serve(
        ChainBuilder::default().recorded(paid).run(harness.height + 1, CHAIN_BLOCKS, 1).finish(),
    );
    harness.sync().await;
    harness
}

#[tokio::test]
async fn bug_a_distribution_that_does_not_reach_the_coin_is_refused() {
    // The coin would be the newest member of its ring for everyone to see.
    let short = placed_at(20_000).await;
    let flat = placed_at(1_000).await;
    flat.node.distribute(|block| (block * 100).min(900));
    let misplaced = placed_at(1_000).await;
    misplaced.node.distribute(|block| 2_000 + block);
    let at_once = Harness::new().await;
    at_once.node.distribute(|_| 9_000);
    for (case, harness) in [
        ("counts that end below the coin", short),
        ("counts that stop growing below the coin", flat),
        ("counts that put the coin in an earlier block", misplaced),
        ("counts that put every output in the first block", at_once),
    ] {
        let request = harness.request(Some(1_000));
        let built = harness.adapter.build_tx(&request).await;
        assert!(built.is_err(), "{case}: expected no transaction, but it was built");
        assert!(harness.node.ring_requests().is_empty(), "{case}: a ring was asked for");
        assert!(stored_sends(&*harness.cursors).await.unwrap().is_none(), "{case}: and stored");

        let fetched = harness.node.distribution_calls();
        let _outcome = harness.adapter.build_tx(&request).await;
        assert_eq!(harness.node.distribution_calls(), fetched + 1, "{case}: another is fetched");
    }
}
