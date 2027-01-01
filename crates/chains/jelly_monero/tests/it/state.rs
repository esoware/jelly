use std::collections::BTreeMap;
use std::future::ready;
use std::mem::take;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, ChainAdapter as _, Clock as _, CursorBytes, SendAmount, TxDirection, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, records},
};
use jelly_monero::{ENTRY, MoneroAdapter, MoneroConfig, test_util::account_balance};
use monero_address::SubaddressIndex;
use parking_lot::Mutex;

use crate::common::{
    CHAIN_BLOCKS, ChainBuilder, FakeNode, Harness, PRIMARY_ID, base_chain, config, fixture_adapter,
    owned_in, payment, recorded_block, reopen, reopen_generated, replace_scan, stored_scan,
    stranger, watched,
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
async fn a_wider_window_at_the_next_unlock_reads_the_blocks_again_and_keeps_the_balance() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();

    let wider = MoneroConfig { lookahead_major: 20, lookahead_minor: 500, ..config() };
    let reopened = reopen(&harness, harness.account.clone(), harness.height, wider).await;
    assert_eq!(account_balance(&reopened, 0).total(), held);

    let read = harness.node.blocks_served() as u64;
    let events = FakeEventSink::new();
    reopened.sync(harness.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    let read_again = harness.node.blocks_served() as u64 - read;
    assert_eq!(read_again, harness.tip - harness.height + 1, "every block is read again");
    assert_eq!(account_balance(&reopened, 0).total(), held, "and nothing counts twice");
}

#[tokio::test]
async fn bug_a_restore_height_past_the_tip_is_not_a_finished_restore() {
    let harness = Harness::new().await;
    let ahead = reopen(&harness, harness.account.clone(), harness.tip + 1_000, config()).await;
    let deadline = harness.clock.deadline_in(Duration::from_secs(30));
    let progress = ahead.sync(deadline, &FakeEventSink::new()).await.unwrap();
    assert!(!progress.is_history_complete, "nothing is being read: {progress:?}");
}

#[tokio::test]
async fn bug_a_coin_spent_in_blocks_a_raised_birthday_skips_is_not_counted() {
    let partial = MoneroConfig { blocks_per_pass: 6, batch_blocks: 3, ..config() };
    let harness = Harness::unsynced(partial).await;
    let one_output = Amount::from(harness.recorded.output_amount);
    let spent = harness.height + 10;
    let image = harness.own_key_images()[0];
    harness.node.serve(
        ChainBuilder::default()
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

const DAY_SECS: i64 = 86_400;
const TWO_DAYS_OF_BLOCKS: u64 = 1_440;

/// The height that the engine stores for a phrase generated then, and the likely one.
fn heights_at(unix_secs: i64) -> (u64, u64) {
    let range = ENTRY.height_range_at(unix_secs).expect("monero is scanned from a height");
    (*range.start(), range.start().midpoint(*range.end()))
}

fn generated_at(harness: &Harness, age_days: i64) -> i64 {
    harness.clock.now_secs().expect("the fake clock always answers") - age_days * DAY_SECS
}

/// Where each request for blocks starts, from now on.
fn starts_asked_for(node: &FakeNode) -> Arc<Mutex<Vec<u64>>> {
    let starts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&starts);
    node.hook_blocks(move |range| {
        seen.lock().push(*range.start());
        Box::pin(ready(()))
    });
    starts
}

async fn open(harness: &Harness, restore_height: u64, generated: Option<i64>) -> MoneroAdapter {
    reopen_generated(harness, harness.account.clone(), restore_height, generated, config()).await
}

async fn run_pass(harness: &Harness, adapter: &MoneroAdapter) {
    let deadline = harness.clock.deadline_in(Duration::from_secs(30));
    adapter.sync(deadline, &FakeEventSink::new()).await.expect("the pass succeeds");
}

#[tokio::test]
async fn a_generated_wallet_is_scanned_from_two_days_before_its_phrase() {
    // The clock was ahead of the chain at the creation, or the estimate has gained on it since.
    for (age_days, blocks_behind) in [(0, 0), (30, 0), (0, 5_000), (30, 5_000)] {
        let harness = Harness::unsynced(config()).await;
        let generated = generated_at(&harness, age_days);
        let (stored, likely) = heights_at(generated);
        let born_at = likely - blocks_behind;
        harness.node.set_tip(born_at + age_days.unsigned_abs() * 720);
        let starts = starts_asked_for(&harness.node);

        let adapter = open(&harness, stored, Some(generated)).await;
        run_pass(&harness, &adapter).await;
        assert_eq!(
            *starts.lock(),
            [born_at - TWO_DAYS_OF_BLOCKS],
            "{age_days} days old and {blocks_behind} blocks behind"
        );
    }
}

#[tokio::test]
async fn a_generated_wallet_skips_nothing_once_the_clock_was_set_back() {
    let harness = Harness::unsynced(config()).await;
    let generated = generated_at(&harness, -1);
    let (stored, likely) = heights_at(generated);
    harness.node.set_tip(likely);
    let starts = starts_asked_for(&harness.node);

    let adapter = open(&harness, stored, Some(generated)).await;
    run_pass(&harness, &adapter).await;
    assert_eq!(*starts.lock(), [stored], "nothing says when the phrase was generated");
}

#[tokio::test]
async fn a_generated_wallet_goes_on_where_it_stopped_and_reads_from_a_height_the_user_sets() {
    let harness = Harness::unsynced(config()).await;
    let generated = generated_at(&harness, 0);
    let (stored, likely) = heights_at(generated);
    let first = likely - TWO_DAYS_OF_BLOCKS;
    let blocks = ChainBuilder::default().run(first, TWO_DAYS_OF_BLOCKS + 1, 1);
    harness.node.serve(blocks.finish());
    harness.node.set_tip(likely);
    let starts = starts_asked_for(&harness.node);

    let opened = open(&harness, stored, Some(generated)).await;
    let rebuilt_meanwhile = open(&harness, stored, Some(generated)).await;
    run_pass(&harness, &opened).await;
    assert_eq!(take(&mut *starts.lock()).first(), Some(&first));

    let reopened = open(&harness, stored, Some(generated)).await;
    for adapter in [&opened, &rebuilt_meanwhile, &reopened] {
        run_pass(&harness, adapter).await;
        assert!(starts.lock().is_empty(), "no block is read twice");
    }

    let set_by_user = stored + 1_000;
    let moved = open(&harness, set_by_user, None).await;
    run_pass(&harness, &moved).await;
    assert_eq!(*starts.lock(), [set_by_user]);
}

#[tokio::test]
async fn a_scan_that_began_or_was_lost_skips_no_blocks() {
    let partial = MoneroConfig { blocks_per_pass: 6, batch_blocks: 3, ..config() };
    let harness = Harness::with(partial).await;
    let held = account_balance(&harness.adapter, 0).total();
    assert!(held > Amount::ZERO);
    let generated = Some(generated_at(&harness, 0));
    let starts = starts_asked_for(&harness.node);

    let begun = open(&harness, harness.height, generated).await;
    run_pass(&harness, &begun).await;
    assert_eq!(take(&mut *starts.lock()).first(), Some(&(harness.height + 6)));
    assert_eq!(account_balance(&begun, 0).total(), held);

    replace_scan(&*harness.cursors, CursorBytes::copied(b"unreadable")).await.unwrap();
    let lost = open(&harness, harness.height, generated).await;
    run_pass(&harness, &lost).await;
    assert_eq!(starts.lock().first(), Some(&harness.height));
    assert_eq!(account_balance(&lost, 0).total(), held);
}

type History =
    BTreeMap<(String, i64), (TxDirection, Amount, Option<Amount>, Option<u64>, Option<i64>)>;

/// The store keeps one row per address and transaction, with the last record's values.
fn history(events: &[WalletEvent]) -> History {
    records(events)
        .into_iter()
        .map(|record| {
            let row =
                (record.direction, record.amount, record.fee, record.height, record.timestamp);
            ((record.txid.value().to_owned(), record.address_id), row)
        })
        .collect()
}

#[tokio::test]
async fn a_rescan_and_a_fresh_restore_report_the_history_the_wallet_saw() {
    const SUBADDRESS_ID: i64 = 8;
    let harness = Harness::unsynced(config()).await;
    let subaddress = harness.account.address(0, 1);
    let watches =
        [watched(PRIMARY_ID, 0, 0, &harness.primary), watched(SUBADDRESS_ID, 0, 1, &subaddress)];
    harness.adapter.set_watch_set(&watches).await.unwrap();
    let (_, mut events) = harness.sync().await;

    let to_stranger = payment(&stranger().address(0, 0), 1_000);
    let mut sweep = payment(&subaddress, 0);
    sweep.amount = SendAmount::Max;
    let mut chain = base_chain(harness.height);
    let mut height = harness.tip;
    for request in [to_stranger, sweep] {
        harness.clock.advance(Duration::from_secs(601));
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
        harness.adapter.broadcast(&signed).await.unwrap();
        height += 1;
        chain = chain.landed(height, 1, &signed);
        let mined = chain.blocks().last().expect("the block just mined").clone();
        let index = SubaddressIndex::new(0, 1).expect("a subaddress");
        for output in owned_in(&harness.recorded, mined, &[index]) {
            harness.node.register_real(&output);
        }
        chain = chain.run(height + 1, 10, 1);
        height += 10;
        harness.node.serve(chain.blocks().to_vec());
        harness.node.set_tip(height);
        events.extend(harness.sync().await.1);
    }
    let live = history(&events);
    assert_eq!(live.len(), 4, "a receipt, a send, and both ends of a sweep: {live:?}");

    let subaddresses = harness.adapter.subaddresses().expect("monero mints subaddresses");
    subaddresses.register_window(9, 9).await.unwrap();
    let (_, rescanned) = harness.sync().await;
    assert_eq!(history(&rescanned), live, "after a rescan");

    let restored = fixture_adapter(
        Arc::<FakeNode>::clone(&harness.node),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&harness.clock),
        config(),
    )
    .await;
    restored.set_watch_set(&watches).await.unwrap();
    let events = FakeEventSink::new();
    restored.sync(harness.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert_eq!(history(&events.drain()), live, "after a restore from the seed");
}
