use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, CursorBytes, CursorScope, ScanAdvance, ScanStream,
};
use jelly_store::{StoreError, TxFilter};

use crate::common::{self, record};

#[tokio::test]
async fn one_batch_commits_records_balances_and_progress_together() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "batch").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qbatch").await;
    let stream = ScanStream::BitcoinElectrumStatus;

    let batched = record(address.id, "batched", Some(1_700_000_000));
    let native = AssetId::Native(ChainId::Bitcoin);
    let balance = BalanceUpdate::new(address.id, native, Amount::from_base_units(7));
    let advance = ScanAdvance {
        scope: CursorScope::Address(address.id),
        stream,
        cursor: CursorBytes::copied(b"height:800000"),
    };
    let writing = harness.store.transact(move |writer| {
        writer.put_tx(&batched)?;
        writer.put_balance(&balance)?;
        writer.put_scan(&advance)
    });
    writing.await.unwrap();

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

    let (good, orphan) =
        (record(address.id, "good", Some(1_700_000_000)), record(404, "orphan", None));
    let advance = ScanAdvance {
        scope: CursorScope::Address(address.id),
        stream,
        cursor: CursorBytes::copied(b"height:900000"),
    };
    let writing = harness.store.transact(move |writer| {
        writer.put_scan(&advance)?;
        writer.put_tx(&good)?;
        writer.put_tx(&orphan)
    });
    let error = writing.await.expect_err("the batch is refused");
    assert!(matches!(error, StoreError::NotFound { entity: "address", .. }), "{error:?}");

    assert!(harness.store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows.is_empty());
    assert_eq!(common::scan(&harness.store, address.id, stream).await, None);
}
