use std::path::Path;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainId, Clock as _, ReplacedTx, TokenId, TxCall, TxDetection, TxDirection,
    TxId, TxOutcome, TxRecord,
};
use jelly_store::{
    ChainStatePatch, MinedTx, Store, StoreError, TX_PAGE_SIZE, TxFilter, TxGroup, TxGroupFilter,
    TxRow, TxWrite,
};
use rusqlite::Connection;

use crate::common::{self, group_filter, record};

async fn write(store: &Store, txs: Vec<TxRecord>) -> Result<Vec<TxWrite>, StoreError> {
    store.transact(move |writer| txs.iter().map(|record| writer.put_tx(record)).collect()).await
}

fn txids(rows: &[TxRow]) -> Vec<String> {
    rows.iter().map(|row| row.txid.clone()).collect()
}

const PAGE_SIZE: usize = TX_PAGE_SIZE as usize;

#[tokio::test]
async fn a_record_round_trips_without_a_confirmation_count() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "records").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qrecords").await;

    let stored = TxRecord::builder(
        AssetId::Native(ChainId::Bitcoin),
        address.id,
        TxId::new(ChainId::Bitcoin, "abc"),
        TxDirection::Outgoing,
        Amount::ZERO,
    )
    .fee(Amount::from_base_units(210))
    .rent(Amount::from_base_units(330))
    .counterparty("bc1qother")
    .call(Some(TxCall::Approval))
    .outcome(TxOutcome::Failed)
    .detection(TxDetection::BalanceDelta)
    .confirmed_at(800_000, Some(1_700_000_000), 800_010)
    .build();
    write(&harness.store, vec![stored]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.address_id, address.id);
    assert_eq!(row.txid, "abc");
    assert_eq!(row.chain, ChainId::Bitcoin);
    assert_eq!(row.asset, AssetId::Native(ChainId::Bitcoin));
    assert_eq!(row.direction, TxDirection::Outgoing);
    assert_eq!(row.outcome, TxOutcome::Failed);
    assert_eq!(row.detection, TxDetection::BalanceDelta);
    assert_eq!(row.amount, Amount::ZERO);
    assert_eq!(row.fee, Some(Amount::from_base_units(210)));
    assert_eq!(row.rent, Some(Amount::from_base_units(330)));
    assert_eq!(row.counterparty.as_deref(), Some("bc1qother"));
    assert_eq!(row.call, Some(TxCall::Approval));
    assert_eq!(row.height, Some(800_000));
    assert_eq!(row.timestamp_unix_secs, Some(1_700_000_000));
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.next_cursor, None);
}

#[tokio::test]
async fn a_sighting_without_a_rent_keeps_the_one_stored() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "rent").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Solana, "owner").await;
    let sighting = |rent: Option<u128>| {
        let mut builder = TxRecord::builder(
            AssetId::Token(TokenId::UsdtSpl.into()),
            address.id,
            TxId::new(ChainId::Solana, "opening"),
            TxDirection::Outgoing,
            Amount::from_base_units(1_000_000),
        );
        if let Some(rent) = rent {
            builder = builder.rent(Amount::from_base_units(rent));
        }
        builder.build()
    };
    let stored_rent = async || {
        let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
        page.rows.first().expect("one row").rent
    };

    write(&harness.store, vec![sighting(Some(2_039_280))]).await.unwrap();
    write(&harness.store, vec![sighting(None)]).await.unwrap();
    assert_eq!(stored_rent().await, Some(Amount::from_base_units(2_039_280)));
    write(&harness.store, vec![sighting(Some(0))]).await.unwrap();
    assert_eq!(stored_rent().await, Some(Amount::ZERO));
}

#[tokio::test]
async fn a_height_that_only_stands_in_never_moves_a_stored_one() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "stand-in").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ton, "UQowner").await;
    let sighting = |tip: Option<u64>| {
        let builder = TxRecord::builder(
            AssetId::Native(ChainId::Ton),
            address.id,
            TxId::new(ChainId::Ton, "payment"),
            TxDirection::Outgoing,
            Amount::from_base_units(5),
        );
        match tip {
            Some(tip) => builder.confirmed_at(tip, Some(1_700_000_000), tip).stand_in_height(),
            None => builder.seen_at(1_700_000_000),
        }
        .build()
    };
    for (tip, expected) in [(None, None), (Some(100), Some(100)), (Some(9_000), Some(100))] {
        write(&harness.store, vec![sighting(tip)]).await.unwrap();
        let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
        assert_eq!(page.rows[0].height, expected, "{tip:?}");
        assert_eq!(page.rows[0].has_stand_in_height, expected.is_some(), "{tip:?}");
    }
    let mut mined = sighting(None);
    mined.height = Some(101);
    write(&harness.store, vec![mined, sighting(Some(9_000))]).await.unwrap();
    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    assert_eq!((page.rows[0].height, page.rows[0].has_stand_in_height), (Some(101), false));
}

#[tokio::test]
async fn only_a_record_of_the_whole_transaction_takes_a_stored_fee_away() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "payers").await;
    for (chain, is_whole, expected) in [
        (ChainId::Bitcoin, true, None),
        (ChainId::Tron, true, None),
        (ChainId::Bitcoin, false, Some(7)),
        (ChainId::Tron, false, Some(7)),
    ] {
        let name = format!("{chain}{is_whole}");
        let address = common::address(&harness.store, wallet.id, chain, &name).await;
        let sighting = |fee: Option<u128>| {
            let mut builder = TxRecord::builder(
                AssetId::Native(chain),
                address.id,
                TxId::new(chain, &name),
                TxDirection::Outgoing,
                Amount::from_base_units(1_000),
            );
            if is_whole {
                builder = builder.whole();
            }
            if let Some(fee) = fee {
                builder = builder.fee(Amount::from_base_units(fee));
            }
            builder.build()
        };
        write(&harness.store, vec![sighting(Some(7)), sighting(None)]).await.unwrap();
        let rows = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
        let row = rows.iter().find(|row| row.txid == name).expect("the row");
        assert_eq!(row.fee.map(Amount::base_units), expected, "{name}");
    }
}

#[tokio::test]
async fn a_speed_up_keeps_the_transaction_it_pays_for_through_later_sightings() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "speed").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Litecoin, "ltc1qspeed").await;
    let child = |pays_for: Option<&str>, height: Option<u64>| {
        let mut builder = TxRecord::builder(
            AssetId::Native(ChainId::Litecoin),
            address.id,
            TxId::new(ChainId::Litecoin, "child"),
            TxDirection::SelfTransfer,
            Amount::ZERO,
        )
        .fee(Amount::from_base_units(9_000));
        if let Some(parent) = pays_for {
            builder = builder.pays_for(TxId::new(ChainId::Litecoin, parent));
        }
        if let Some(height) = height {
            builder = builder.confirmed_at(height, Some(1_700_000_000), height);
        }
        builder.build()
    };
    write(&harness.store, vec![child(Some("parent"), None)]).await.unwrap();
    write(&harness.store, vec![child(None, Some(2_800_000))]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.pays_for.as_deref(), Some("parent"), "a later sighting cannot unsee it");
    assert_eq!(row.height, Some(2_800_000));

    // The address it paid was deleted, so it is a payment now.
    let payment = TxRecord::builder(
        AssetId::Native(ChainId::Litecoin),
        address.id,
        TxId::new(ChainId::Litecoin, "child"),
        TxDirection::Outgoing,
        Amount::from_base_units(50_000),
    )
    .not_a_speed_up()
    .build();
    write(&harness.store, vec![payment]).await.unwrap();
    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!((row.pays_for.as_deref(), row.amount.base_units()), (None, 50_000));
}

#[tokio::test]
async fn a_token_call_adds_its_fee_to_the_transfers_it_logged_in_either_order() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "calls").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Tron, "Tcaller").await;
    let transfer = |txid: &str, units: u128, to: &str| {
        TxRecord::builder(
            AssetId::Token(TokenId::UsdtTrc20.into()),
            address.id,
            TxId::new(ChainId::Tron, txid),
            TxDirection::Outgoing,
            Amount::from_base_units(units),
        )
        .counterparty(to)
    };
    for (txid, is_call_last) in [("logged-first", true), ("called-first", false)] {
        // The token charges 3 on top.
        let logged = transfer(txid, 103, "Tpaid").build();
        let called =
            transfer(txid, 100, "Tcalled").fee(Amount::from_base_units(9)).read_from_call().build();
        let order = if is_call_last { [logged, called] } else { [called, logged] };
        for record in order {
            write(&harness.store, vec![record]).await.unwrap();
        }
        let rows = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
        let row = rows.iter().find(|row| row.txid == txid).expect("the row");
        assert_eq!(row.amount.base_units(), 103, "{txid}");
        assert_eq!(row.fee.map(Amount::base_units), Some(9), "{txid}");
        assert_eq!(row.counterparty.as_deref(), Some("Tpaid"), "{txid}");
    }

    let reverted =
        transfer("logged-first", 0, "Tcalled").outcome(TxOutcome::Failed).read_from_call().build();
    write(&harness.store, vec![reverted]).await.unwrap();
    let rows = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
    let row = rows.iter().find(|row| row.txid == "logged-first").expect("the row");
    assert_eq!((row.outcome, row.amount.base_units()), (TxOutcome::Failed, 103));
}

#[tokio::test]
async fn a_utxo_returning_to_the_mempool_loses_its_mined_position() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "reorg").await;
    for chain in [
        ChainId::Bitcoin,
        ChainId::Litecoin,
        ChainId::BitcoinCash,
        ChainId::Dogecoin,
        ChainId::Zcash,
    ] {
        let address = common::address(&harness.store, wallet.id, chain, "owned").await;
        let sighting = TxRecord::builder(
            AssetId::Native(chain),
            address.id,
            TxId::new(chain, "reorganized"),
            TxDirection::Incoming,
            Amount::from_base_units(5_000),
        )
        .whole();
        let first_stored = harness.clock.now_secs().unwrap();
        write(
            &harness.store,
            vec![sighting.clone().confirmed_at(100, Some(1_700_000_000), 110).build()],
        )
        .await
        .unwrap();
        harness.clock.advance(Duration::from_secs(60));
        write(&harness.store, vec![sighting.clone().build()]).await.unwrap();
        let filter = TxFilter { address_id: Some(address.id), ..TxFilter::new(wallet.id) };
        let page = harness.store.list_txs(filter.clone()).await.unwrap();
        let row = page.rows.first().expect("the transaction returned to pending history");
        assert_eq!(row.height, None);
        assert_eq!(
            row.timestamp_unix_secs,
            Some(first_stored),
            "the block's time goes, and the first sighting shows"
        );
        write(&harness.store, vec![sighting.confirmed_at(111, Some(1_700_000_100), 111).build()])
            .await
            .unwrap();
        let page = harness.store.list_txs(filter).await.unwrap();
        assert_eq!(page.rows.len(), 1);
        let row = page.rows.first().unwrap();
        assert_eq!(row.height, Some(111));
        assert_eq!(row.timestamp_unix_secs, Some(1_700_000_100));
    }
}

#[tokio::test]
async fn a_mempool_sighting_keeps_the_time_a_send_was_broadcast() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "broadcast").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Litecoin, "ltc1qsend").await;
    let send = TxRecord::builder(
        AssetId::Native(ChainId::Litecoin),
        address.id,
        TxId::new(ChainId::Litecoin, "sent"),
        TxDirection::Outgoing,
        Amount::from_base_units(5_000),
    );
    write(
        &harness.store,
        vec![send.clone().outcome(TxOutcome::Unknown).seen_at(1_700_000_000).build()],
    )
    .await
    .unwrap();
    write(&harness.store, vec![send.whole().build()]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.height, None);
    assert_eq!(row.timestamp_unix_secs, Some(1_700_000_000));
}

#[tokio::test]
async fn a_whole_tron_record_without_a_block_keeps_the_mined_position() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "unplaced").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Tron, "Towner").await;
    let sighting = TxRecord::builder(
        AssetId::Native(ChainId::Tron),
        address.id,
        TxId::new(ChainId::Tron, "placed"),
        TxDirection::Outgoing,
        Amount::from_base_units(5_000),
    )
    .whole();
    let mined = sighting.clone().confirmed_at(100, Some(1_700_000_000), 110).build();
    write(&harness.store, vec![mined, sighting.build()]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!((row.height, row.timestamp_unix_secs), (Some(100), Some(1_700_000_000)));
}

#[tokio::test]
async fn an_unmined_sighting_without_a_time_was_first_seen_when_stored() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "first-seen").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qseen").await;
    let first_seen = harness.clock.now_secs().unwrap();
    write(&harness.store, vec![record(address.id, "incoming", None)]).await.unwrap();
    harness.clock.advance(Duration::from_secs(60));
    write(&harness.store, vec![record(address.id, "incoming", None)]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.timestamp_unix_secs, Some(first_seen), "a later sighting does not move it");

    write(&harness.store, vec![record(address.id, "incoming", Some(1_700_000_500))]).await.unwrap();
    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.timestamp_unix_secs, Some(1_700_000_500), "the block's time replaces it");
}

#[tokio::test]
async fn a_balance_delta_cannot_downgrade_a_decoded_self_transfer() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "decoding").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Solana, "owner").await;
    let weak = TxRecord::builder(
        AssetId::Native(ChainId::Solana),
        address.id,
        TxId::new(ChainId::Solana, "inner-transfer"),
        TxDirection::Outgoing,
        Amount::ZERO,
    )
    .detection(TxDetection::BalanceDelta)
    .fee(Amount::from_base_units(5_000))
    .confirmed_at(102, None, 102)
    .build();
    let full = TxRecord::builder(
        AssetId::Native(ChainId::Solana),
        address.id,
        TxId::new(ChainId::Solana, "inner-transfer"),
        TxDirection::SelfTransfer,
        Amount::from_base_units(10_000),
    )
    .confirmed_at(101, Some(1_700_000_000), 101)
    .build();
    write(&harness.store, vec![weak.clone()]).await.unwrap();
    write(&harness.store, vec![full]).await.unwrap();
    write(&harness.store, vec![weak]).await.unwrap();
    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().unwrap();
    assert_eq!(row.direction, TxDirection::SelfTransfer);
    assert_eq!(row.detection, TxDetection::Full);
    assert_eq!(row.amount, Amount::from_base_units(10_000));
    assert_eq!(row.fee, Some(Amount::from_base_units(5_000)));
    assert_eq!(row.height, Some(102));
    assert_eq!(row.timestamp_unix_secs, Some(1_700_000_000));
}

fn placeholder(address_id: i64, direction: TxDirection, eth: u128, tip: u64) -> TxRecord {
    TxRecord::builder(
        AssetId::Native(ChainId::Ethereum),
        address_id,
        TxId::new(ChainId::Ethereum, format!("delta:{direction}:{eth}:{tip}")),
        direction,
        Amount::from_base_units(eth * ETH),
    )
    .detection(TxDetection::BalanceDelta)
    .outcome(TxOutcome::Unknown)
    .confirmed_at(tip, None, tip)
    .build()
}

fn transfer(
    address_id: i64,
    txid: &str,
    direction: TxDirection,
    wei: u128,
    height: u64,
) -> TxRecord {
    TxRecord::builder(
        AssetId::Native(ChainId::Ethereum),
        address_id,
        TxId::new(ChainId::Ethereum, txid),
        direction,
        Amount::from_base_units(wei),
    )
    .confirmed_at(height, Some(1_700_000_000), height)
    .build()
}

const ETH: u128 = 1_000_000_000_000_000_000;

#[tokio::test]
async fn a_transaction_drops_only_the_placeholder_it_names() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "placeholders").await;
    let owner = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let other = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xother").await;
    let mut undecoded = transfer(owner.id, "undecoded", TxDirection::Incoming, ETH, 104);
    undecoded.detection = TxDetection::BalanceDelta;
    write(
        &harness.store,
        vec![
            placeholder(owner.id, TxDirection::Incoming, 1, 105),
            placeholder(owner.id, TxDirection::Incoming, 1, 130),
            placeholder(other.id, TxDirection::Incoming, 1, 105),
            undecoded,
        ],
    )
    .await
    .unwrap();

    let mut payment = transfer(owner.id, "payment", TxDirection::Incoming, ETH, 100);
    payment.replaces = Some(TxId::new(ChainId::Ethereum, "delta:incoming:1:105"));
    let mut send = transfer(owner.id, "send", TxDirection::Outgoing, ETH, 101);
    send.replaces = Some(TxId::new(ChainId::Ethereum, "undecoded"));
    for _ in 0..2 {
        write(&harness.store, vec![payment.clone(), send.clone()]).await.unwrap();
        let mut kept = txids(&harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows);
        kept.sort();
        assert_eq!(
            kept,
            ["delta:incoming:1:105", "delta:incoming:1:130", "payment", "send", "undecoded"],
            "a record drops the placeholder it names on its own address, and never a transaction"
        );
    }
}

/// The third version changed only rows, so undoing the later ones leaves the second's schema.
fn rewind_to_v2(directory: &Path) {
    let connection = Connection::open(common::db_path(directory)).expect("the file opens");
    connection
        .execute_batch(
            "DROP INDEX idx_txs_unmined; DROP INDEX idx_txs_replaced; \
             DROP INDEX idx_txs_chain_time; \
             DROP TABLE custom_tokens; DROP TABLE hidden_assets; \
             ALTER TABLE wallet_chain_state DROP COLUMN is_history_complete; \
             ALTER TABLE balances DROP COLUMN held; \
             ALTER TABLE txs DROP COLUMN has_stand_in_height; \
             ALTER TABLE txs DROP COLUMN replaced_txid; \
             ALTER TABLE txs DROP COLUMN is_cancel; \
             ALTER TABLE txs DROP COLUMN reference; \
             ALTER TABLE txs DROP COLUMN call;",
        )
        .expect("the later versions' tables and column drop");
    connection.pragma_update(None, "user_version", 2).expect("the version is stamped");
}

/// 0.5.0 stored none with a balance change, and shows when it saw one nowhere else.
#[tokio::test]
async fn bug_a_balance_change_without_a_time_shows_when_it_was_seen() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "undated").await;
    let owner = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let seen = harness.clock.now_secs().unwrap();
    let change = placeholder(owner.id, TxDirection::Incoming, 1, 102);
    let mut mined = transfer(owner.id, "mined", TxDirection::Incoming, ETH, 100);
    mined.timestamp = None;
    write(&harness.store, vec![change, mined]).await.unwrap();
    for (txid, timestamp) in [("delta:incoming:1:102", Some(seen)), ("mined", None)] {
        let filter = TxFilter { txid: Some(txid.to_owned()), ..TxFilter::new(wallet.id) };
        let page = harness.store.list_txs(filter).await.unwrap();
        assert_eq!(page.rows[0].timestamp_unix_secs, timestamp, "{txid}");
    }
}

#[tokio::test]
async fn an_upgrade_drops_the_placeholders_stored_beside_their_transactions() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "placeholders").await;
    let owner = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let mut send = transfer(owner.id, "send", TxDirection::Outgoing, ETH - 21_000, 101);
    send.fee = Some(Amount::from_base_units(21_000));
    let payment = transfer(owner.id, "payment", TxDirection::Incoming, ETH, 100);
    write(&harness.store, vec![payment, send]).await.unwrap();
    harness.clock.advance(Duration::from_secs(5));
    write(
        &harness.store,
        vec![
            placeholder(owner.id, TxDirection::Incoming, 1, 102),
            placeholder(owner.id, TxDirection::Incoming, 1, 103),
            placeholder(owner.id, TxDirection::Outgoing, 1, 102),
        ],
    )
    .await
    .unwrap();
    write(&harness.store, vec![transfer(owner.id, "later", TxDirection::Incoming, 2 * ETH, 200)])
        .await
        .unwrap();
    harness.clock.advance(Duration::from_secs(600));
    write(&harness.store, vec![placeholder(owner.id, TxDirection::Incoming, 2, 260)])
        .await
        .unwrap();

    let closed = harness.close().await;
    rewind_to_v2(&closed.directory);
    let reopened = closed.open().await;
    let mut kept = txids(&reopened.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows);
    kept.sort();
    assert_eq!(
        kept,
        ["delta:incoming:1:103", "delta:incoming:2:260", "later", "payment", "send"],
        "each transaction takes the one placeholder recorded beside it, and a later change \
         keeps its own"
    );
}

#[tokio::test]
async fn an_upgrade_leaves_a_bitcoin_family_fee_on_one_row_and_clears_the_zcash_fees() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "fees").await;
    let [first, second, change] = ["bc1qfirst", "bc1qsecond", "bc1qchange"];
    let mut bitcoin = Vec::new();
    for address in [first, second, change] {
        bitcoin
            .push(common::address(&harness.store, wallet.id, ChainId::Bitcoin, address).await.id);
    }
    let zcash = common::address(&harness.store, wallet.id, ChainId::Zcash, "t1fees").await;
    let ton = common::address(&harness.store, wallet.id, ChainId::Ton, "UQfees").await;
    let fee = Amount::from_base_units(7);
    let row =
        |chain: ChainId, address_id: i64, txid: &str, direction: TxDirection, amount: u128| {
            TxRecord::builder(
                AssetId::Native(chain),
                address_id,
                TxId::new(chain, txid),
                direction,
                Amount::from_base_units(amount),
            )
            .fee(fee)
            .build()
        };
    let mut failed = row(ChainId::Zcash, zcash.id, "failed", TxDirection::Outgoing, 0);
    failed.outcome = TxOutcome::Failed;
    failed.fee = Some(Amount::ZERO);
    let rows = vec![
        row(ChainId::Bitcoin, bitcoin[0], "received", TxDirection::Incoming, 1_000),
        row(ChainId::Bitcoin, bitcoin[0], "sent", TxDirection::Outgoing, 1_000),
        row(ChainId::Bitcoin, bitcoin[2], "sent", TxDirection::Incoming, 500),
        row(ChainId::Bitcoin, bitcoin[0], "pooled", TxDirection::Outgoing, 3_000),
        row(ChainId::Bitcoin, bitcoin[1], "pooled", TxDirection::Outgoing, 5_000),
        row(ChainId::Bitcoin, bitcoin[2], "pooled", TxDirection::Incoming, 500),
        row(ChainId::Zcash, zcash.id, "zcash", TxDirection::Outgoing, 1_000),
        failed,
        row(ChainId::Ton, ton.id, "ton", TxDirection::Incoming, 1_000),
    ];
    write(&harness.store, rows).await.unwrap();

    let closed = harness.close().await;
    rewind_to_v2(&closed.directory);
    let reopened = closed.open().await;
    let rows = reopened.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
    let mut fees: Vec<(&str, i64, Option<u128>)> = rows
        .iter()
        .map(|row| (row.txid.as_str(), row.address_id, row.fee.map(Amount::base_units)))
        .collect();
    fees.sort_unstable();
    assert_eq!(
        fees,
        [
            ("failed", zcash.id, Some(0)),
            ("pooled", bitcoin[0], None),
            ("pooled", bitcoin[1], Some(7)),
            ("pooled", bitcoin[2], None),
            ("received", bitcoin[0], None),
            ("sent", bitcoin[0], Some(7)),
            ("sent", bitcoin[2], None),
            ("ton", ton.id, Some(7)),
            ("zcash", zcash.id, None),
        ],
        "one Bitcoin row keeps each fee, a TON wallet pays to take a payment in, and Zcash \
         reads its fees again"
    );
}

#[tokio::test]
async fn a_write_says_whether_the_row_was_already_there() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "sightings").await;
    let address =
        common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qsightings").await;
    let other = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qelsewhere").await;

    let first = write(
        &harness.store,
        vec![record(address.id, "seen", None), record(address.id, "seen", Some(1_700_000_000))],
    )
    .await
    .unwrap();
    assert_eq!(first, vec![TxWrite::Inserted, TxWrite::Updated], "the repeat finds the row");

    let again = write(
        &harness.store,
        vec![
            record(address.id, "seen", Some(1_700_000_000)),
            record(other.id, "seen", None),
            record(other.id, "new", None),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        again,
        vec![TxWrite::Unchanged, TxWrite::Updated, TxWrite::Inserted],
        "another address's share of a known transaction is no news, and a new one is"
    );
}

#[tokio::test]
async fn a_record_that_says_nothing_new_leaves_its_row_unchanged() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "repeats").await;
    let owner = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let eth = AssetId::Native(ChainId::Ethereum);
    let transfer = TxRecord::builder(
        eth,
        owner.id,
        TxId::new(ChainId::Ethereum, "transfer"),
        TxDirection::Outgoing,
        Amount::from_base_units(500),
    )
    .counterparty("0xpeer");
    let one = async |record: TxRecord| write(&harness.store, vec![record]).await.unwrap()[0];

    let fee = Amount::from_base_units(9);
    let mined = || transfer.clone().confirmed_at(100, Some(1_700_000_000), 100);
    assert_eq!(one(mined().fee(fee).build()).await, TxWrite::Inserted);
    assert_eq!(one(mined().fee(fee).build()).await, TxWrite::Unchanged);
    assert_eq!(one(mined().build()).await, TxWrite::Unchanged, "a log carries no fee");
    let sent = transfer.clone().outcome(TxOutcome::Unknown).build();
    assert_eq!(one(sent).await, TxWrite::Unchanged, "a late record of the send");
    let other_fee = Amount::from_base_units(10);
    assert_eq!(one(mined().fee(other_fee).build()).await, TxWrite::Updated);

    let placeholder = TxId::new(ChainId::Ethereum, "balance-change");
    let moved = TxRecord::builder(
        eth,
        owner.id,
        placeholder.clone(),
        TxDirection::Outgoing,
        Amount::from_base_units(509),
    )
    .detection(TxDetection::BalanceDelta)
    .outcome(TxOutcome::Unknown)
    .build();
    assert_eq!(one(moved).await, TxWrite::Inserted);
    let mut explained = mined().fee(other_fee).build();
    explained.replaces = Some(placeholder);
    assert_eq!(one(explained.clone()).await, TxWrite::Updated, "the placeholder went");
    assert_eq!(one(explained).await, TxWrite::Unchanged);
}

#[tokio::test]
async fn a_call_to_a_token_contract_is_dropped_beside_the_token_row_that_paid_its_fee() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "calls").await;
    let owner = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let elsewhere =
        common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xelsewhere").await;
    let eth = AssetId::Native(ChainId::Ethereum);
    let usdt = AssetId::Token(TokenId::UsdtErc20.into());
    let row = |address_id: i64, asset: AssetId, txid: &str, amount: u128, fee: Option<u128>| {
        let counterparty = match asset {
            AssetId::Native(_) => TokenId::UsdtErc20.contract(),
            AssetId::Token(_) => "0xpeer",
        };
        let mut builder = TxRecord::builder(
            asset,
            address_id,
            TxId::new(ChainId::Ethereum, txid),
            TxDirection::Outgoing,
            Amount::from_base_units(amount),
        )
        .counterparty(counterparty);
        if let Some(fee) = fee {
            builder = builder.fee(Amount::from_base_units(fee));
        }
        builder.build()
    };

    write(&harness.store, vec![row(owner.id, eth, "call-first", 0, Some(9))]).await.unwrap();
    write(&harness.store, vec![row(owner.id, usdt, "call-first", 500, Some(9))]).await.unwrap();
    let token_first = write(
        &harness.store,
        vec![
            row(owner.id, usdt, "token-first", 500, Some(9)),
            row(owner.id, eth, "token-first", 0, Some(9)),
        ],
    )
    .await
    .unwrap();
    assert_eq!(token_first, vec![TxWrite::Inserted, TxWrite::Updated], "the call is no news");
    let mut reverted = vec![
        row(owner.id, eth, "reverted", 0, Some(9)),
        row(owner.id, usdt, "reverted", 0, Some(12)),
    ];
    for record in &mut reverted {
        record.outcome = TxOutcome::Failed;
    }
    write(&harness.store, reverted).await.unwrap();

    let mut router = row(owner.id, eth, "router", 0, Some(9));
    router.counterparty = Some(String::from("0xrouter"));
    write(
        &harness.store,
        vec![
            row(owner.id, usdt, "unpaid", 500, None),
            row(owner.id, eth, "unpaid", 0, Some(9)),
            row(owner.id, usdt, "moved", 500, Some(9)),
            row(owner.id, eth, "moved", 7, Some(9)),
            row(owner.id, usdt, "apart", 500, Some(9)),
            row(elsewhere.id, eth, "apart", 0, Some(9)),
            row(owner.id, usdt, "router", 500, Some(9)),
            router,
        ],
    )
    .await
    .unwrap();

    let filter = TxFilter { asset: Some(eth), ..TxFilter::new(wallet.id) };
    let mut kept = txids(&harness.store.list_txs(filter).await.unwrap().rows);
    kept.sort();
    assert_eq!(
        kept,
        ["apart", "moved", "router", "unpaid"],
        "a row that moved coin or called another contract, a token row with no fee, and \
         another address keep theirs"
    );
    let filter = TxFilter { asset: Some(usdt), ..TxFilter::new(wallet.id) };
    assert_eq!(harness.store.list_txs(filter).await.unwrap().rows.len(), 7);
}

#[tokio::test]
async fn an_unknown_outcome_does_not_erase_a_recorded_one() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "outcome").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qoutcome").await;
    let sighting = |outcome: TxOutcome| {
        TxRecord::builder(
            AssetId::Native(ChainId::Bitcoin),
            address.id,
            TxId::new(ChainId::Bitcoin, "settled"),
            TxDirection::Outgoing,
            Amount::from_base_units(1_000),
        )
        .outcome(outcome)
    };

    let failed = sighting(TxOutcome::Failed).build();
    write(&harness.store, vec![failed]).await.unwrap();
    let located = sighting(TxOutcome::Unknown).confirmed_at(800_000, None, 800_000).build();
    write(&harness.store, vec![located]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.height, Some(800_000), "the second sighting is written");
    assert_eq!(
        row.outcome,
        TxOutcome::Failed,
        "a sighting that does not know the outcome erased the one already recorded"
    );
}

#[tokio::test]
async fn a_record_whose_asset_is_on_another_chain_is_refused() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "chains").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qchains").await;
    let foreign = TxRecord::builder(
        AssetId::Token(TokenId::UsdtErc20.into()),
        address.id,
        TxId::new(ChainId::Ethereum, "foreign"),
        TxDirection::Incoming,
        Amount::from_base_units(1),
    )
    .build();

    let error = write(&harness.store, vec![foreign]).await.expect_err("wrong chain");
    assert!(matches!(error, StoreError::Rejected { entity: "transaction", .. }), "{error:?}");
}

#[tokio::test]
async fn filters_narrow_by_chain_asset_address_txid_and_direction() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "filters").await;
    let btc = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qfilters").await;
    let eth = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xfilters").await;

    let token = TxRecord::builder(
        AssetId::Token(TokenId::UsdtErc20.into()),
        eth.id,
        TxId::new(ChainId::Ethereum, "token"),
        TxDirection::Outgoing,
        Amount::from_base_units(5),
    )
    .confirmed_at(21_000_000, Some(1_700_000_100), 21_000_000)
    .build();
    let native = TxRecord::builder(
        AssetId::Native(ChainId::Ethereum),
        eth.id,
        TxId::new(ChainId::Ethereum, "native"),
        TxDirection::Incoming,
        Amount::from_base_units(7),
    )
    .confirmed_at(21_000_001, Some(1_700_000_200), 21_000_001)
    .build();
    write(
        &harness.store,
        vec![
            record(btc.id, "mined", Some(1_700_000_000)),
            record(btc.id, "unmined", None),
            token,
            native,
        ],
    )
    .await
    .unwrap();

    let base = TxFilter::new(wallet.id);
    assert_eq!(harness.store.list_txs(base.clone()).await.unwrap().rows.len(), 4);

    let by_chain = TxFilter { chain: Some(ChainId::Bitcoin), ..base.clone() };
    assert_eq!(harness.store.list_txs(by_chain).await.unwrap().rows.len(), 2);

    let by_asset =
        TxFilter { asset: Some(AssetId::Token(TokenId::UsdtErc20.into())), ..base.clone() };
    assert_eq!(txids(&harness.store.list_txs(by_asset).await.unwrap().rows), vec!["token"]);

    let by_address = TxFilter { address_id: Some(eth.id), ..base.clone() };
    assert_eq!(harness.store.list_txs(by_address).await.unwrap().rows.len(), 2);

    let by_txid = TxFilter { txid: Some(String::from("mined")), ..base.clone() };
    assert_eq!(txids(&harness.store.list_txs(by_txid).await.unwrap().rows), vec!["mined"]);

    let by_direction = TxFilter { direction: Some(TxDirection::Outgoing), ..base };
    assert_eq!(txids(&harness.store.list_txs(by_direction).await.unwrap().rows), vec!["token"]);
}

#[tokio::test]
async fn a_transaction_lists_the_same_whether_or_not_its_chain_is_named() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "one").await;
    let first = common::address(store, wallet.id, ChainId::Ethereum, "0xfirst").await.id;
    let second = common::address(store, wallet.id, ChainId::Ethereum, "0xsecond").await.id;
    let row = |address_id, asset, txid: &str, direction| {
        let txid = TxId::new(ChainId::Ethereum, txid);
        TxRecord::builder(asset, address_id, txid, direction, Amount::from_base_units(5))
    };
    let native = AssetId::Native(ChainId::Ethereum);
    let [usdt, usdc] =
        [TokenId::UsdtErc20, TokenId::UsdcErc20].map(|token| AssetId::Token(token.into()));
    let sent = |asset| row(first, asset, "one", TxDirection::Outgoing).counterparty("0xpeer");
    let rows = vec![
        sent(usdt).confirmed_at(100, Some(300), 100).build(),
        row(second, usdt, "one", TxDirection::Incoming).confirmed_at(100, Some(300), 100).build(),
        sent(usdc).confirmed_at(100, Some(400), 100).build(),
        sent(native).seen_at(200).build(),
        row(first, native, "other", TxDirection::Outgoing).seen_at(500).build(),
    ];
    write(store, rows).await.unwrap();

    for direction in [None, Some(TxDirection::Outgoing), Some(TxDirection::Incoming)] {
        let txid = Some(String::from("one"));
        let filter = TxFilter { txid: txid.clone(), direction, ..TxFilter::new(wallet.id) };
        let named = TxFilter { chain: Some(ChainId::Ethereum), ..filter.clone() };
        let unnamed = store.list_txs(filter).await.unwrap();
        assert_eq!(store.list_txs(named).await.unwrap(), unnamed, "{direction:?}");
        if direction.is_none() {
            let assets: Vec<AssetId> = unnamed.rows.iter().map(|row| row.asset).collect();
            assert_eq!(assets, [native, usdc, usdt, usdt], "the pending one is first");
        }

        let filter = TxGroupFilter { txid, direction, ..group_filter(wallet.id) };
        let named = TxGroupFilter { chain: Some(ChainId::Ethereum), ..filter.clone() };
        let unnamed = store.list_tx_groups(filter).await.unwrap();
        assert_eq!(store.list_tx_groups(named).await.unwrap(), unnamed, "{direction:?}");
    }
}

#[tokio::test]
async fn the_newest_mined_leave_out_what_no_block_holds_and_hidden_tokens() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "mined").await;
    let owner = common::address(store, wallet.id, ChainId::Ethereum, "0xowner").await.id;
    let other = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qother").await.id;
    let mined = |n: u64| {
        let mut mined = transfer(owner, &format!("mined-{n}"), TxDirection::Incoming, 1, n);
        mined.timestamp = Some(1_700_000_000 + n.cast_signed());
        mined
    };
    let mut hidden = mined(1_000);
    hidden.asset = AssetId::Token(TokenId::UsdtErc20.into());
    let mut pending = mined(2_000);
    pending.height = None;
    let mut rows: Vec<TxRecord> = (0..=u64::from(TX_PAGE_SIZE)).map(mined).collect();
    rows.extend([hidden, pending, record(other, "elsewhere", Some(1_800_000_000))]);
    write(store, rows).await.unwrap();
    store.set_token_hidden(wallet.id, TokenId::UsdtErc20.into(), true).await.unwrap();

    let listed: Vec<(String, u64)> = store
        .newest_mined(wallet.id, ChainId::Ethereum)
        .await
        .unwrap()
        .into_iter()
        .map(|MinedTx { txid, height }| (txid, height))
        .collect();
    let newest = (1..=u64::from(TX_PAGE_SIZE)).rev().map(|n| (format!("mined-{n}"), n));
    assert_eq!(listed, newest.collect::<Vec<_>>());
}

#[tokio::test]
async fn a_record_with_no_time_of_its_own_is_ordered_by_when_it_was_seen() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "ordering").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qorder").await;

    write(&harness.store, vec![record(address.id, "old", Some(1_500_000_000))]).await.unwrap();
    write(&harness.store, vec![record(address.id, "just-seen", None)]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    assert_eq!(txids(&page.rows), vec!["just-seen", "old"]);
}

#[tokio::test]
async fn the_last_page_reports_no_next_position() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "exact").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qexact").await;
    let mut rows = Vec::new();
    for n in 0..i64::from(TX_PAGE_SIZE) {
        rows.push(record(address.id, &format!("row-{n}"), Some(1_700_000_000 + n)));
    }
    write(&harness.store, rows).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    assert_eq!(page.rows.len(), PAGE_SIZE);
    assert_eq!(page.next_cursor, None, "a full page that ends the set has no next position");
}

#[tokio::test]
async fn a_row_inserted_between_pages_is_neither_skipped_nor_repeated() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "stability").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qstable").await;

    let total = i64::from(TX_PAGE_SIZE) + 2;
    let mut rows = Vec::new();
    for n in 0..total {
        rows.push(record(address.id, &format!("old-{n}"), Some(1_700_000_000 + n)));
    }
    write(&harness.store, rows).await.unwrap();
    let newest_first: Vec<String> = (0..total).rev().map(|n| format!("old-{n}")).collect();

    let first = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    assert_eq!(txids(&first.rows), newest_first[..PAGE_SIZE]);
    let cursor = first.next_cursor.expect("there is more");

    write(&harness.store, vec![record(address.id, "fresh", Some(1_700_000_900))]).await.unwrap();

    let second = harness
        .store
        .list_txs(TxFilter { cursor: Some(cursor), ..TxFilter::new(wallet.id) })
        .await
        .unwrap();
    assert_eq!(txids(&second.rows), vec!["old-1", "old-0"]);
    assert_eq!(second.next_cursor, None);
}

#[tokio::test]
async fn rows_that_share_a_timestamp_still_page_apart() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "ties").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qties").await;

    let mut tied: Vec<String> = (0..TX_PAGE_SIZE + 2).map(|n| format!("tied-{n}")).collect();
    let rows = tied.iter().map(|txid| record(address.id, txid, Some(1_700_000_000))).collect();
    write(&harness.store, rows).await.unwrap();

    let mut seen = Vec::new();
    let mut next = None;
    loop {
        let page = harness
            .store
            .list_txs(TxFilter { cursor: next, ..TxFilter::new(wallet.id) })
            .await
            .unwrap();
        seen.extend(txids(&page.rows));
        next = page.next_cursor;
        if next.is_none() {
            break;
        }
    }
    seen.sort_unstable();
    tied.sort_unstable();
    assert_eq!(seen, tied);
}

fn share(
    address_id: i64,
    txid: &str,
    direction: TxDirection,
    amount: u128,
    counterparty: &str,
    timestamp: Option<i64>,
) -> TxRecord {
    let builder = TxRecord::builder(
        AssetId::Native(ChainId::Bitcoin),
        address_id,
        TxId::new(ChainId::Bitcoin, txid),
        direction,
        Amount::from_base_units(amount),
    )
    .fee(Amount::from_base_units(1_000))
    .counterparty(counterparty);
    match timestamp {
        Some(stamp) => builder.confirmed_at(800_000, Some(stamp), 800_000).build(),
        None => builder.build(),
    }
}

fn summary(group: &TxGroup) -> (String, TxDirection, Vec<i64>) {
    let txid = group.members[0].row.txid.clone();
    (txid, group.direction, group.members.iter().map(|member| member.row.address_id).collect())
}

#[tokio::test]
async fn a_transaction_several_addresses_share_lists_once_with_the_wallets_direction() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "grouped").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qfirst").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qsecond").await;
    let stranger = "bc1qstranger";
    write(
        &harness.store,
        vec![
            share(first.id, "pooled", TxDirection::Outgoing, 50_000, stranger, Some(10)),
            share(second.id, "pooled", TxDirection::Outgoing, 70_000, stranger, Some(10)),
            share(first.id, "moved", TxDirection::Outgoing, 5_000, "bc1qsecond", Some(20)),
            share(second.id, "moved", TxDirection::Incoming, 5_000, "bc1qfirst", Some(20)),
            share(first.id, "paid", TxDirection::Incoming, 3_000, stranger, Some(30)),
            share(second.id, "paid", TxDirection::Incoming, 4_000, stranger, Some(30)),
        ],
    )
    .await
    .unwrap();

    let page = harness.store.list_tx_groups(group_filter(wallet.id)).await.unwrap();
    assert_eq!(page.groups.len(), 3);
    let both = vec![first.id, second.id];
    assert_eq!(
        page.groups.iter().map(summary).collect::<Vec<_>>(),
        [
            (String::from("paid"), TxDirection::Incoming, both.clone()),
            (String::from("moved"), TxDirection::SelfTransfer, both.clone()),
            (String::from("pooled"), TxDirection::Outgoing, both),
        ]
    );
    assert!(
        page.groups.iter().flat_map(|group| &group.members).all(|member| {
            member.is_counterparty_own
                == matches!(member.row.counterparty.as_deref(), Some("bc1qfirst" | "bc1qsecond"))
        }),
        "a member knows whether it names another address of the wallet's"
    );

    let rows = harness
        .store
        .list_txs(TxFilter { address_id: Some(second.id), ..TxFilter::new(wallet.id) })
        .await
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 3, "an address's view keeps its own rows");

    for (direction, txid) in [
        (TxDirection::Outgoing, "pooled"),
        (TxDirection::SelfTransfer, "moved"),
        (TxDirection::Incoming, "paid"),
    ] {
        let filtered = harness
            .store
            .list_tx_groups(TxGroupFilter { direction: Some(direction), ..group_filter(wallet.id) })
            .await
            .unwrap();
        assert_eq!(filtered.groups.len(), 1, "{direction:?}");
        assert_eq!(filtered.groups.first().map(summary).map(|(id, ..)| id).as_deref(), Some(txid));
    }
}

#[tokio::test]
async fn a_group_pages_by_its_first_row_and_keeps_its_mined_position() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "paging").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qone").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qtwo").await;
    write(&harness.store, vec![share(first.id, "early", TxDirection::Incoming, 1, "x", None)])
        .await
        .unwrap();
    harness.clock.advance(Duration::from_secs(60));
    let mut newer = vec![share(first.id, "late", TxDirection::Incoming, 1, "x", None)];
    for n in 1..TX_PAGE_SIZE {
        let txid = format!("newer-{n}");
        newer.push(share(first.id, &txid, TxDirection::Incoming, 1, "x", None));
    }
    write(&harness.store, newer).await.unwrap();
    harness.clock.advance(Duration::from_secs(60));
    write(&harness.store, vec![share(second.id, "early", TxDirection::Incoming, 1, "x", None)])
        .await
        .unwrap();

    let filter = group_filter(wallet.id);
    let first_page = harness.store.list_tx_groups(filter.clone()).await.unwrap();
    let order: Vec<String> = first_page.groups.iter().map(|group| summary(group).0).collect();
    assert_eq!(order.len(), PAGE_SIZE);
    assert!(order.iter().any(|txid| txid == "late"));
    assert!(!order.iter().any(|txid| txid == "early"), "the early transaction keeps its place");
    let rest = harness
        .store
        .list_tx_groups(TxGroupFilter { cursor: first_page.next_cursor, ..filter.clone() })
        .await
        .unwrap();
    assert_eq!(rest.groups.iter().map(|group| summary(group).0).collect::<Vec<_>>(), ["early"]);
    assert_eq!(rest.next_cursor, None);

    write(&harness.store, vec![share(first.id, "early", TxDirection::Incoming, 1, "x", Some(5))])
        .await
        .unwrap();
    let only_early = TxGroupFilter { txid: Some(String::from("early")), ..filter };
    let page = harness.store.list_tx_groups(only_early).await.unwrap();
    assert_eq!(page.groups.len(), 1);
    let early = page.groups.first().unwrap();
    assert!(early.members.iter().any(|member| member.row.height == Some(800_000)));
}

#[tokio::test]
async fn a_list_naming_no_chain_pages_past_a_chain_the_wallet_switched_off() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "switched").await;
    let kept = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qkept").await;
    let off = common::address(&harness.store, wallet.id, ChainId::Litecoin, "ltc1qoff").await;
    let mut txs = vec![record(kept.id, "kept", Some(1_700_000_000))];
    for n in 1..=i64::from(TX_PAGE_SIZE) + 1 {
        let txid = format!("off-{n}");
        txs.push(
            TxRecord::builder(
                AssetId::Native(ChainId::Litecoin),
                off.id,
                TxId::new(ChainId::Litecoin, &txid),
                TxDirection::Incoming,
                Amount::from_base_units(1_000),
            )
            .confirmed_at(3_000_000, Some(1_700_000_000 + n), 3_000_000)
            .build(),
        );
    }
    write(&harness.store, txs).await.unwrap();
    let switched_off = ChainStatePatch { enabled: Some(false), ..ChainStatePatch::default() };
    harness.store.set_chain_state(wallet.id, ChainId::Litecoin, switched_off).await.unwrap();

    let groups = harness.store.list_tx_groups(group_filter(wallet.id)).await.unwrap();
    assert_eq!(groups.groups.iter().map(|group| summary(group).0).collect::<Vec<_>>(), ["kept"]);
    assert_eq!(groups.next_cursor, None);
    let rows = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    assert_eq!(txids(&rows.rows), ["kept"]);
    assert_eq!(rows.next_cursor, None);

    let named = TxGroupFilter { chain: Some(ChainId::Litecoin), ..group_filter(wallet.id) };
    let named = harness.store.list_tx_groups(named).await.unwrap();
    assert_eq!(named.groups.len(), PAGE_SIZE, "a list that names the chain still reads it");
    assert!(named.next_cursor.is_some());
}

#[tokio::test]
async fn bug_a_reverted_send_whose_block_a_reorg_removed_is_pending_again_and_not_failed() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "unreverted").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let mut reverted = transfer(address.id, "reverted", TxDirection::Outgoing, 0, 100);
    reverted.outcome = TxOutcome::Failed;
    write(&harness.store, vec![reverted]).await.unwrap();

    let txid = TxId::new(ChainId::Ethereum, "reverted");
    harness
        .store
        .transact(move |writer| writer.clear_tx_inclusion(wallet.id, &txid))
        .await
        .unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.height, None, "the block is gone");
    assert!(
        matches!(row.outcome, TxOutcome::Success | TxOutcome::Unknown),
        "the revert went with its block, and the next one can still run the transfer, but the row \
         is {:?}",
        row.outcome
    );
}

#[tokio::test]
async fn bug_a_reorg_one_wallet_saw_leaves_the_block_of_another_wallets_row() {
    let harness = common::harness().await;
    let payer = common::wallet(&harness.store, "payer").await;
    let payee = common::wallet(&harness.store, "payee").await;
    let from = common::address(&harness.store, payer.id, ChainId::Bitcoin, "bc1qpayer").await;
    let to = common::address(&harness.store, payee.id, ChainId::Bitcoin, "bc1qpayee").await;
    let block_time = Some(1_700_000_000);
    let shared = [from.id, to.id].map(|address_id| record(address_id, "shared", block_time));
    write(&harness.store, shared.to_vec()).await.unwrap();

    let txid = TxId::new(ChainId::Bitcoin, "shared");
    harness.store.transact(move |writer| writer.clear_tx_inclusion(payer.id, &txid)).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(payer.id)).await.unwrap();
    assert_eq!(page.rows.first().expect("one row").height, None);
    let page = harness.store.list_txs(TxFilter::new(payee.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!((row.height, row.timestamp_unix_secs), (Some(800_000), block_time));
}

#[tokio::test]
async fn bug_a_send_recorded_after_a_pass_read_it_mined_keeps_the_time_of_its_block() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "late").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xowner").await;
    let mined = transfer(address.id, "sent", TxDirection::Outgoing, ETH, 100);
    let block_time = mined.timestamp;
    let mut send = mined.clone();
    send.height = None;
    send.outcome = TxOutcome::Unknown;
    send.timestamp = block_time.map(|unix_secs| unix_secs - 30);
    write(&harness.store, vec![mined, send]).await.unwrap();

    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    let row = page.rows.first().expect("one row");
    assert_eq!(row.height, Some(100));
    assert_eq!(
        row.timestamp_unix_secs, block_time,
        "a mined row keeps the block time a pass read, not the time the send was approved"
    );
}

#[tokio::test]
async fn bug_a_pooled_send_recorded_after_a_pass_read_it_keeps_the_share_of_each_address() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "pooled").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qfirst").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qsecond").await;
    let paid = |address_id: i64, amount: u128| {
        share(address_id, "pooled", TxDirection::Outgoing, amount, "bc1qpaid", None)
    };
    let mut shares = vec![paid(first.id, 50_000), paid(second.id, 70_000)];
    for record in &mut shares {
        record.is_whole = true;
    }
    write(&harness.store, shares).await.unwrap();
    let mut send = paid(first.id, 120_000);
    send.outcome = TxOutcome::Unknown;
    write(&harness.store, vec![send]).await.unwrap();

    let page = harness.store.list_tx_groups(group_filter(wallet.id)).await.unwrap();
    let amounts: Vec<u128> =
        page.groups[0].members.iter().map(|member| member.row.amount.base_units()).collect();
    assert_eq!(
        amounts,
        [50_000, 70_000],
        "the shares a pass read add up to the 120,000 paid, whenever the send itself is recorded"
    );
}

#[tokio::test]
async fn bug_a_payment_that_did_not_happen_keeps_the_amount_it_was_for() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "undone").await;
    let address = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qowner").await;
    let sent = |txid: &str, units: u128, outcome| {
        let txid = TxId::new(ChainId::Bitcoin, txid);
        let (asset, amount) = (AssetId::Native(txid.chain()), Amount::from_base_units(units));
        TxRecord::builder(asset, address.id, txid, TxDirection::Outgoing, amount).outcome(outcome)
    };
    let row = async |txid: &str| {
        let filter = TxFilter { txid: Some(txid.to_owned()), ..TxFilter::new(wallet.id) };
        store.list_txs(filter).await.unwrap().rows.remove(0)
    };
    for (txid, outcome) in [("bumped", TxOutcome::Replaced), ("reverted", TxOutcome::Failed)] {
        write(store, vec![sent(txid, 50_000, TxOutcome::Unknown).build()]).await.unwrap();
        let undone = sent(txid, 0, outcome).fee(Amount::ZERO);
        let undone = if outcome == TxOutcome::Failed {
            undone.confirmed_at(100, Some(1_700_000_000), 100)
        } else {
            undone
        };
        write(store, vec![undone.build()]).await.unwrap();
        let stored = row(txid).await;
        assert_eq!((stored.outcome, stored.amount.base_units()), (outcome, 50_000), "{txid}");
        assert_eq!(stored.fee, Some(Amount::ZERO), "{txid}");
    }
    let reorganized = TxId::new(ChainId::Bitcoin, "reverted");
    store.transact(move |writer| writer.clear_tx_inclusion(wallet.id, &reorganized)).await.unwrap();
    let stored = row("reverted").await;
    assert_eq!((stored.outcome, stored.amount.base_units()), (TxOutcome::Unknown, 50_000));

    let guess = sent("guess", 7, TxOutcome::Unknown).detection(TxDetection::BalanceDelta);
    write(store, vec![guess.build()]).await.unwrap();
    write(store, vec![sent("guess", 0, TxOutcome::Failed).build()]).await.unwrap();
    assert_eq!(row("guess").await.amount, Amount::ZERO, "a change of the balance names no payment");
}

#[tokio::test]
async fn a_search_finds_part_of_a_txid_or_of_any_rows_counterparty_in_either_case() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "searched").await;
    let first = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qfirst").await;
    let second = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qsecond").await;
    let nameless = TxRecord::builder(
        AssetId::Native(ChainId::Bitcoin),
        first.id,
        TxId::new(ChainId::Bitcoin, "0099ff"),
        TxDirection::Incoming,
        Amount::from_base_units(1),
    )
    .confirmed_at(100, Some(5), 100)
    .build();
    let shares = vec![
        share(first.id, "00aa11", TxDirection::Outgoing, 5, "bc1qsecond", Some(10)),
        share(second.id, "00aa11", TxDirection::Outgoing, 7, "0xAbCdEf", Some(10)),
        share(first.id, "00bb22", TxDirection::Incoming, 3, "50%_off", Some(20)),
        nameless,
    ];
    write(store, shares).await.unwrap();

    for (search, grouped, listed) in [
        ("AA1", vec!["00aa11"], vec!["00aa11", "00aa11"]),
        ("0xabcd", vec!["00aa11"], vec!["00aa11"]),
        ("bc1qsecond", vec!["00aa11"], vec!["00aa11"]),
        ("%_", vec!["00bb22"], vec!["00bb22"]),
        ("00", vec!["00bb22", "00aa11", "0099ff"], vec!["00bb22", "00aa11", "00aa11", "0099ff"]),
        ("bc1qfirst", vec![], vec![]),
    ] {
        let search = Some(search.to_owned());
        let filter = TxGroupFilter { search: search.clone(), ..group_filter(wallet.id) };
        let groups = store.list_tx_groups(filter).await.unwrap().groups;
        let found: Vec<String> = groups.iter().map(summary).map(|(txid, ..)| txid).collect();
        assert_eq!(found, grouped, "{search:?}");
        let filter = TxFilter { search: search.clone(), ..TxFilter::new(wallet.id) };
        let rows = store.list_txs(filter).await.unwrap().rows;
        assert_eq!(txids(&rows), listed, "{search:?}");
    }
}

#[tokio::test]
async fn pending_sends_come_before_newer_rows_and_leave_no_gap_in_the_pages() {
    const DAY_SECS: i64 = 86_400;
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "stuck").await;
    let owner = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qowner").await.id;
    let own = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qown").await.id;
    let day = |day: i64| 1_700_000_000 + day * DAY_SECS;
    let pending = |address_id, txid: &str, direction, seen_unix_secs| {
        let txid = TxId::new(ChainId::Bitcoin, txid);
        let (asset, amount) = (AssetId::Native(txid.chain()), Amount::from_base_units(5));
        TxRecord::builder(asset, address_id, txid, direction, amount).seen_at(seen_unix_secs)
    };
    let mined = (0..60).map(|n| record(owner, &format!("mined-{n:02}"), Some(day(2) + n)));
    let mut rows: Vec<TxRecord> = mined.collect();
    rows.extend([
        // The receiving row is the earliest, and only the other one is a send.
        pending(own, "inside", TxDirection::Incoming, day(0)).build(),
        pending(owner, "inside", TxDirection::Outgoing, day(1)).counterparty("bc1qown").build(),
        pending(owner, "stuck", TxDirection::Outgoing, day(1) + 1).counterparty("x").build(),
        pending(owner, "arriving", TxDirection::Incoming, day(1)).build(),
        pending(owner, "gone", TxDirection::Outgoing, day(9)).outcome(TxOutcome::Failed).build(),
    ]);
    write(store, rows).await.unwrap();

    let mut wanted = vec![String::from("stuck"), String::from("inside"), String::from("gone")];
    wanted.extend((0..60).rev().map(|n| format!("mined-{n:02}")));
    wanted.push(String::from("arriving"));

    let filter = group_filter(wallet.id);
    let first = store.list_tx_groups(filter.clone()).await.unwrap();
    assert_eq!(first.groups.len(), PAGE_SIZE + 2, "pending sends take no slot of the page");
    let cursor = first.next_cursor;
    let rest = store.list_tx_groups(TxGroupFilter { cursor, ..filter.clone() }).await.unwrap();
    let groups = first.groups.iter().chain(&rest.groups);
    assert_eq!(groups.map(|group| summary(group).0).collect::<Vec<_>>(), wanted);

    let filter = TxFilter { address_id: Some(owner), ..TxFilter::new(wallet.id) };
    let first = store.list_txs(filter.clone()).await.unwrap();
    let cursor = first.next_cursor;
    let rest = store.list_txs(TxFilter { cursor, ..filter.clone() }).await.unwrap();
    assert_eq!([txids(&first.rows), txids(&rest.rows)].concat(), wanted);

    let received = TxFilter { direction: Some(TxDirection::Incoming), ..filter.clone() };
    assert_eq!(txids(&store.list_txs(received).await.unwrap().rows)[0], "mined-59");
    let found = TxFilter { search: Some(String::from("STUCK")), ..filter };
    assert_eq!(txids(&store.list_txs(found).await.unwrap().rows), ["stuck"]);
}

#[tokio::test]
async fn pending_sends_come_first_and_the_newest_stands_for_those_it_replaced() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "stuck").await;
    let owner = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qowner").await.id;
    let mined = |n: u32| record(owner, &format!("mined-{n:02}"), Some(1_700_000_000));
    let sent = |txid: &str, original: Option<&str>| {
        let mut sent = share(owner, txid, TxDirection::Outgoing, 5, "x", None);
        sent.timestamp = Some(1);
        sent.replaced = original.map(|original| ReplacedTx {
            txid: TxId::new(ChainId::Bitcoin, original),
            is_canceled: true,
        });
        sent
    };
    write(store, (0..=TX_PAGE_SIZE).map(mined).collect()).await.unwrap();
    write(store, vec![sent("stuck", None), sent("cancel", Some("stuck"))]).await.unwrap();

    let first = store.list_tx_groups(group_filter(wallet.id)).await.unwrap();
    assert_eq!(first.groups.len(), PAGE_SIZE + 1);
    assert_eq!(summary(&first.groups[0]).0, "cancel");
    let rows = store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
    assert_eq!(rows[0].replaced_txid.as_deref(), Some("stuck"));
    assert!(rows[0].is_cancel);
    let rest = TxGroupFilter { cursor: first.next_cursor, ..group_filter(wallet.id) };
    let rest = store.list_tx_groups(rest).await.unwrap().groups;
    assert_eq!(rest.iter().map(|group| summary(group).0).collect::<Vec<_>>(), ["mined-00"]);

    let by_txid = TxFilter { txid: Some(String::from("stuck")), ..TxFilter::new(wallet.id) };
    assert_eq!(txids(&store.list_txs(by_txid).await.unwrap().rows), ["stuck"]);

    write(store, (0..60).map(|n| sent(&format!("queued-{n}"), None)).collect()).await.unwrap();
    let rows = store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
    assert_eq!(rows.len(), PAGE_SIZE + 61, "no pending send waits for a later page");
}

#[tokio::test]
async fn a_sighting_that_says_nothing_of_a_reference_or_a_replacement_keeps_the_stored_one() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "references").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qowner").await;
    let mut known = record(address.id, "payment", None);
    known.reference = Some(String::from("invoice 7"));
    known.call = Some(TxCall::Approval);
    known.replaced =
        Some(ReplacedTx { txid: TxId::new(ChainId::Bitcoin, "stuck"), is_canceled: false });
    let sighting = record(address.id, "payment", Some(1_700_000_000));
    let mut read = sighting.clone();
    read.reference = Some(String::new());
    for (record, reference) in [
        (sighting.clone(), None),
        (known, Some("invoice 7")),
        (sighting, Some("invoice 7")),
        (read, Some("")),
    ] {
        write(&harness.store, vec![record]).await.unwrap();
        let rows = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
        assert_eq!(rows[0].reference.as_deref(), reference);
        assert_eq!(rows[0].replaced_txid.is_some(), reference.is_some());
        assert_eq!(rows[0].call.is_some(), reference.is_some());
    }
}

#[tokio::test]
async fn the_address_a_replaced_transfer_was_going_to_lists_only_the_newest() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "transfer").await;
    let from = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qfrom").await.id;
    let to = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qto").await.id;
    let sent = |txid: &str| share(from, txid, TxDirection::Outgoing, 5, "bc1qto", None);
    let mut bump = sent("bump");
    let txid = TxId::new(ChainId::Bitcoin, "transfer");
    bump.replaced = Some(ReplacedTx { txid, is_canceled: false });
    let rows = vec![
        sent("transfer"),
        record(to, "transfer", None),
        bump,
        record(to, "bump", None),
        record(to, "from-a-stranger", None),
    ];
    write(store, rows).await.unwrap();

    let filter = TxFilter { address_id: Some(to), ..TxFilter::new(wallet.id) };
    let rows = store.list_txs(filter).await.unwrap().rows;
    assert_eq!(txids(&rows), ["from-a-stranger", "bump"]);
}

#[tokio::test]
async fn a_pending_payment_and_its_replacements_are_listed_as_the_newest_until_one_confirms() {
    let harness = common::harness().await;
    let store = &harness.store;
    let wallet = common::wallet(store, "bumps").await;
    let address = common::address(store, wallet.id, ChainId::Bitcoin, "bc1qowner").await;
    let at = |txid: &str, original: Option<&str>, height| {
        let mut record = record(address.id, txid, None);
        record.direction = TxDirection::Outgoing;
        record.replaced = original.map(|txid| {
            let txid = TxId::new(ChainId::Bitcoin, txid);
            ReplacedTx { txid, is_canceled: false }
        });
        record.height = height;
        record
    };
    let listed = async || -> Vec<String> {
        let rows = store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows;
        let groups = store.list_tx_groups(group_filter(wallet.id)).await.unwrap().groups;
        let leads: Vec<String> =
            groups.iter().map(|group| group.members[0].row.txid.clone()).collect();
        let mut listed = txids(&rows);
        assert_eq!(listed, leads);
        listed.sort();
        listed
    };
    write(store, vec![at("first", None, None)]).await.unwrap();
    assert_eq!(listed().await, ["first"]);
    write(store, vec![at("second", Some("first"), None)]).await.unwrap();
    write(store, vec![at("third", Some("second"), None)]).await.unwrap();
    assert_eq!(listed().await, ["third"]);
    let by_txid = TxFilter { txid: Some(String::from("first")), ..TxFilter::new(wallet.id) };
    assert_eq!(txids(&store.list_txs(by_txid).await.unwrap().rows), ["first"]);

    write(store, vec![at("first", None, Some(1))]).await.unwrap();
    assert_eq!(listed().await, ["first", "third"]);
    let lost = ["second", "third"].map(|txid| {
        let mut record = at(txid, None, None);
        record.outcome = TxOutcome::Replaced;
        record
    });
    write(store, lost.to_vec()).await.unwrap();
    assert_eq!(listed().await, ["first", "second", "third"]);
}
