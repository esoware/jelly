use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, CursorBytes, CursorScope, ScanAdvance, ScanStream,
};
use jelly_store::{StoreError, SyncBatch, TxFilter};

use crate::common::{self, record};

#[tokio::test]
async fn one_batch_commits_records_balances_and_progress_together() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "batch").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qbatch").await;
    let stream = ScanStream::BitcoinElectrumStatus;

    let batch = SyncBatch {
        txs: vec![record(address.id, "batched", Some(1_700_000_000))],
        balances: vec![BalanceUpdate {
            address_id: address.id,
            asset: AssetId::Native(ChainId::Bitcoin),
            balance: Amount::from_base_units(7),
        }],
        scans: vec![ScanAdvance {
            scope: CursorScope::Address(address.id),
            stream,
            cursor: CursorBytes::copied(b"height:800000"),
        }],
    };
    harness.store.apply_sync_batch(batch).await.unwrap();

    assert_eq!(harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows.len(), 1);
    assert_eq!(harness.store.list_balances(wallet.id).await.unwrap().len(), 1);
    assert_eq!(
        common::scan(&harness.store, address.id, stream).await,
        Some(b"height:800000".to_vec())
    );
}

#[tokio::test]
async fn a_batch_that_names_a_missing_address_writes_nothing_at_all() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "atomic").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qatomic").await;
    let stream = ScanStream::BitcoinElectrumStatus;

    let batch = SyncBatch {
        txs: vec![record(address.id, "good", Some(1_700_000_000)), record(404, "orphan", None)],
        scans: vec![ScanAdvance {
            scope: CursorScope::Address(address.id),
            stream,
            cursor: CursorBytes::copied(b"height:900000"),
        }],
        ..SyncBatch::default()
    };
    let error = harness.store.apply_sync_batch(batch).await.expect_err("the batch is refused");
    assert!(matches!(error, StoreError::NotFound { entity: "address", .. }), "{error:?}");

    assert!(harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows.is_empty());
    assert_eq!(common::scan(&harness.store, address.id, stream).await, None);
}
