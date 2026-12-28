//! `vectors/v0.5.0.sqlite` was written by version 0.5.0 through its own store, with rows in every
//! table, and with the last wallet, address, and contact it handed out an id for deleted again.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use jelly_core::{Amount, AssetId, ChainId, CustomToken, DatabasePart, EndpointHealth, TokenId};
use jelly_store::{NewContact, Recovered, TxFilter};
use rusqlite::{Connection, types::Value};

use crate::common::{self, Closed};

const V0_5_0: &[u8] = include_bytes!("../vectors/v0.5.0.sqlite");
const SAVINGS: i64 = 2;
const DAILY: i64 = 3;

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
async fn an_upgrade_keeps_every_row_and_drops_only_what_nothing_read() {
    let closed = written_by_v0_5_0().await;
    let old = closed.directory.join("old.sqlite");
    fs::write(&old, V0_5_0).unwrap();
    let upgraded = closed.open().await;
    assert_eq!(upgraded.recovered, Recovered::No);
    let closed = upgraded.close().await;
    let old = Connection::open(old).unwrap();
    let new = Connection::open(common::db_path(&closed.directory)).unwrap();
    let dropped: BTreeSet<(&str, &str)> = [
        ("wallets", "updated_at"),
        ("wallet_settings", "account_index"),
        ("balances", "updated_at"),
        ("scan_cursors", "updated_at"),
        ("endpoint_overrides", "display"),
        ("endpoint_health", "successes"),
        ("endpoint_health", "failures"),
        ("endpoint_health", "consecutive_failures"),
        ("endpoint_health", "last_success"),
        ("endpoint_health", "last_failure"),
        ("endpoint_health", "last_error"),
    ]
    .into();
    let named_now = |table: &str, name: &str| match (table, name) {
        ("wallet_chain_state", "synced_height") => String::from("tip_height"),
        (_, name) => name.to_owned(),
    };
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
    ] {
        let kept = columns(&new, table);
        let (shared, gone): (Vec<_>, Vec<_>) = columns(&old, table)
            .into_iter()
            .partition(|name| kept.contains(&named_now(table, name)));
        assert!(gone.iter().all(|name| dropped.contains(&(table, name))), "{table}: {gone:?}");
        let before = rows(&old, table, &shared);
        assert!(!before.is_empty(), "{table} has no row in the fixture");
        let shared: Vec<String> = shared.iter().map(|name| named_now(table, name)).collect();
        assert_eq!(rows(&new, table, &shared), before, "{table}");
    }
    let ids = |connection: &Connection| {
        rows(connection, "sqlite_sequence", &["name", "seq"].map(str::to_owned))
    };
    assert_eq!(ids(&new), ids(&old), "an id would be handed out twice");
}

#[tokio::test]
async fn an_upgrade_fills_in_what_the_old_version_did_not_keep() {
    let upgraded = written_by_v0_5_0().await.open().await;
    let store = &upgraded.store;
    let wallets = store.list_wallets().await.unwrap();
    assert!(wallets.iter().all(|wallet| wallet.is_backed_up), "nobody knows, so nobody is told");
    let mut unchecked = Vec::new();
    for wallet_id in [SAVINGS, DAILY] {
        let addresses = store.list_addresses(wallet_id, None).await.unwrap();
        unchecked.extend(addresses.into_iter().filter(|row| row.has_unchecked_scripts));
    }
    let unchecked: Vec<_> = unchecked.iter().map(|row| (row.wallet_id, row.chain)).collect();
    assert_eq!(unchecked, [(DAILY, ChainId::Ton)], "the other TON key has its second wallet");

    let txs = store.list_txs(TxFilter::new(SAVINGS)).await.unwrap().rows;
    for tx in txs {
        let is_stand_in = tx.chain == ChainId::Ton && tx.height.is_some();
        assert_eq!(tx.has_stand_in_height, is_stand_in, "{}", tx.txid);
        assert_eq!((tx.replaced_txid, tx.reference, tx.note), (None, None, None), "{}", tx.txid);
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

    // Two deposits at one exchange address.
    let contact = |reference: &str| NewContact {
        wallet_id: SAVINGS,
        chain: ChainId::Bitcoin,
        address: String::from("bc1qrecipient"),
        reference: reference.to_owned(),
        name: String::from("Alice"),
        note: None,
    };
    store.insert_contact(contact("")).await.expect_err("this one was there before");
    store.insert_contact(contact("invoice 7")).await.unwrap();
}

fn copies(directory: &Path) -> Vec<String> {
    let entries = fs::read_dir(directory).expect("the directory reads");
    let names = entries.map(|entry| entry.expect("an entry").file_name().into_string());
    names.map(|name| name.expect("text")).filter(|name| name.starts_with("jelly.v")).collect()
}

#[tokio::test]
async fn an_upgrade_leaves_one_copy_of_the_old_file_until_it_is_deleted() {
    let closed = written_by_v0_5_0().await;
    fs::write(closed.directory.join("jelly.v4.sqlite"), b"from the upgrade before").unwrap();
    let upgraded = closed.open().await;
    assert_eq!(copies(&upgraded.directory), ["jelly.v5.sqlite"]);
    {
        let copy = Connection::open(upgraded.directory.join("jelly.v5.sqlite")).unwrap();
        let version: i64 = copy.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, 5);
        assert_eq!(rows(&copy, "txs", &[String::from("txid")]).len(), 12);
    }
    let reopened = upgraded.close().await.open().await;
    assert_eq!(copies(&reopened.directory), ["jelly.v5.sqlite"]);
    reopened.store.delete_wallet(SAVINGS).await.unwrap();
    assert_eq!(
        copies(&reopened.directory),
        ["jelly.v5.sqlite"],
        "not every row is deleted for good"
    );
    reopened.store.delete_copies().await.unwrap();
    assert!(copies(&reopened.directory).is_empty());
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

/// Files what a user added themselves before a release listed it.
fn add_custom(directory: &Path, listed: TokenId, decimals: u8) -> CustomToken {
    let custom = CustomToken::new(listed.chain(), listed.contract(), decimals).expect("a contract");
    let (key, listed) = (AssetId::Token(custom.into()).key(), AssetId::Token(listed.into()).key());
    let connection = Connection::open(common::db_path(directory)).expect("the file opens");
    let sql = format!(
        "INSERT INTO custom_tokens (wallet_id, chain, contract, decimals, name, symbol) \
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

#[tokio::test]
async fn bug_a_token_the_user_added_is_one_token_once_jelly_lists_it() {
    let listed = TokenId::UsdtErc20;
    let asset = AssetId::Token(listed.into());
    for has_same_scale in [true, false] {
        let closed = written_by_v0_5_0().await;
        // The fixture holds this token too.
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        for table in ["txs", "balances"] {
            let sql = format!("DELETE FROM {table} WHERE asset = ?1");
            connection.execute(&sql, [asset.key()]).unwrap();
        }
        drop(connection);
        let decimals = if has_same_scale { listed.decimals() } else { 18 };
        let custom = add_custom(&closed.directory, listed, decimals);
        let upgraded = closed.open().await;
        let store = &upgraded.store;
        let tokens = store.list_tokens(SAVINGS).await.unwrap();
        assert!(tokens.iter().all(|row| row.token != custom), "{has_same_scale}: {tokens:?}");

        let balances = store.list_balances(SAVINGS).await.unwrap();
        let of_token = |row: &&jelly_core::BalanceUpdate| match row.asset {
            AssetId::Token(token) => token.contract() == listed.contract(),
            AssetId::Native(_) => false,
        };
        let mut found: Vec<_> = balances
            .iter()
            .filter(of_token)
            .map(|row| (row.address_id, row.asset, row.balance.base_units()))
            .collect();
        found.sort_unstable_by_key(|(address_id, ..)| *address_id);
        let expected: &[_] =
            if has_same_scale { &[(2, asset, 43), (7, asset, 7)] } else { &[(2, asset, 43)] };
        assert_eq!(found, expected, "{has_same_scale}: the listed row wins");
        let total = store.balance_totals(SAVINGS, Vec::new()).await.unwrap()[&asset].amount;
        let sum = if has_same_scale { 50 } else { 43 };
        assert_eq!(total, Amount::from_base_units(sum), "{has_same_scale}");

        let filter = TxFilter { asset: Some(asset), ..TxFilter::new(SAVINGS) };
        let rows = store.list_txs(filter).await.unwrap().rows;
        let mut txids: Vec<_> = rows.iter().map(|row| row.txid.as_str()).collect();
        txids.sort_unstable();
        let expected: &[_] =
            if has_same_scale { &["both", "new", "old"] } else { &["both", "new"] };
        assert_eq!(txids, expected, "{has_same_scale}");
        let filter =
            TxFilter { asset: Some(AssetId::Token(custom.into())), ..TxFilter::new(SAVINGS) };
        assert!(store.list_txs(filter).await.unwrap().rows.is_empty(), "{has_same_scale}");
    }
}

#[tokio::test]
async fn a_damaged_file_of_an_older_version_is_salvaged_whole() {
    let healthy = written_by_v0_5_0().await.open().await;
    let closed = written_by_v0_5_0().await;
    {
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        connection.pragma_update(None, "ignore_check_constraints", true).unwrap();
        connection.execute("UPDATE txs SET outcome = 'sucess' WHERE id = 1", []).unwrap();
    }
    let rebuilt = closed.open().await;
    let Recovered::Rebuilt { ref lost, .. } = rebuilt.recovered else {
        panic!("the damaged file was opened as if it were healthy");
    };
    assert_eq!(*lost, BTreeSet::<DatabasePart>::new());
    let (old, new) = (&healthy.store, &rebuilt.store);
    assert_eq!(new.list_wallets().await.unwrap(), old.list_wallets().await.unwrap());
    for wallet_id in [SAVINGS, DAILY] {
        assert_eq!(
            new.list_contacts(wallet_id).await.unwrap(),
            old.list_contacts(wallet_id).await.unwrap()
        );
        assert_eq!(
            new.list_tokens(wallet_id).await.unwrap(),
            old.list_tokens(wallet_id).await.unwrap()
        );
        let found = new.list_addresses(wallet_id, None).await.unwrap();
        let mut kept = old.list_addresses(wallet_id, None).await.unwrap();
        for row in &mut kept {
            row.has_unchecked_scripts = row.chain == ChainId::Ton;
        }
        assert_eq!(found, kept);
    }
}
