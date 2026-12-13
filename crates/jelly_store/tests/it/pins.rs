use std::sync::Arc;

use jelly_core::{ChainId, SpkiPin, test_util::FakeClock};
use jelly_store::{PinRow, Recovered};
use rusqlite::{Connection, params};

use crate::common;

const V1_SCHEMA: &str = include_str!("../golden/v1.sql");

#[tokio::test]
async fn a_host_keeps_one_pin_in_lowercase_and_a_recorded_key_replaces_it() {
    let harness = common::harness().await;
    harness
        .store
        .put_pin(PinRow {
            chain: ChainId::Bitcoin,
            host: String::from("Electrum.Example.COM"),
            port: Some(50002),
            pin: SpkiPin { sha256: [1u8; 32], first_seen_unix_secs: 1_700_000_000 },
        })
        .await
        .unwrap();
    harness
        .store
        .put_pin(PinRow {
            chain: ChainId::Bitcoin,
            host: String::from("electrum.example.com"),
            port: Some(50002),
            pin: SpkiPin { sha256: [2u8; 32], first_seen_unix_secs: 1_700_000_900 },
        })
        .await
        .unwrap();

    let rows = harness.store.list_pins().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = rows.first().expect("one row");
    assert_eq!(row.host, "electrum.example.com");
    assert_eq!(row.port, Some(50002));
    assert_eq!(row.pin, SpkiPin { sha256: [2u8; 32], first_seen_unix_secs: 1_700_000_900 });
    assert_eq!(row.chain, ChainId::Bitcoin);
}

#[tokio::test]
async fn each_port_of_a_host_keeps_a_pin_of_its_own() {
    let harness = common::harness().await;
    let row = |port, fill| PinRow {
        chain: ChainId::Bitcoin,
        host: String::from("electrum.example.com"),
        port,
        pin: SpkiPin { sha256: [fill; 32], first_seen_unix_secs: 1 },
    };
    let written = vec![row(None, 1), row(Some(50001), 2), row(Some(50002), 3)];
    for pin in &written {
        harness.store.put_pin(pin.clone()).await.unwrap();
    }

    assert_eq!(harness.store.list_pins().await.unwrap(), written);
}

#[tokio::test]
async fn pins_on_every_chain_are_listed_together_in_chain_order() {
    let harness = common::harness().await;
    harness
        .store
        .put_pin(PinRow {
            chain: ChainId::Litecoin,
            host: String::from("two.example.com"),
            port: Some(50002),
            pin: SpkiPin { sha256: [4u8; 32], first_seen_unix_secs: 2 },
        })
        .await
        .unwrap();
    harness
        .store
        .put_pin(PinRow {
            chain: ChainId::Bitcoin,
            host: String::from("one.example.com"),
            port: Some(50002),
            pin: SpkiPin { sha256: [3u8; 32], first_seen_unix_secs: 1 },
        })
        .await
        .unwrap();

    let chains: Vec<ChainId> =
        harness.store.list_pins().await.unwrap().into_iter().map(|row| row.chain).collect();
    assert_eq!(chains, vec![ChainId::Bitcoin, ChainId::Litecoin]);
}

#[tokio::test]
async fn every_pin_a_version_1_file_holds_is_kept_for_its_whole_host() {
    let scratch = tempfile::tempdir().unwrap();
    let connection = Connection::open(common::db_path(scratch.path())).unwrap();
    connection.execute_batch(V1_SCHEMA).unwrap();
    let insert =
        "INSERT INTO tls_pins (chain, host, spki_sha256, first_seen) VALUES (?1, ?2, ?3, ?4)";
    connection.execute(insert, params!["bitcoin", "one.example", [5u8; 32].as_slice(), 7]).unwrap();
    connection
        .execute(insert, params!["litecoin", "two.example", [6u8; 32].as_slice(), 8])
        .unwrap();
    connection.pragma_update(None, "user_version", 1).unwrap();
    drop(connection);

    let clock = Arc::new(FakeClock::default());
    let (store, recovered) = common::open_in(scratch.path(), &clock).await.unwrap();
    assert_eq!(recovered, Recovered::No);
    assert_eq!(
        store.list_pins().await.unwrap(),
        vec![
            PinRow {
                chain: ChainId::Bitcoin,
                host: String::from("one.example"),
                port: None,
                pin: SpkiPin { sha256: [5u8; 32], first_seen_unix_secs: 7 },
            },
            PinRow {
                chain: ChainId::Litecoin,
                host: String::from("two.example"),
                port: None,
                pin: SpkiPin { sha256: [6u8; 32], first_seen_unix_secs: 8 },
            },
        ]
    );
    store.close().await.unwrap();
}
