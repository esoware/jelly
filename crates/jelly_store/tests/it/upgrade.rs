//! `vectors/v0.5.0.sqlite` was written by version 0.5.0 through its own store, with rows in every
//! table, and with the last wallet, address, and contact it handed out an id for deleted again.

use std::fs;
use std::path::Path;

use jelly_core::{Amount, AssetId, ChainId, CustomToken, EndpointHealth, TokenId};
use jelly_store::{NewContact, Recovered, TxFilter};
use rusqlite::{Connection, types::Value};

use crate::common::{self, Closed};

const V0_5_0: &[u8] = include_bytes!("../vectors/v0.5.0.sqlite");
const SAVINGS: i64 = 2;

async fn written_by_v0_5_0() -> Closed {
    let closed = common::harness().await.close().await;
    fs::write(common::db_path(&closed.directory), V0_5_0).expect("the fixture is copied");
    closed
}

fn columns(connection: &Connection, table: &str) -> Vec<String> {
    let mut statement =
        connection.prepare(&format!("PRAGMA table_info({table})")).expect("the pragma runs");
    let names = statement.query_map([], |row| row.get("name")).expect("the pragma answers");
    names.collect::<Result<_, _>>().expect("each column has a name")
}

fn rows(connection: &Connection, table: &str, columns: &[String]) -> Vec<Vec<Value>> {
    let columns_sql = columns.join(", ");
    let sql = format!("SELECT {columns_sql} FROM {table} ORDER BY {columns_sql}");
    let mut statement = connection.prepare(&sql).expect("the columns exist");
    let rows = statement
        .query_map([], |row| (0..columns.len()).map(|at| row.get(at)).collect())
        .expect("the rows read");
    rows.collect::<Result<_, _>>().expect("each value reads")
}

#[tokio::test]
async fn an_upgrade_keeps_every_row() {
    let closed = written_by_v0_5_0().await;
    let old = closed.directory.join("old.sqlite");
    fs::write(&old, V0_5_0).unwrap();
    let upgraded = closed.open().await;
    assert_eq!(upgraded.recovered, Recovered::No);
    let closed = upgraded.close().await;
    let old = Connection::open(old).unwrap();
    let new = Connection::open(common::db_path(&closed.directory)).unwrap();
    for table in [
        "wallets",
        "wallet_settings",
        "wallet_chain_state",
        "addresses",
        "balances",
        "txs",
        "scan_cursors",
        "endpoint_overrides",
        "endpoint_health",
        "contacts",
        "tls_pins",
        "custom_tokens",
        "hidden_assets",
        "sqlite_sequence",
    ] {
        let columns = columns(&old, table);
        let before = rows(&old, table, &columns);
        assert!(!before.is_empty(), "{table} has no row in the fixture");
        assert_eq!(rows(&new, table, &columns), before, "{table}");
    }
}

#[tokio::test]
async fn an_upgrade_fills_in_what_the_old_version_did_not_keep() {
    let upgraded = written_by_v0_5_0().await.open().await;
    let store = &upgraded.store;
    for tx in store.list_txs(TxFilter::new(SAVINGS)).await.unwrap().rows {
        let is_stand_in = tx.chain == ChainId::Ton && tx.height.is_some();
        assert_eq!(tx.has_stand_in_height, is_stand_in, "{}", tx.txid);
        assert_eq!((tx.replaced_txid, tx.reference), (None, None), "{}", tx.txid);
    }
    let health = store.list_endpoint_health().await.unwrap();
    let seen: Vec<_> = health.into_iter().map(|row| (row.chain, row.health)).collect();
    let health = |last_seen_unix_secs| EndpointHealth {
        score_permille: 640,
        latency_ms: Some(240),
        last_seen_unix_secs,
    };
    assert_eq!(
        seen,
        [
            (ChainId::Bitcoin, health(1_785_000_800)),
            (ChainId::Ethereum, health(1_785_000_900)),
            (ChainId::Tron, health(1_785_000_850)),
        ],
        "the later of the last success and the last failure"
    );
    let known = NewContact {
        wallet_id: SAVINGS,
        chain: ChainId::Bitcoin,
        address: String::from("bc1qrecipient"),
        reference: String::new(),
        name: String::from("Alice"),
        note: None,
    };
    store.insert_contact(known).await.expect_err("this one was there before");
}

#[tokio::test]
async fn bug_a_deleted_wallet_leaves_no_address_in_the_file() {
    let upgraded = written_by_v0_5_0().await.open().await;
    let addresses = upgraded.store.list_addresses(SAVINGS, None).await.unwrap();
    upgraded.store.delete_wallet(SAVINGS).await.unwrap();
    let closed = upgraded.close().await;
    let bytes = fs::read(common::db_path(&closed.directory)).unwrap();
    for row in addresses {
        let needle = row.address.as_bytes();
        let is_there = bytes.windows(needle.len()).any(|window| window == needle);
        assert!(!is_there, "{}", row.address);
    }
}

#[tokio::test]
async fn bug_an_upgrade_keeps_the_old_file_until_a_wallet_is_deleted() {
    let closed = written_by_v0_5_0().await;
    let copy = closed.directory.join("jelly.before-update.sqlite");
    fs::write(&copy, b"from the update before").unwrap();
    let reopened = closed.open().await.close().await.open().await;
    {
        let kept = Connection::open(&copy).unwrap();
        let version: i64 = kept.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, 5);
        assert!(!rows(&kept, "contacts", &[String::from("name")]).is_empty());
    }
    reopened.store.delete_wallet(SAVINGS).await.unwrap();
    assert!(!copy.exists(), "it holds the deleted wallet");
}

/// Files what a user added themselves before a release listed it.
fn add_custom(directory: &Path, listed: TokenId, decimals: u8) -> CustomToken {
    let custom = CustomToken::new(listed.chain(), listed.contract(), decimals).expect("a contract");
    let (key, listed) = (AssetId::Token(custom.into()).key(), AssetId::Token(listed.into()).key());
    let connection = Connection::open(common::db_path(directory)).expect("the file opens");
    let sql = format!(
        "DELETE FROM txs WHERE asset = '{listed}'; \
         DELETE FROM balances WHERE asset = '{listed}'; \
         INSERT INTO custom_tokens (wallet_id, chain, contract, decimals, name, symbol) \
           VALUES ({SAVINGS}, 'ethereum', '{contract}', {decimals}, 'Mine', 'MINE'); \
         INSERT INTO balances (address_id, asset, amount, updated_at) \
           VALUES (2, '{key}', x'0000000000000000000000000000002a', 0), \
             (7, '{key}', x'00000000000000000000000000000007', 0), \
             (2, '{listed}', x'0000000000000000000000000000002b', 0); \
         INSERT INTO txs (wallet_id, address_id, chain, asset, txid, direction, outcome, \
             detection, amount, height, created_at) \
           SELECT {SAVINGS}, 2, 'ethereum', a.asset, a.txid, 'incoming', 'success', 'full', \
             x'0000000000000000000000000000002a', 23000001, 0 \
           FROM (SELECT '{key}' AS asset, 'both' AS txid UNION ALL SELECT '{key}', 'old' \
             UNION ALL SELECT '{listed}', 'both' UNION ALL SELECT '{listed}', 'new') a;",
        contract = custom.contract(),
    );
    connection.execute_batch(&sql).expect("the rows fit");
    custom
}

/// The user's own token was synced last, so its balance is the newer one. A wrong scale changes
/// nothing in base units.
#[tokio::test]
async fn bug_a_token_the_user_added_is_one_token_once_jelly_lists_it() {
    let listed = TokenId::UsdtErc20;
    let asset = AssetId::Token(listed.into());
    for decimals in [listed.decimals(), 18] {
        let closed = written_by_v0_5_0().await;
        let custom = add_custom(&closed.directory, listed, decimals);
        let upgraded = closed.open().await;
        let store = &upgraded.store;
        let tokens = store.list_tokens(SAVINGS).await.unwrap();
        assert!(tokens.iter().all(|row| row.token != custom), "{decimals}: {tokens:?}");

        let balances = store.list_balances(SAVINGS).await.unwrap();
        let mut found: Vec<_> = balances
            .iter()
            .filter(|row| {
                matches!(row.asset, AssetId::Token(token) if token.contract() == listed.contract())
            })
            .map(|row| (row.address_id, row.asset, row.balance.base_units()))
            .collect();
        found.sort_unstable_by_key(|(address_id, ..)| *address_id);
        assert_eq!(found, [(2, asset, 42), (7, asset, 7)], "{decimals}");
        let total = store.balance_totals(SAVINGS).await.unwrap()[&asset].amount;
        assert_eq!(total, Amount::from_base_units(49), "{decimals}");

        let filter = |asset| TxFilter { asset: Some(asset), ..TxFilter::new(SAVINGS) };
        let rows = store.list_txs(filter(asset)).await.unwrap().rows;
        let mut txids: Vec<_> = rows.iter().map(|row| row.txid.as_str()).collect();
        txids.sort_unstable();
        assert_eq!(txids, ["both", "new", "old"], "{decimals}");
        let own = store.list_txs(filter(AssetId::Token(custom.into()))).await.unwrap().rows;
        assert!(own.is_empty(), "{decimals}: {own:?}");
    }
}
