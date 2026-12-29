use std::collections::BTreeMap;

use jelly_core::{Amount, AssetId, BalanceUpdate, ChainId, CustomToken, HeldReason, TokenId};
use jelly_store::{AssetBalance, Store, StoreError, SyncBatch};

use crate::common;

async fn write(store: &Store, balances: Vec<BalanceUpdate>) -> Result<(), StoreError> {
    store.apply_sync_batch(SyncBatch { balances, ..SyncBatch::default() }).await.map(drop)
}

const fn total(amount: Amount) -> AssetBalance {
    AssetBalance { amount, held: BTreeMap::new() }
}

const fn update(address_id: i64, asset: AssetId, amount: u128) -> BalanceUpdate {
    BalanceUpdate::new(address_id, asset, Amount::from_base_units(amount))
}

#[tokio::test]
async fn a_balance_comes_back_with_its_address() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "balances").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qone").await;

    write(&harness.store, vec![update(address.id, AssetId::Native(ChainId::Bitcoin), 123_456)])
        .await
        .unwrap();

    let rows = harness.store.list_balances(wallet.id).await.unwrap();
    let row = rows.first().expect("one row");
    assert_eq!(row.address_id, address.id);
    assert_eq!(row.asset, AssetId::Native(ChainId::Bitcoin));
    assert_eq!(row.balance, Amount::from_base_units(123_456));
}

#[tokio::test]
async fn writing_the_same_pair_twice_replaces_the_amount() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "replace").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Tron, "TAddress").await;
    let asset = AssetId::Native(ChainId::Tron);

    write(&harness.store, vec![update(address.id, asset, 1)]).await.unwrap();
    write(&harness.store, vec![update(address.id, asset, 2)]).await.unwrap();

    let rows = harness.store.list_balances(wallet.id).await.unwrap();
    assert_eq!(rows.len(), 1, "the second write added a row instead of replacing one");
    assert_eq!(rows.first().map(|row| row.balance), Some(Amount::from_base_units(2)));
}

#[tokio::test]
async fn a_balance_keeps_what_is_held_and_says_when_it_changed() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "held").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Monero, "4one").await;
    let coin = AssetId::Native(ChainId::Monero);
    let five = Amount::from_base_units(5);
    let free = update(address.id, coin, 9);
    let held = free.clone().holding(HeldReason::Confirming, five);
    for (stated, is_news) in [(&free, true), (&free, false), (&held, true), (&held, false)] {
        let batch = SyncBatch { balances: vec![stated.clone()], ..SyncBatch::default() };
        let writes = harness.store.apply_sync_batch(batch).await.unwrap();
        assert_eq!(writes.balances.len(), usize::from(is_news), "{stated:?}");
        assert_eq!(harness.store.list_balances(wallet.id).await.unwrap()[0], *stated);
    }
    let totals = harness.store.balance_totals(wallet.id).await.unwrap();
    assert_eq!(totals[&coin].held, BTreeMap::from([(HeldReason::Confirming, five)]));
}

#[tokio::test]
async fn a_balance_for_an_address_that_is_not_there_is_refused() {
    let harness = common::harness().await;
    let error = write(&harness.store, vec![update(404, AssetId::Native(ChainId::Bitcoin), 1)])
        .await
        .expect_err("no such address");
    assert!(matches!(error, StoreError::NotFound { entity: "address", .. }), "{error:?}");
}

#[tokio::test]
async fn totals_add_across_addresses_and_stay_per_asset() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "totals").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xone").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xtwo").await;
    let native = AssetId::Native(ChainId::Ethereum);
    let token = AssetId::Token(TokenId::UsdtErc20.into());

    write(
        &harness.store,
        vec![
            update(first.id, native, u128::from(u64::MAX)),
            update(second.id, native, 1),
            update(second.id, token, 9),
        ],
    )
    .await
    .unwrap();

    let totals = harness.store.balance_totals(wallet.id).await.unwrap();
    assert_eq!(
        totals,
        BTreeMap::from([
            (native, total(Amount::from_base_units(u128::from(u64::MAX) + 1))),
            (token, total(Amount::from_base_units(9))),
        ])
    );
}

#[tokio::test]
async fn a_total_that_cannot_be_represented_is_refused() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "overflow").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qmax").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qmore").await;
    let asset = AssetId::Native(ChainId::Bitcoin);

    write(&harness.store, vec![update(first.id, asset, u128::MAX), update(second.id, asset, 1)])
        .await
        .unwrap();

    let error = harness.store.balance_totals(wallet.id).await.expect_err("the total overflows");
    assert!(
        matches!(error, StoreError::Overflow { entity: "balance", column: "amount" }),
        "{error:?}"
    );
    assert_eq!(harness.store.list_balances(wallet.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn an_added_token_that_claims_an_absurd_balance_leaves_the_other_totals_alone() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "absurd").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xone").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xtwo").await;
    let native = AssetId::Native(ChainId::Ethereum);
    let absurd =
        CustomToken::new(ChainId::Ethereum, "0x4d224452801ACEd8B2F0aebE155379bb5D594381", 18)
            .unwrap();
    let absurd = AssetId::Token(absurd.into());
    write(
        &harness.store,
        vec![
            update(first.id, native, 5),
            update(first.id, absurd, u128::MAX),
            update(second.id, absurd, u128::MAX),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        harness.store.balance_totals(wallet.id).await.unwrap(),
        BTreeMap::from(
            [(native, total(Amount::from_base_units(5))), (absurd, total(Amount::MAX)),]
        )
    );
}
