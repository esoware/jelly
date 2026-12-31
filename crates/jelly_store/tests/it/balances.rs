use std::collections::BTreeMap;

use jelly_core::{Amount, AssetId, BalanceUpdate, ChainId, CustomToken, HeldReason, TokenId};
use jelly_store::{AssetBalance, Store, StoreError};

use crate::common;

/// Answers with the balances it changed.
async fn write(
    store: &Store,
    balances: Vec<BalanceUpdate>,
) -> Result<Vec<BalanceUpdate>, StoreError> {
    let writing = store.transact(move |writer| {
        let mut changed = Vec::new();
        for update in balances {
            if writer.put_balance(&update)? {
                changed.push(update);
            }
        }
        Ok(changed)
    });
    writing.await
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
async fn a_write_answers_with_the_balances_it_changed() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "changes").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xone").await;
    let native = update(address.id, AssetId::Native(ChainId::Ethereum), 5);
    let token = update(address.id, AssetId::Token(TokenId::UsdtErc20.into()), 9);
    let grown = update(address.id, token.asset, 10);
    let staked =
        |amount| native.clone().holding(HeldReason::Staked, Amount::from_base_units(amount));
    let both = staked(2).holding(HeldReason::Reserve, Amount::from_base_units(1));

    for (stated, changed) in [
        (vec![&native, &token], vec![&native, &token]),
        (vec![&native, &token], Vec::new()),
        (vec![&native, &grown], vec![&grown]),
        (vec![&both], vec![&both]),
        (vec![&both], Vec::new()),
        (vec![&staked(3)], vec![&staked(3)]),
        (vec![&native], vec![&native]),
        (vec![&native], Vec::new()),
    ] {
        let balances = stated.into_iter().cloned().collect();
        let written = write(&harness.store, balances).await.unwrap();
        assert_eq!(written.iter().collect::<Vec<_>>(), changed);
        let rows = harness.store.list_balances(wallet.id).await.unwrap();
        assert!(changed.iter().all(|update| rows.contains(update)), "{rows:?}");
    }
}

#[tokio::test]
async fn what_is_held_adds_up_by_reason_and_goes_with_its_address() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "held").await;
    let first = common::address(&harness.store, wallet.id, ChainId::BitcoinCash, "qone").await;
    let second = common::address(&harness.store, wallet.id, ChainId::BitcoinCash, "qtwo").await;
    let asset = AssetId::Native(ChainId::BitcoinCash);
    let units = Amount::from_base_units;
    let [one, two] = [first.id, second.id].map(|id| {
        update(id, asset, 100)
            .holding(HeldReason::Confirming, units(u128::from(id.cast_unsigned())))
            .holding(HeldReason::WithTokens, units(50))
    });
    write(&harness.store, vec![one, two.clone()]).await.unwrap();
    let totals =
        async || harness.store.balance_totals(wallet.id).await.unwrap().remove(&asset).unwrap();
    let together = totals().await;
    assert_eq!(together.amount, units(200));
    let confirming = units(u128::from((first.id + second.id).cast_unsigned()));
    let held = [(HeldReason::Confirming, confirming), (HeldReason::WithTokens, units(100))];
    assert_eq!(together.held, held.into());
    harness.store.delete_address(first.id).await.unwrap();
    assert_eq!(totals().await, AssetBalance { amount: units(100), held: two.held });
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
