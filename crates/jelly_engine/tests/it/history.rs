use jelly_core::{Amount, AssetId, ChainId, TxDirection, TxId, TxRecord, WalletEvent};
use jelly_engine::{TxQuery, test_util};

use crate::common::{Harness, add_synced_address, harness};

async fn emit(harness: &Harness, record: TxRecord) {
    test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(record)).await;
    test_util::settled(&harness.engine).await;
}

/// The addresses are the pair in wallet-core's `BitcoinCash.LegacyToCashAddr`.
#[tokio::test]
async fn a_search_for_an_address_finds_it_however_the_user_spells_it() {
    const CASHADDR: &str = "bitcoincash:qruxj7zq6yzpdx8dld0e9hfvt7u47zrw9gfr5hy0vh";
    const LEGACY: &str = "1PeUvjuxyf31aJKX6kCXuaqxhmG78ZUdL1";
    let chain = ChainId::BitcoinCash;
    let harness = harness().await;
    harness.builder.install(&[chain]);
    harness.seed_wallet("searched").await;
    let address = add_synced_address(&harness, chain).await;
    for (txid, counterparty) in [("wanted", CASHADDR), ("other", "bitcoincash:other")] {
        let id = TxId::new(chain, txid);
        let amount = Amount::from_base_units(5);
        let record = TxRecord::builder(
            AssetId::Native(chain),
            address.id,
            id,
            TxDirection::Outgoing,
            amount,
        )
        .counterparty(counterparty)
        .seen_at(1_700_000_000)
        .build();
        emit(&harness, record).await;
    }
    let found = async |search: &str| {
        let query =
            TxQuery { chain: Some(chain), search: Some(search.to_owned()), ..TxQuery::default() };
        let rows = harness.engine.list_txs(query).await.unwrap().rows;
        rows.into_iter().map(|row| row.txid).collect::<Vec<_>>()
    };
    for search in [CASHADDR, LEGACY, " qruxj7zq6yz ", "WANT"] {
        assert_eq!(found(search).await, ["wanted"], "{search}");
    }
    assert_eq!(found("  ").await.len(), 2, "an empty search is none");
    assert!(found("bitcoincash:nobody").await.is_empty());
}
