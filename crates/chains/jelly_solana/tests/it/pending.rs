use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, ChainAdapter as _, Clock as _, CursorBytes, CursorScope, CursorStore as _, Deadline,
    ReservationSlot, SignedTx, TxDetection, TxDirection, TxOutcome,
    test_util::{
        ControlledCursorStore, FailingClock, FakeClock, FakeEventSink, MemoryCursorStore, detected,
    },
};
use jelly_solana::{Method, SolanaAdapter, SolanaConfig};
use serde_json::json;

use crate::common::{
    self, Answer, FakeNode, Harness, PEER, native, owner_key, request, sent, statuses, stock_usdc,
    usdc,
};

async fn in_flight(harness: &Harness) -> SignedTx {
    let signed = sent(harness, &request(PEER, native(), 1_000)).await;
    harness.drain();
    harness.node.forget_calls();
    signed
}

#[tokio::test]
async fn refreshing_an_unchanged_watch_set_reads_no_stored_coverage_again() {
    let node = FakeNode::new();
    node.quiet();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = SolanaAdapter::new(
        node,
        Arc::<ControlledCursorStore>::clone(&cursors),
        Arc::new(FakeClock::default()),
        Vec::new(),
        None,
        SolanaConfig::default(),
    );
    let watched = [common::watched(7, common::OWNER)];
    adapter.set_watch_set(&watched).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1, "admission validates durable coverage");
    adapter.set_watch_set(&watched).await.unwrap();
    adapter.set_watch_set(&watched).await.unwrap();
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    assert_eq!(
        cursors.scan_read_count(),
        2,
        "unchanged watches must not duplicate the sync scan read"
    );
    let (first, second) =
        tokio::join!(adapter.set_watch_set(&watched), adapter.set_watch_set(&watched));
    first.unwrap();
    second.unwrap();
    assert_eq!(cursors.scan_read_count(), 2);
}

#[tokio::test]
async fn a_send_that_landed_is_reported_and_stops_being_followed() {
    let harness = Harness::priced().await;
    let signed = in_flight(&harness).await;
    harness.node.always(
        Method::GetSignatureStatuses,
        Answer::ok(&statuses(&[Some((common::SLOT - 5, "confirmed", false))])),
    );

    harness.sync().await.unwrap();
    let records = harness.records();
    let record = records.first().expect("a record");
    assert_eq!(record.txid, signed.txid);
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!(record.direction, TxDirection::Outgoing);
    assert_eq!(record.detection, TxDetection::Full);
    assert_eq!(record.amount, Amount::from_base_units(1_000));
    assert_eq!(record.counterparty.as_deref(), Some(PEER));
    assert_eq!(record.height, Some(common::SLOT - 5));
    assert_eq!(record.confirmations, 6);
    assert_eq!(record.fee, None, "the fee the submission recorded is not overwritten");
    assert_eq!(harness.adapter.in_flight(), 0, "a voted transaction needs no more watching");
}

#[tokio::test]
async fn a_send_that_landed_and_failed_is_reported_as_failed() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    harness.node.always(
        Method::GetSignatureStatuses,
        Answer::ok(&statuses(&[Some((common::SLOT, "finalized", true))])),
    );

    harness.sync().await.unwrap();
    let records = harness.records();
    let record = records.first().expect("a record");
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.fee, None, "the fee was charged, so the estimate stands");
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_token_send_that_landed_and_failed_settles_its_own_row_and_reads_as_the_walk_does() {
    let harness = Harness::priced().await;
    stock_usdc(&harness.node, 50_000_000, false);
    let signed = sent(&harness, &request(PEER, usdc(), 1_000_000)).await;
    harness.drain();
    harness.node.always(
        Method::GetSignatureStatuses,
        Answer::ok(&statuses(&[Some((common::SLOT, "finalized", true))])),
    );

    harness.sync().await.unwrap();
    let records = harness.records();
    let failure = records
        .iter()
        .find(|record| record.asset == native())
        .expect("the failure, as the signature walk reads it");
    assert_eq!(failure.txid, signed.txid);
    assert_eq!(failure.outcome, TxOutcome::Failed);
    assert_eq!(failure.amount, Amount::ZERO);
    let own_row = records
        .iter()
        .find(|record| record.asset == usdc())
        .expect("the row the submission wrote is settled");
    assert_eq!(own_row.outcome, TxOutcome::Failed);
    assert_eq!(own_row.amount, Amount::ZERO, "a failure never contributes to a total");
    assert_eq!(own_row.fee, Some(Amount::ZERO), "the fee was paid in SOL and is counted once");
    assert_eq!(own_row.rent, Some(Amount::ZERO), "a failed send opened no account");
    assert_eq!(own_row.height, Some(common::SLOT), "it no longer reads as pending");
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_send_seen_only_as_processed_stays_pending_until_a_vote() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    harness.node.always(
        Method::GetSignatureStatuses,
        Answer::ok(&statuses(&[Some((common::SLOT, "processed", false))])),
    );

    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "a processed block can still be skipped");
    assert_eq!(harness.adapter.in_flight(), 1, "so it is still watched");
}

#[tokio::test]
async fn a_send_with_no_status_is_resent_while_its_window_is_open() {
    let harness = Harness::priced().await;
    let signed = in_flight(&harness).await;
    harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    harness.node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));

    harness.sync().await.unwrap();
    let sends = harness.node.calls_to(Method::SendTransaction);
    assert_eq!(sends.len(), 1, "one resend");
    let call = &sends[0];
    assert!(call.contains(r#""skipPreflight":true"#), "{}", call.params);
    assert!(harness.records().is_empty(), "nothing has happened to report");
    assert_eq!(harness.adapter.in_flight(), 1);
}

#[tokio::test]
async fn a_send_whose_window_has_closed_is_reported_dead_with_no_fee() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    harness.node.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);

    harness.sync().await.unwrap();
    let records = harness.records();
    let record = records.first().expect("a record");
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.fee, Some(Amount::ZERO), "nothing was charged");
    assert_eq!(
        record.timestamp,
        Some(harness.clock.now_secs().unwrap()),
        "it is timed at the moment the wallet gave up on it"
    );
    assert_eq!(record.height, None, "it never reached a block");
    assert_eq!(record.amount, Amount::from_base_units(1_000), "what was attempted");
    assert_eq!(harness.adapter.in_flight(), 0);
    assert_eq!(harness.node.count(Method::SendTransaction), 0, "a dead transaction is not resent");
}

/// One endpoint, two nodes. The one that reads the tip is past the window, and the one that has no
/// status yet is not.
#[tokio::test]
async fn bug_a_missing_status_from_a_node_that_is_behind_proves_nothing() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    harness.node.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);
    let silent_at =
        |slot: u64| Answer::ok(&json!({ "context": { "slot": slot }, "value": [null] }));
    harness.node.always(Method::GetSignatureStatuses, silent_at(common::SLOT - 1));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "it may have landed in the window's last block");

    harness.node.forget_calls();
    harness.node.always(Method::GetSignatureStatuses, silent_at(common::SLOT));
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0, "no node past the window has it");
    let listing = &harness.node.calls_to(Method::GetSignaturesForAddress)[0];
    let least_slot = format!(r#""minContextSlot":{}"#, common::SLOT);
    assert!(listing.contains(&least_slot), "a node behind the tip lists nothing: {listing:?}");
}

#[tokio::test]
async fn bug_a_listing_from_a_node_that_is_behind_proves_nothing() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    harness.node.set_tip(common::SLOT + 400, common::EXPIRY_HEIGHT + 390);
    let silent = json!({ "context": { "slot": common::SLOT + 400 }, "value": [null] });
    harness.node.always(Method::GetSignatureStatuses, Answer::ok(&silent));
    harness.node.reach(common::SLOT + 399);
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "the listing may miss the window's last blocks");

    harness.node.reach(common::SLOT + 400);
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_tip_far_behind_shortens_no_send() {
    for (slot, block_height) in [
        (common::SLOT, common::BLOCK_HEIGHT - 1_000),
        (common::SLOT - 20_000, common::BLOCK_HEIGHT - 20_000),
    ] {
        let harness = Harness::priced().await;
        in_flight(&harness).await;
        harness.node.always(Method::SendTransaction, Answer::Unreachable);
        harness.node.set_tip(slot, block_height);
        harness.sync().await.unwrap();
        harness.node.set_tip(common::SLOT, common::EXPIRY_HEIGHT);
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "its window is still open");
        assert!(harness.records().is_empty());
    }
}

#[tokio::test]
async fn bug_a_window_an_endpoint_makes_far_too_long_still_ends() {
    let mut harness = Harness::priced().await;
    let blockhash = json!({ "blockhash": common::BLOCKHASH, "lastValidBlockHeight": common::SLOT });
    let blockhash = Answer::ok(&common::contextual(&blockhash));
    harness.node.always(Method::GetLatestBlockhash, blockhash);
    in_flight(&harness).await;
    let silent = json!({ "context": { "slot": common::SLOT + 10_000 }, "value": [null] });
    for (blocks, followed) in [(0, 1), (1, 1), (9_151, 1), (9_152, 0)] {
        if blocks == 9_151 {
            harness = Harness::over(SolanaConfig::default(), harness.cursors);
            harness.node.priced();
            harness.watch_owner().await.unwrap();
        }
        harness.node.always(Method::SendTransaction, Answer::Unreachable);
        harness.node.always(Method::GetSignatureStatuses, Answer::ok(&silent));
        harness.node.set_tip(common::SLOT + blocks, common::BLOCK_HEIGHT + blocks);
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), followed, "{blocks} blocks later");
    }
}

#[tokio::test]
async fn bug_a_window_an_endpoint_cuts_short_ends_no_payment_that_can_still_land() {
    let harness = Harness::priced().await;
    harness.sync().await.unwrap();
    let blockhash = json!({
        "blockhash": common::BLOCKHASH,
        "lastValidBlockHeight": common::BLOCK_HEIGHT + 1,
    });
    let blockhash = Answer::ok(&common::contextual(&blockhash));
    harness.node.always(Method::GetLatestBlockhash, blockhash);
    in_flight(&harness).await;
    for (block_height, followed) in [(common::EXPIRY_HEIGHT, 1), (common::EXPIRY_HEIGHT + 1, 0)] {
        harness.node.set_tip(common::SLOT, block_height);
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), followed, "at {block_height}");
    }
}

/// The app can close between a broadcast and the record of it.
#[tokio::test]
async fn bug_a_payment_that_was_never_recorded_is_listed_after_a_restart() {
    let original = Harness::priced().await;
    let signed = in_flight(&original).await;
    let restarted = Harness::over(SolanaConfig::default(), Arc::clone(&original.cursors));
    restarted.node.priced();
    restarted.watch_owner().await.unwrap();
    for harness in [&original, &restarted] {
        harness.node.always(Method::SendTransaction, Answer::Unreachable);
        harness.sync().await.unwrap();
        let [row] = detected(&harness.drain()).try_into().expect("the payment");
        assert!(row.is_only_broadcast(), "{row:?}");
        assert_eq!(
            (row.txid, row.outcome, row.direction, row.timestamp, row.fee),
            (signed.txid.clone(), TxOutcome::Unknown, TxDirection::Outgoing, None, None)
        );
        assert_eq!(
            (row.asset, row.amount, row.counterparty.as_deref()),
            (native(), Amount::from_base_units(1_000), Some(PEER))
        );
    }
}

#[tokio::test]
async fn bug_a_send_older_than_the_nodes_ledger_is_not_reported_dead_on_its_silence() {
    let harness = Harness::priced().await;
    harness.node.always(
        Method::GetLatestBlockhash,
        Answer::ok(&common::contextual(&json!({
            "blockhash": common::BLOCKHASH,
            "lastValidBlockHeight": common::BLOCK_HEIGHT - 1_000_000,
        }))),
    );
    in_flight(&harness).await;

    harness.node.archive_answers(Answer::Unreachable);
    harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    harness.sync().await.unwrap();
    let records = harness.records();
    assert!(
        records.iter().all(|record| record.outcome != TxOutcome::Failed),
        "the send may have landed in a block the node has dropped, and a user told it failed pays \
         again: {records:?}"
    );
}

#[tokio::test]
async fn a_send_with_no_status_that_is_listed_for_its_payer_is_reported_landed() {
    let harness = Harness::priced().await;
    let signed = in_flight(&harness).await;
    harness.node.at(
        Method::GetSignaturesForAddress,
        common::OWNER,
        Answer::ok(&json!([{ "signature": signed.txid.value(), "slot": 7, "err": null }])),
    );
    harness.node.always(Method::GetTransaction, Answer::Unreachable);
    harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    harness.node.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);

    harness.sync().await.expect_err("the walk cannot read the transaction");
    let records = harness.records();
    let landed: Vec<_> = records.iter().map(|record| (record.outcome, record.height)).collect();
    assert_eq!(landed, [(TxOutcome::Success, Some(7))]);
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_dead_send_is_left_untimed_when_the_clock_cannot_be_read() {
    let node = FakeNode::new();
    node.priced();
    let adapter = SolanaAdapter::new(
        Arc::<FakeNode>::clone(&node),
        Arc::new(MemoryCursorStore::new()),
        Arc::new(FailingClock),
        Vec::new(),
        None,
        SolanaConfig::default(),
    );
    adapter.set_watch_set(&[common::watched(7, common::OWNER)]).await.unwrap();

    let unsigned = adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
    adapter.broadcast(&signed).await.unwrap();
    node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    node.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);

    let events = FakeEventSink::new();
    adapter.sync(Deadline::NEVER, &events).await.unwrap();
    let records = events.records();
    let record = records.first().expect("a record for the dead send");
    assert_eq!(record.outcome, TxOutcome::Failed);
    assert_eq!(record.fee, Some(Amount::ZERO));
    assert_eq!(record.timestamp, None, "an unreadable clock is not the epoch");
    assert_eq!(adapter.in_flight(), 0);
}

#[tokio::test]
async fn the_window_is_judged_on_the_block_height_and_not_the_slot() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
    harness.node.set_tip(common::EXPIRY_HEIGHT * 2, common::EXPIRY_HEIGHT);

    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "still in flight at exactly the last valid height");
    assert_eq!(harness.adapter.in_flight(), 1);
}

/// The store refuses to drop a payment whose last row it lost.
#[tokio::test]
async fn bug_a_payment_whose_end_was_lost_is_reported_again() {
    let reverted = Some((common::SLOT, "finalized", true));
    for (asset, status, ended) in [(native(), None, 1), (usdc(), reverted, 2)] {
        for has_restarted in [false, true] {
            let answer_the_end = |harness: &Harness| {
                stock_usdc(&harness.node, 50_000_000, false);
                harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[status])));
                harness.node.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);
            };
            let mut harness = Harness::priced().await;
            stock_usdc(&harness.node, 50_000_000, false);
            sent(&harness, &request(PEER, asset, 1_000)).await;
            answer_the_end(&harness);
            harness.cursors.reservation_refusal().store(true, Ordering::SeqCst);
            harness.sync().await.expect_err("the store refuses the end");
            harness.drain();

            harness.cursors.reservation_refusal().store(false, Ordering::SeqCst);
            if has_restarted {
                harness = Harness::over(SolanaConfig::default(), Arc::clone(&harness.cursors));
                harness.node.priced();
                answer_the_end(&harness);
                harness.watch_owner().await.unwrap();
            }
            for rows in [ended, 0] {
                harness.sync().await.unwrap();
                let records = harness.records();
                assert_eq!(records.len(), rows, "{asset:?}, restarted: {has_restarted}");
                assert!(records.iter().all(|record| record.outcome == TxOutcome::Failed));
            }
        }
    }
}

#[tokio::test]
async fn a_send_is_followed_up_again_after_a_restart() {
    let cursors = Arc::new(MemoryCursorStore::new());
    let signature = {
        let harness = Harness::over(SolanaConfig::default(), Arc::clone(&cursors));
        harness.node.priced();
        harness.watch_owner().await.unwrap();
        let signed = in_flight(&harness).await;
        signed.txid.value().to_owned()
    };

    let restarted = Harness::over(SolanaConfig::default(), cursors);
    restarted.node.priced();
    restarted.watch_owner().await.unwrap();
    assert_eq!(restarted.adapter.in_flight(), 1, "the send was read back in");
    restarted.node.always(
        Method::GetSignatureStatuses,
        Answer::ok(&statuses(&[Some((common::SLOT, "finalized", false))])),
    );

    restarted.sync().await.unwrap();
    let records = restarted.records();
    let record = records.first().expect("a record");
    assert_eq!(record.txid.value(), signature);
    assert_eq!(record.outcome, TxOutcome::Success);
    assert_eq!(restarted.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_discarded_build_stops_being_followed() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    assert_eq!(harness.adapter.in_flight(), 1);

    let tracker = harness.adapter.pending_tracker().expect("a pending tracker");
    tracker.discard(&unsigned).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);

    tracker.discard(&unsigned).await.unwrap();
}

#[tokio::test]
async fn an_abandoned_build_ages_out_of_the_pending_set() {
    let harness = Harness::priced().await;
    let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
    harness.adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
    harness.node.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);

    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);
    assert!(harness.records().is_empty(), "an unsent build is not a failed transaction");
}

mod endpoints {
    use std::slice;
    use std::time::Duration;

    use async_trait::async_trait;
    use jelly_net::NetError;
    use jelly_solana::{Answered, BroadcastReply, RpcCall, SolanaNode};

    use super::*;

    const BEHIND_SLOT: u64 = common::SLOT - 8;
    const BEHIND_HEIGHT: u64 = common::EXPIRY_HEIGHT - 2;

    /// Status reads reach an endpoint a few blocks behind, and everything else one past the
    /// send's last valid block height.
    #[derive(Debug)]
    struct TwoEndpoints {
        ahead: Arc<FakeNode>,
        behind: Arc<FakeNode>,
    }

    impl TwoEndpoints {
        fn serving(&self, calls: &[RpcCall]) -> &FakeNode {
            if calls.iter().any(|call| call.method() == Method::GetSignatureStatuses) {
                &self.behind
            } else {
                &self.ahead
            }
        }
    }

    #[async_trait]
    impl SolanaNode for TwoEndpoints {
        async fn call(&self, call: &RpcCall) -> Result<Answered, NetError> {
            self.serving(slice::from_ref(call)).call(call).await
        }

        async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
            self.serving(calls).batch(calls).await
        }

        async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, NetError> {
            self.serving(calls).archive(calls).await
        }

        async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, NetError> {
            self.ahead.broadcast(call).await
        }
    }

    #[tokio::test]
    async fn an_endpoints_silence_is_judged_against_its_own_block_height() {
        let ahead = FakeNode::new();
        ahead.priced();
        let behind = FakeNode::new();
        behind.priced();
        behind.set_tip(BEHIND_SLOT, BEHIND_HEIGHT);
        behind.always(
            Method::GetSignatureStatuses,
            Answer::ok(&json!({ "context": { "slot": BEHIND_SLOT }, "value": [null] })),
        );
        let clock = Arc::new(FakeClock::default());
        let adapter = SolanaAdapter::new(
            Arc::new(TwoEndpoints { ahead: Arc::clone(&ahead), behind }),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
            Vec::new(),
            None,
            SolanaConfig::default(),
        );
        adapter.set_watch_set(&[common::watched(7, common::OWNER)]).await.unwrap();

        let unsigned = adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[owner_key()]).unwrap();
        ahead.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
        adapter.broadcast(&signed).await.unwrap();
        ahead.set_tip(common::SLOT, common::EXPIRY_HEIGHT + 1);

        let events = FakeEventSink::new();
        adapter.sync(clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();
        let failed: Vec<_> = events
            .records()
            .into_iter()
            .filter(|record| record.outcome == TxOutcome::Failed)
            .collect();
        assert!(
            failed.is_empty() && adapter.in_flight() == 1,
            "expected the send to stay in flight, because the endpoint that had no status for it \
             is at height {BEHIND_HEIGHT}, inside the window ending at {}; it was reported failed \
             as {failed:?} and {} sends are still followed",
            common::EXPIRY_HEIGHT,
            adapter.in_flight()
        );
    }
}

#[tokio::test]
async fn an_address_that_leaves_the_watch_set_takes_its_sends_with_it() {
    let harness = Harness::priced().await;
    in_flight(&harness).await;
    assert_eq!(harness.adapter.in_flight(), 1);
    harness.watch(&[common::watched(8, common::RECORDED)]).await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn unreadable_stored_sends_block_every_build_broadcast_and_pass() {
    let original = Harness::priced().await;
    let signed = in_flight(&original).await;
    for bytes in [
        b"not json".as_slice(),
        br#"{"version":99,"pending":[]}"#,
        br#"{"version":1,"pending":[{}]}"#,
    ] {
        let cursors = Arc::new(MemoryCursorStore::new());
        cursors
            .reserve(
                CursorScope::Address(7),
                ReservationSlot::SolanaSends,
                CursorBytes::copied(bytes),
            )
            .await
            .unwrap();
        let restarted = Harness::over(SolanaConfig::default(), Arc::clone(&cursors));
        restarted.node.priced();
        assert!(restarted.watch_owner().await.is_err());
        assert!(restarted.watch_owner().await.is_err());
        restarted.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap_err();
        restarted.adapter.broadcast(&signed).await.unwrap_err();
        restarted.sync().await.unwrap_err();
        assert!(restarted.node.calls_to(Method::SendTransaction).is_empty());
        assert_eq!(cursors.reserve_count(), 1);
        assert!(
            cursors
                .load_reservation(CursorScope::Address(7), ReservationSlot::SolanaSends)
                .await
                .unwrap()
                .unwrap()
                .with_bytes(|stored| stored == bytes)
        );
    }
}
