use std::fs;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::sync::Arc;

use jelly_core::{
    ChainId, Clock, ClockError, PassphrasePolicy, ScriptKind, TxDetection, TxDirection, TxOutcome,
    test_util::FailingClock,
};
use jelly_store::{Recovered, Store, StoreError};
use rusqlite::{Connection, ffi};

use crate::common;

fn table_sql(connection: &Connection, table: &str) -> String {
    connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            rusqlite::params![table],
            |row| row.get(0),
        )
        .expect("the table exists")
}

#[tokio::test]
async fn an_unusable_clock_stops_the_open() {
    let scratch = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FailingClock);
    let error = Store::open(scratch.path(), clock).await.expect_err("the open is refused");
    assert!(matches!(error, StoreError::Clock(ClockError::BeforeEpoch)), "{error:?}");
}

#[tokio::test]
async fn a_fresh_file_reports_no_recovery() {
    let harness = common::harness().await;
    assert_eq!(harness.recovered, Recovered::No);
}

#[tokio::test]
async fn closing_leaves_no_write_ahead_log_to_replay() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "journal").await;
    for n in 0..32 {
        common::address(&harness.store, wallet.id, ChainId::Bitcoin, &format!("bc1qwal{n}")).await;
    }

    let log = harness.directory.join(format!("{}-wal", common::DB_FILE));
    let filled = fs::metadata(&log).unwrap().len();
    assert!(filled > 0, "the fixture wrote nothing to the log");

    let closed = harness.close().await;
    let left = fs::metadata(&log).map_or(0, |metadata| metadata.len());
    assert_eq!(left, 0, "the log was not truncated");

    let reopened = closed.open().await;
    assert_eq!(reopened.recovered, Recovered::No);
    assert_eq!(reopened.store.list_wallets().await.unwrap().len(), 1);
    assert_eq!(reopened.store.list_addresses(wallet.id, None).await.unwrap().len(), 32);
}

#[tokio::test]
async fn every_vocabulary_the_schema_pins_is_complete() {
    let harness = common::harness().await;
    let closed = harness.close().await;
    let connection = Connection::open(common::db_path(&closed.directory)).unwrap();

    let settings = table_sql(&connection, "wallet_settings");
    for policy in PassphrasePolicy::ALL {
        let quoted = format!("'{}'", policy.as_str());
        assert!(settings.contains(&quoted), "wallet_settings.passphrase_policy: {policy:?}");
    }

    let addresses = table_sql(&connection, "addresses");
    for script in ScriptKind::ALL {
        let quoted = format!("'{}'", script.as_str());
        assert!(addresses.contains(&quoted), "addresses.script_kind: {script:?}");
    }

    let txs = table_sql(&connection, "txs");
    for direction in TxDirection::ALL {
        assert!(txs.contains(&format!("'{}'", direction.as_str())), "{direction:?}");
    }
    for outcome in TxOutcome::ALL {
        assert!(txs.contains(&format!("'{}'", outcome.as_str())), "{outcome:?}");
    }
    for detection in TxDetection::ALL {
        assert!(txs.contains(&format!("'{}'", detection.as_str())), "{detection:?}");
    }
}

#[tokio::test]
async fn the_vocabularies_that_grow_are_not_pinned_by_the_schema() {
    let harness = common::harness().await;
    let closed = harness.close().await;
    let connection = Connection::open(common::db_path(&closed.directory)).unwrap();

    for table in [
        "txs",
        "balances",
        "scan_cursors",
        "addresses",
        "contacts",
        "custom_tokens",
        "hidden_assets",
        "wallet_chain_state",
        "endpoint_overrides",
        "endpoint_health",
        "tls_pins",
    ] {
        let sql = table_sql(&connection, table);
        assert!(!sql.contains("'bitcoin'"), "{table} pins the chain list");
        assert!(!sql.contains("native:"), "{table} pins the asset list");
    }
}

#[tokio::test]
async fn the_shipped_schema_enforces_its_checks() {
    let harness = common::harness().await;
    let closed = harness.close().await;
    let connection = Connection::open(common::db_path(&closed.directory)).unwrap();

    connection
        .execute("INSERT INTO wallets (name, created_at, updated_at) VALUES ('x', 0, 0)", [])
        .unwrap();
    connection
        .execute(
            "INSERT INTO addresses \
               (wallet_id, chain, address, key_source, derivation_path, created_at) \
             VALUES (1, 'bitcoin', 'bc1q', 'derived', 'm/0', 0)",
            [],
        )
        .unwrap();

    let assert_refused = |label: &str, sql: &str| {
        let refused = connection.execute(sql, []).expect_err(label);
        assert_eq!(
            refused.sqlite_extended_error_code(),
            Some(ffi::SQLITE_CONSTRAINT_CHECK),
            "{label}: {refused}"
        );
    };

    assert_refused(
        "balances.amount accepted a blob that is not 16 bytes",
        "INSERT INTO balances (address_id, asset, amount, updated_at) \
         VALUES (1, 'native:bitcoin', x'0001', 0)",
    );

    assert_refused(
        "addresses.script_kind accepted a value outside its check",
        "INSERT INTO addresses \
           (wallet_id, chain, address, key_source, derivation_path, script_kind, created_at) \
         VALUES (1, 'bitcoin', 'bc1qtwo', 'derived', 'm/0', 'p2wsh', 0)",
    );

    for (label, values) in [
        ("an empty name", "'0xa', 18, '', 'A', NULL, NULL"),
        ("an empty ticker", "'0xa', 18, 'A', '', NULL, NULL"),
        ("more decimals than an amount holds", "'0xa', 39, 'A', 'A', NULL, NULL"),
        ("a logo without its color", "'0xa', 18, 'A', 'A', x'01', NULL"),
        ("a color that is not hex", "'0xa', 18, 'A', 'A', x'01', 'red'"),
    ] {
        assert_refused(
            label,
            &format!(
                "INSERT INTO custom_tokens \
                   (wallet_id, chain, contract, decimals, name, symbol, logo, color) \
                 VALUES (1, 'ethereum', {values})"
            ),
        );
    }

    assert_refused(
        "tls_pins.spki_sha256 accepted a blob that is not 32 bytes",
        "INSERT INTO tls_pins (chain, host, port, spki_sha256, first_seen) \
         VALUES ('bitcoin', 'h', 50002, x'0001', 0)",
    );
    assert_refused(
        "tls_pins.port accepted a number that is not a port",
        "INSERT INTO tls_pins (chain, host, port, spki_sha256, first_seen) \
         VALUES ('bitcoin', 'h', 65536, zeroblob(32), 0)",
    );
}

#[tokio::test]
async fn a_database_from_a_newer_build_is_refused_and_left_in_place() {
    let harness = common::harness().await;
    let closed = harness.close().await;
    {
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        connection.pragma_update(None, "user_version", 99i64).unwrap();
        connection.pragma_update(None, "writable_schema", true).unwrap();
        connection
            .execute(
                "UPDATE sqlite_master SET sql = 'CREATE TABLE contacts (id) FROM THE FUTURE' \
                 WHERE name = 'contacts'",
                [],
            )
            .unwrap();
    }

    let error =
        common::open_in(&closed.directory, &closed.clock).await.expect_err("the open is refused");
    assert!(matches!(error, StoreError::SchemaTooNew { found: 99, .. }), "{error:?}");
}

#[tokio::test]
async fn a_damaged_file_is_moved_aside_and_replaced() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "before").await;
    for n in 0..64 {
        common::address(&harness.store, wallet.id, ChainId::Bitcoin, &format!("bc1q{n}")).await;
    }
    let closed = harness.close().await;
    let path = common::db_path(&closed.directory);

    let page_size: i64 = {
        let connection = Connection::open(&path).unwrap();
        connection.query_row("PRAGMA page_size", [], |row| row.get(0)).unwrap()
    };
    {
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(u64::try_from(page_size).unwrap())).unwrap();
        file.write_all(&[0xAAu8; 512]).unwrap();
        file.sync_all().unwrap();
    }

    let (store, recovered) = common::open_in(&closed.directory, &closed.clock).await.unwrap();
    let Recovered::Rebuilt { moved_to } = recovered else {
        panic!("the damaged file was opened as if it were healthy");
    };
    assert!(moved_to.exists(), "the damaged file was deleted instead of kept");
    let moved_name = moved_to.file_name().and_then(|name| name.to_str()).unwrap();
    assert!(moved_name.starts_with("jelly.damaged."), "{moved_name}");
    assert!(store.list_wallets().await.unwrap().is_empty());

    let fresh = common::wallet(&store, "after").await;
    assert!(store.list_addresses(fresh.id, None).await.unwrap().is_empty());
}

/// A file cut to nothing is a missing one, whose wallets the engine lists again. So is one of a
/// single byte on Linux and macOS, where SQLite takes it for empty on purpose.
#[tokio::test]
async fn bug_a_file_cut_at_any_length_is_reported_and_never_silently_empty() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "whole").await;
    for n in 0..64 {
        common::address(&harness.store, wallet.id, ChainId::Bitcoin, &format!("bc1q{n}")).await;
    }
    let kept = harness.store.list_addresses(wallet.id, None).await.unwrap();
    let closed = harness.close().await;
    let whole = fs::read(common::db_path(&closed.directory)).unwrap();
    for length in [99, 100, 512, 4_095, 4_096, 4_097, whole.len() / 2, whole.len() - 1] {
        let scratch = tempfile::tempdir().unwrap();
        fs::write(common::db_path(scratch.path()), &whole[..length]).unwrap();
        let (store, recovered) = common::open_in(scratch.path(), &closed.clock).await.unwrap();
        if let Recovered::Rebuilt { moved_to } = recovered {
            assert!(fs::read(moved_to).unwrap() == whole[..length], "cut to {length} bytes");
        } else {
            let found = store.list_addresses(wallet.id, None).await.unwrap();
            assert_eq!(found, kept, "cut to {length} bytes");
        }
    }
}

#[tokio::test]
async fn the_color_column_accepts_only_canonical_opaque_hex() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "color check").await;
    let closed = harness.close().await;
    let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
    for color in ["", "red", "#fff", "#12345678", "123456", "#gggggg", "#ABCDEF", "#123456 "] {
        let error = connection
            .execute(
                "UPDATE wallets SET color = ?1 WHERE id = ?2",
                rusqlite::params![color, wallet.id],
            )
            .unwrap_err();
        assert_eq!(
            error.sqlite_extended_error_code(),
            Some(ffi::SQLITE_CONSTRAINT_CHECK),
            "{color}"
        );
    }
}

#[tokio::test]
async fn bug_a_rebuild_that_could_not_finish_is_still_reported_once_an_open_succeeds() {
    let closed = common::harness().await.close().await;
    fs::write(common::db_path(&closed.directory), b"this is not a database").unwrap();

    // Stands in for a full disk. SQLite can't write a new file without its rollback journal.
    let blocker = closed.directory.join(format!("{}-journal", common::DB_FILE));
    fs::create_dir(&blocker).unwrap();
    let blocked = common::open_in(&closed.directory, &closed.clock).await;
    fs::remove_dir(&blocker).unwrap();
    let freed = common::open_in(&closed.directory, &closed.clock).await;

    let opens = [blocked, freed];
    let has_reported = opens.iter().any(|open| matches!(open, Ok((_, Recovered::Rebuilt { .. }))));
    assert!(
        has_reported,
        "the damaged file was moved aside and an empty one opened as if nothing had happened: \
         {opens:?}"
    );
}

#[tokio::test]
async fn a_finished_rebuild_is_reported_once() {
    let closed = common::harness().await.close().await;
    fs::write(common::db_path(&closed.directory), b"this is not a database").unwrap();
    let rebuilt = closed.open().await;
    assert!(matches!(rebuilt.recovered, Recovered::Rebuilt { .. }));

    assert_eq!(rebuilt.close().await.open().await.recovered, Recovered::No);
}
