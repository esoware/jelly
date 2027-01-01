use std::time::Duration;

use jelly_core::{
    ChainId, Clock as _, CursorBytes, CursorScope, ReservationSlot, ScanAdvance, ScanStream,
};
use jelly_store::{Store, StoreError, Writer};
use rusqlite::Connection;

use crate::common::{self, scan};

async fn advance(
    store: &Store,
    address_id: i64,
    stream: ScanStream,
    value: &[u8],
) -> Result<(), StoreError> {
    let scope = CursorScope::Address(address_id);
    let advance = ScanAdvance { scope, stream, cursor: CursorBytes::copied(value) };
    store.transact(move |writer| writer.put_scan(&advance)).await
}

async fn held(store: &Store, address_id: i64, slot: ReservationSlot) -> Option<Vec<u8>> {
    let rows = store
        .load_reservations(vec![CursorScope::Address(address_id)], vec![slot])
        .await
        .expect("the reservations load");
    rows.first().map(|row| row.payload.with_bytes(<[u8]>::to_vec))
}

#[tokio::test]
async fn a_cursor_round_trips_and_is_replaced_in_place() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "cursors").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qcursor").await;
    let stream = ScanStream::BitcoinElectrumStatus;

    advance(&harness.store, address.id, stream, b"first").await.unwrap();
    assert_eq!(scan(&harness.store, address.id, stream).await, Some(b"first".to_vec()));

    advance(&harness.store, address.id, stream, b"second").await.unwrap();
    assert_eq!(scan(&harness.store, address.id, stream).await, Some(b"second".to_vec()));
}

#[tokio::test]
async fn a_cursor_that_is_stored_already_is_not_written_again() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "unchanged").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ton, "UQunchanged").await;
    let created_at = harness.clock.now_secs().unwrap();
    let (quiet, busy) = (ScanStream::TonTransactions, ScanStream::TronTransfers);
    for busy_bytes in [b"first".as_slice(), b"second"] {
        advance(&harness.store, address.id, quiet, b"same").await.unwrap();
        advance(&harness.store, address.id, busy, busy_bytes).await.unwrap();
        harness.clock.advance(Duration::from_secs(60));
    }

    let closed = harness.close().await;
    let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
    let stored = |stream: ScanStream| -> (Vec<u8>, i64) {
        let sql = "SELECT cursor, updated_at FROM scan_cursors WHERE namespace = ?1";
        connection
            .query_row(sql, [stream.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("the cursor is stored")
    };
    assert_eq!(stored(quiet), (b"same".to_vec(), created_at));
    assert_eq!(stored(busy), (b"second".to_vec(), created_at + 60));
}

#[tokio::test]
async fn progress_and_a_reservation_do_not_share_a_slot() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "namespaces").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Ethereum, "0xcursor").await;

    harness
        .store
        .reserve(
            CursorScope::Address(address.id),
            ReservationSlot::EvmNonces,
            CursorBytes::copied(b"nonces"),
        )
        .await
        .unwrap();
    advance(&harness.store, address.id, ScanStream::EvmLogScan, b"logs").await.unwrap();

    assert_eq!(
        scan(&harness.store, address.id, ScanStream::EvmLogScan).await,
        Some(b"logs".to_vec())
    );
    assert_eq!(
        held(&harness.store, address.id, ReservationSlot::EvmNonces).await,
        Some(b"nonces".to_vec())
    );
    assert_eq!(scan(&harness.store, address.id, ScanStream::MoneroScan).await, None);
    assert_eq!(held(&harness.store, address.id, ReservationSlot::TronSends).await, None);
}

#[tokio::test]
async fn a_load_reads_the_named_streams_of_many_addresses_at_once() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "load").await;
    let first = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qfirst").await;
    let second = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qsecond").await;
    let third = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qthird").await;
    let status = ScanStream::BitcoinElectrumStatus;

    advance(&harness.store, first.id, status, b"a").await.unwrap();
    advance(&harness.store, second.id, status, b"b").await.unwrap();
    advance(&harness.store, third.id, ScanStream::SolanaSignatures, b"c").await.unwrap();

    let scopes = [first.id, second.id, third.id].map(CursorScope::Address).to_vec();
    let rows = harness.store.load_scans(scopes, vec![status]).await.unwrap();
    assert_eq!(rows.len(), 2);
    let mut scopes: Vec<CursorScope> = rows.iter().map(|row| row.scope).collect();
    scopes.sort_unstable();
    assert_eq!(scopes, vec![CursorScope::Address(first.id), CursorScope::Address(second.id)]);
    for row in &rows {
        assert_eq!(row.stream, status);
    }

    let only_first = vec![CursorScope::Address(first.id)];
    assert!(harness.store.load_scans(Vec::new(), vec![status]).await.unwrap().is_empty());
    assert!(harness.store.load_scans(only_first.clone(), Vec::new()).await.unwrap().is_empty());
    assert!(harness.store.load_reservations(only_first, Vec::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn forgetting_reconstructible_scans_keeps_other_streams_addresses_and_reservations() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "forget").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Tron, "TCursor").await;
    let other = common::address(&harness.store, wallet.id, ChainId::Tron, "TOther").await;

    advance(&harness.store, address.id, ScanStream::TronTransfers, b"walked").await.unwrap();
    advance(&harness.store, other.id, ScanStream::TronTransfers, b"kept").await.unwrap();
    harness
        .store
        .reserve(
            CursorScope::Address(address.id),
            ReservationSlot::TronSends,
            CursorBytes::copied(b"sent"),
        )
        .await
        .unwrap();

    let protected = [
        ScanStream::BitcoinElectrumStatus,
        ScanStream::LitecoinElectrumStatus,
        ScanStream::DogecoinElectrumStatus,
        ScanStream::BitcoinCashElectrumStatus,
        ScanStream::EvmLogScan,
        ScanStream::ZcashTransactions,
        ScanStream::MoneroScan,
    ];
    for stream in protected {
        advance(&harness.store, address.id, stream, b"reconciliation").await.unwrap();
    }
    let forget = async |address_ids: Vec<i64>| {
        let forgetting =
            move |writer: &Writer<'_>| writer.forget_reconstructible_scans(&address_ids);
        harness.store.transact(forgetting).await.unwrap();
    };
    forget(vec![address.id]).await;
    forget(vec![address.id]).await;
    for stream in protected {
        assert_eq!(
            scan(&harness.store, address.id, stream).await,
            Some(b"reconciliation".to_vec())
        );
    }
    forget(Vec::new()).await;

    assert_eq!(scan(&harness.store, address.id, ScanStream::TronTransfers).await, None);
    assert_eq!(
        scan(&harness.store, other.id, ScanStream::TronTransfers).await,
        Some(b"kept".to_vec())
    );
    assert_eq!(
        held(&harness.store, address.id, ReservationSlot::TronSends).await,
        Some(b"sent".to_vec())
    );
}

#[tokio::test]
async fn a_cursor_for_an_address_that_is_not_there_is_refused() {
    let harness = common::harness().await;
    let error = advance(&harness.store, 404, ScanStream::MoneroScan, b"nope")
        .await
        .expect_err("no such address");
    assert!(matches!(error, StoreError::NotFound { entity: "address", .. }), "{error:?}");

    let error = harness
        .store
        .reserve(
            CursorScope::Address(404),
            ReservationSlot::MoneroSends,
            CursorBytes::copied(b"nope"),
        )
        .await
        .expect_err("no such address");
    assert!(matches!(error, StoreError::NotFound { entity: "address", .. }), "{error:?}");
}

#[tokio::test]
async fn a_wallet_scoped_cursor_has_no_address_row_to_live_under() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "wallet scope").await;
    common::address(&harness.store, wallet.id, ChainId::Monero, "4Wallet").await;

    let advance = ScanAdvance {
        scope: CursorScope::Wallet,
        stream: ScanStream::MoneroScan,
        cursor: CursorBytes::copied(b"scan"),
    };
    let error = harness
        .store
        .transact(move |writer| writer.put_scan(&advance))
        .await
        .expect_err("nothing to file it under");
    assert!(matches!(error, StoreError::MissingReference { .. }), "{error:?}");
    let error = harness
        .store
        .reserve(CursorScope::Wallet, ReservationSlot::MoneroSends, CursorBytes::copied(b"sends"))
        .await
        .expect_err("nothing to file it under");
    assert!(matches!(error, StoreError::MissingReference { .. }), "{error:?}");

    let wallet_scope = vec![CursorScope::Wallet];
    assert!(
        harness
            .store
            .load_scans(wallet_scope.clone(), vec![ScanStream::MoneroScan])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        harness
            .store
            .load_reservations(wallet_scope, vec![ReservationSlot::MoneroSends])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn deleting_an_address_takes_its_cursors_with_it() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "cascade").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qcascade").await;
    let stream = ScanStream::BitcoinElectrumStatus;
    advance(&harness.store, address.id, stream, b"gone").await.unwrap();

    harness.store.delete_address(address.id).await.unwrap();

    assert_eq!(scan(&harness.store, address.id, stream).await, None);
}
