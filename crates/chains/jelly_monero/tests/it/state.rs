use std::time::Duration;

use jelly_core::{Amount, ChainAdapter as _, Clock as _, CursorBytes, test_util::FakeEventSink};
use jelly_monero::{MoneroConfig, test_util::account_balance};

use crate::common::{
    CHAIN_BLOCKS, ChainBuilder, Harness, config, recorded_block, reopen, replace_scan, stored_scan,
    stranger,
};

#[tokio::test]
async fn a_restart_keeps_the_balance_without_scanning_again() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();
    assert!(held > Amount::ZERO);

    let before = harness.node.block_calls();
    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    assert_eq!(
        account_balance(&reopened, 0).total(),
        held,
        "the balance is there the moment the wallet unlocks"
    );
    assert_eq!(harness.node.block_calls(), before, "restoring reads no blocks");
}

#[tokio::test]
async fn a_higher_birthday_keeps_the_scan_and_a_lower_one_restarts_it() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();

    let higher = reopen(&harness, harness.account.clone(), harness.height + 100, config()).await;
    assert_eq!(
        account_balance(&higher, 0).total(),
        held,
        "a birthday above the one already scanned loses nothing"
    );

    let lower = reopen(&harness, harness.account.clone(), harness.height - 1, config()).await;
    assert_eq!(
        account_balance(&lower, 0).total(),
        Amount::ZERO,
        "a birthday below it uncovers blocks never scanned, so the scan starts again"
    );
}

#[tokio::test]
async fn a_blob_belonging_to_another_account_is_discarded() {
    let harness = Harness::new().await;
    assert!(account_balance(&harness.adapter, 0).total() > Amount::ZERO);
    assert!(stored_scan(&*harness.cursors).await.unwrap().is_some());

    let reopened = reopen(&harness, stranger(), harness.height, config()).await;
    assert_eq!(
        account_balance(&reopened, 0).total(),
        Amount::ZERO,
        "another account's scan state is not this account's balance"
    );
}

/// Offsets follow the scan blob layout in `src/cursor.rs`, with an 82-byte header and
/// 40 bytes per recent block.
fn with_every_output_twice(blob: &[u8]) -> Vec<u8> {
    let u32_at = |offset: usize| {
        u32::from_le_bytes(blob[offset..offset + 4].try_into().expect("four bytes"))
    };
    let count_at = 86 + u32_at(82) as usize * 40;
    let outputs = u32_at(count_at);
    assert_ne!(outputs, 0, "the fixture wallet owns no outputs");

    let tail = &blob[count_at + 4..];
    let mut forged = blob[..count_at].to_vec();
    forged.extend_from_slice(&(outputs * 2).to_le_bytes());
    forged.extend_from_slice(tail);
    forged.extend_from_slice(tail);
    forged
}

#[tokio::test]
async fn a_blob_that_names_the_same_output_twice_is_discarded() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();
    assert!(held > Amount::ZERO);

    let blob = stored_scan(&*harness.cursors).await.unwrap().expect("a checkpoint was written");
    let forged = blob.with_bytes(with_every_output_twice);
    replace_scan(&*harness.cursors, CursorBytes::new(forged)).await.unwrap();

    let reopened = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    assert_eq!(
        account_balance(&reopened, 0).total(),
        Amount::ZERO,
        "a doubled output is not a doubled balance"
    );

    let events = FakeEventSink::new();
    reopened.sync(harness.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(account_balance(&reopened, 0).total(), held, "and the rescan finds the truth");
}

#[tokio::test]
async fn a_wider_subaddress_window_forces_a_rescan_at_the_next_unlock() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();

    let wider = MoneroConfig { lookahead_major: 20, lookahead_minor: 500, ..config() };
    let reopened = reopen(&harness, harness.account.clone(), harness.height, wider).await;
    assert_eq!(
        account_balance(&reopened, 0).total(),
        Amount::ZERO,
        "blocks scanned without the wider window have to be scanned again"
    );

    let events = FakeEventSink::new();
    reopened.sync(harness.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(
        account_balance(&reopened, 0).total(),
        held,
        "and the rescan finds exactly what the narrower window did"
    );
}

#[tokio::test]
async fn bug_a_coin_spent_in_blocks_a_raised_birthday_skips_is_not_counted() {
    let partial = MoneroConfig { blocks_per_pass: 6, batch_blocks: 3, ..config() };
    let harness = Harness::unsynced(partial).await;
    let one_output = Amount::from(harness.recorded.output_amount);
    let spent = harness.height + 10;
    let image = harness.own_key_images()[0];
    harness.node.serve(
        ChainBuilder::new([0; 32])
            .recorded(recorded_block(&harness.recorded))
            .run(harness.height + 1, 9, 1)
            .spending(spent, 1, [0xee; 32], &[image], 900)
            .run(spent + 1, CHAIN_BLOCKS - 10, 1)
            .finish(),
    );
    harness.sync().await;
    assert_eq!(
        account_balance(&harness.adapter, 0).total(),
        Amount::from(harness.recorded.output_amount * 2),
        "the restore found both coins and has not reached the block that spends one"
    );

    let raised = reopen(&harness, harness.account.clone(), harness.height + 100, config()).await;
    let events = FakeEventSink::new();
    raised.sync(harness.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    let total = account_balance(&raised, 0).total();
    assert!(
        total <= one_output,
        "expected the coin spent in block {spent} not to count, since the wallet never read that \
         block, but it holds {total:?} of coins worth {one_output:?} each"
    );
}
