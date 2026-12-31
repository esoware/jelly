use std::collections::BTreeSet;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, CustomToken, TokenId, TokenLogo, TxDirection, TxId,
    TxOutcome, TxRecord, TxRetraction,
};
use jelly_store::{StoreError, TokenLabel, TokenRow, TxFilter, TxGroupFilter, TxPage, TxWrite};

use crate::common::{self, Harness, group_filter};

const APE: &str = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";
const NATIVE: AssetId = AssetId::Native(ChainId::Ethereum);

fn ape() -> CustomToken {
    CustomToken::new(ChainId::Ethereum, APE, 18).expect("a spelled contract")
}

fn ape_asset() -> AssetId {
    AssetId::Token(ape().into())
}

fn label(symbol: &str) -> TokenLabel {
    TokenLabel { name: String::from("ApeCoin"), symbol: symbol.to_owned(), logo: None }
}

fn row(symbol: &str) -> TokenRow {
    TokenRow { token: ape(), label: label(symbol) }
}

fn record(asset: AssetId, address_id: i64, txid: &str, amount: u128) -> TxRecord {
    TxRecord::builder(
        asset,
        address_id,
        TxId::new(asset.chain(), txid),
        TxDirection::Outgoing,
        Amount::from_base_units(amount),
    )
    .fee(Amount::from_base_units(1))
    .confirmed_at(100, Some(1_700_000_000), 200)
    .build()
}

async fn write(harness: &Harness, txs: Vec<TxRecord>) -> Vec<TxWrite> {
    let writing = harness
        .store
        .transact(move |writer| txs.iter().map(|record| writer.put_tx(record)).collect());
    writing.await.expect("the batch is written")
}

fn txids(page: &TxPage) -> Vec<&str> {
    page.rows.iter().map(|row| row.txid.as_str()).collect()
}

#[tokio::test]
async fn a_token_survives_the_round_trip_and_belongs_to_one_wallet() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "tokens").await;
    let other = common::wallet(&harness.store, "other").await;
    let logo = TokenLogo { webp: vec![1, 2, 3], color: String::from("#0054fa") };
    let mut added = row("APE");
    added.label.logo = Some(logo);
    harness.store.insert_token(wallet.id, added.clone()).await.unwrap();
    assert_eq!(harness.store.list_tokens(wallet.id).await.unwrap(), [added]);
    assert_eq!(harness.store.list_bare_tokens(wallet.id).await.unwrap(), [ape()]);
    assert!(harness.store.list_tokens(other.id).await.unwrap().is_empty());
    assert!(harness.store.list_bare_tokens(other.id).await.unwrap().is_empty());

    let edited = label("APE2");
    harness.store.update_token(wallet.id, ape(), edited.clone()).await.unwrap();
    assert_eq!(harness.store.list_tokens(wallet.id).await.unwrap()[0].label, edited);
    let refused = harness.store.update_token(other.id, ape(), edited).await.unwrap_err();
    assert!(matches!(refused, StoreError::NotFound { entity: "token", .. }), "{refused:?}");

    harness.store.delete_wallet(wallet.id).await.unwrap();
    assert!(harness.store.list_tokens(wallet.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_contract_is_added_once_whatever_scale_it_claims() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "twice").await;
    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    let rescaled = CustomToken::new(ChainId::Ethereum, APE, 6).unwrap();
    let again = TokenRow { token: rescaled, label: label("APE") };
    let refused = harness.store.insert_token(wallet.id, again).await.unwrap_err();
    assert!(matches!(refused, StoreError::AlreadyExists { entity: "token" }), "{refused:?}");
}

#[tokio::test]
async fn a_removed_token_is_hidden_until_it_is_added_again() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "removed").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xme").await;
    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    write(&harness, vec![record(ape_asset(), address.id, "0x01", 5)]).await;

    harness.store.delete_token(wallet.id, ape()).await.unwrap();
    let hidden = harness.store.hidden_tokens(wallet.id).await.unwrap();
    assert_eq!(hidden, BTreeSet::from([ape().into()]));
    assert!(harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows.is_empty());
    harness.store.delete_token(wallet.id, ape()).await.unwrap_err();

    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    assert!(harness.store.hidden_tokens(wallet.id).await.unwrap().is_empty());
    let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
    assert_eq!(txids(&page), ["0x01"], "its history was kept");
}

#[tokio::test]
async fn a_hidden_token_leaves_totals_and_activity_but_not_what_asks_for_it() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "hidden").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xme").await;
    let token = TokenId::UsdtErc20.into();
    let usdt = AssetId::Token(token);
    let balances = [NATIVE, usdt]
        .map(|asset| BalanceUpdate::new(address.id, asset, Amount::from_base_units(9)));
    let txs = vec![record(NATIVE, address.id, "0x01", 5), record(usdt, address.id, "0x02", 5)];
    write(&harness, txs).await;
    let writing = harness.store.transact(move |writer| {
        balances.iter().try_for_each(|update| writer.put_balance(update).map(drop))
    });
    writing.await.unwrap();

    harness.store.set_token_hidden(wallet.id, token, true).await.unwrap();
    harness.store.set_token_hidden(wallet.id, token, true).await.unwrap();
    let totals = harness.store.balance_totals(wallet.id).await.unwrap();
    assert_eq!(totals.keys().copied().collect::<Vec<_>>(), [NATIVE]);
    assert_eq!(harness.store.list_balances(wallet.id).await.unwrap().len(), 2, "funds are funds");

    let all = TxFilter::new(wallet.id);
    let groups = |asset, txid: Option<&str>| TxGroupFilter {
        asset,
        txid: txid.map(str::to_owned),
        ..group_filter(wallet.id)
    };
    assert_eq!(txids(&harness.store.list_txs(all.clone()).await.unwrap()), ["0x01"]);
    let listed = harness.store.list_tx_groups(groups(None, None)).await.unwrap().groups;
    assert_eq!(listed.len(), 1);
    for filter in [
        TxFilter { asset: Some(usdt), ..all.clone() },
        TxFilter { txid: Some(String::from("0x02")), ..all.clone() },
    ] {
        assert_eq!(txids(&harness.store.list_txs(filter).await.unwrap()), ["0x02"]);
    }
    for filter in [groups(Some(usdt), None), groups(None, Some("0x02"))] {
        assert_eq!(harness.store.list_tx_groups(filter).await.unwrap().groups.len(), 1);
    }

    harness.store.set_token_hidden(wallet.id, token, false).await.unwrap();
    assert_eq!(harness.store.list_txs(all).await.unwrap().rows.len(), 2);
    assert_eq!(harness.store.balance_totals(wallet.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_pending_send_of_a_hidden_or_removed_token_stays_in_activity_until_it_ends() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "stuck").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xme").await;
    let sent = |txid: &str, direction, outcome| {
        let txid = TxId::new(ChainId::Ethereum, txid);
        TxRecord::builder(ape_asset(), address.id, txid, direction, Amount::from_base_units(5))
            .outcome(outcome)
            .seen_at(1_700_000_000)
            .build()
    };
    let shown = async || {
        let rows = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
        let groups = harness.store.list_tx_groups(group_filter(wallet.id)).await.unwrap().groups;
        let leads: Vec<&str> =
            groups.iter().map(|group| group.members[0].row.txid.as_str()).collect();
        assert_eq!(txids(&rows), leads);
        rows.rows.into_iter().map(|row| row.txid).collect::<Vec<_>>()
    };
    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    write(
        &harness,
        vec![
            sent("0x01", TxDirection::Outgoing, TxOutcome::Unknown),
            sent("0x02", TxDirection::Outgoing, TxOutcome::Replaced),
            sent("0x03", TxDirection::Outgoing, TxOutcome::Failed),
            sent("0x04", TxDirection::Incoming, TxOutcome::Unknown),
            record(ape_asset(), address.id, "0x05", 5),
        ],
    )
    .await;

    harness.store.set_token_hidden(wallet.id, ape().into(), true).await.unwrap();
    assert_eq!(shown().await, ["0x01"]);
    harness.store.delete_token(wallet.id, ape()).await.unwrap();
    assert_eq!(shown().await, ["0x01"]);
    write(&harness, vec![record(ape_asset(), address.id, "0x01", 5)]).await;
    assert!(shown().await.is_empty());
}

#[tokio::test]
async fn a_native_call_to_an_added_token_is_redundant_beside_its_transfer() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "calls").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xme").await;
    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    for (txid, is_call_last) in [("0x01", true), ("0x02", false)] {
        let transfer = record(ape_asset(), address.id, txid, 5);
        let mut call = record(NATIVE, address.id, txid, 0);
        call.counterparty = Some(APE.to_owned());
        let order = if is_call_last { vec![transfer, call] } else { vec![call, transfer] };
        write(&harness, order).await;
        let filter = TxFilter { txid: Some(txid.to_owned()), ..TxFilter::new(wallet.id) };
        let page = harness.store.list_txs(filter).await.unwrap();
        let assets: Vec<AssetId> = page.rows.iter().map(|row| row.asset).collect();
        assert_eq!(assets, [ape_asset()], "{txid}");
    }
}

#[tokio::test]
async fn a_native_call_to_a_removed_token_is_kept_and_shown_in_its_place() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "restored").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xme").await;
    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    let mut call = record(NATIVE, address.id, "0x01", 0);
    call.counterparty = Some(APE.to_owned());
    write(&harness, vec![call.clone(), record(ape_asset(), address.id, "0x01", 5)]).await;

    harness.store.delete_token(wallet.id, ape()).await.unwrap();
    // The send confirms once the token is gone, so its own record can come last.
    for records in [vec![call], vec![record(ape_asset(), address.id, "0x01", 5)]] {
        write(&harness, records).await;
        let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
        assert_eq!(page.rows.iter().map(|row| row.asset).collect::<Vec<_>>(), [NATIVE]);
    }
}

#[tokio::test]
async fn a_retraction_removes_only_the_native_row_of_its_transaction() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "retracted").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xme").await;
    harness.store.insert_token(wallet.id, row("APE")).await.unwrap();
    let kept = [record(ape_asset(), address.id, "0x01", 5), record(NATIVE, address.id, "0x02", 5)];
    write(&harness, [vec![record(NATIVE, address.id, "0x01", 5)], kept.to_vec()].concat()).await;

    let txid = TxId::new(ChainId::Ethereum, "0x01");
    let retraction = TxRetraction { address_id: address.id, txid };
    for has_row in [true, false] {
        let retraction = retraction.clone();
        let is_deleted =
            harness.store.transact(move |writer| writer.retract_native_tx(&retraction)).await;
        assert_eq!(is_deleted.unwrap(), has_row);
        let page = harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap();
        let mut left: Vec<(AssetId, &str)> =
            page.rows.iter().map(|row| (row.asset, row.txid.as_str())).collect();
        left.sort_unstable();
        assert_eq!(left, [(NATIVE, "0x02"), (ape_asset(), "0x01")]);
    }
}
