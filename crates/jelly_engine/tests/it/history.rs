use jelly_core::{
    Amount, AssetId, ChainId, TxDirection, TxId, TxRecord, TxRequest, WalletEvent,
    test_util::TxRequestBuilder,
};
use jelly_engine::{KnownParty, TxQuery, test_util};

use crate::common::{Harness, add_synced_address, harness};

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
        test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(record)).await;
    }
    test_util::settled(&harness.engine).await;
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

fn contact(name: &str) -> KnownParty {
    KnownParty { name: Some(name.to_owned()), is_own: false }
}

/// Whose address `request` pays, as its review says.
async fn payee(harness: &Harness, request: TxRequest) -> Option<KnownParty> {
    harness.engine.prepare_tx(request).await.expect("it builds").payee
}

async fn wallet(chain: ChainId) -> (Harness, i64) {
    let harness = harness().await;
    harness.builder.install(&[chain]);
    harness.seed_wallet("parties").await;
    test_util::wait_for_pass(&harness.engine, chain, 0).await;
    let from = add_synced_address(&harness, chain).await.id;
    (harness, from)
}

fn request(chain: ChainId, from: i64, to: &str) -> TxRequest {
    TxRequestBuilder::new(from, to, AssetId::Native(chain), Amount::from_base_units(10_000)).build()
}

#[tokio::test]
async fn a_review_and_the_history_name_contacts_and_own_addresses() {
    const TON: ChainId = ChainId::Ton;
    const RAW: &str = "0:8a8627861a5dd96c9db3ce0807b122da5ed473934ce7568a5b4b1c361cbb28ae";
    let (harness, from) = wallet(TON).await;
    let engine = &harness.engine;
    engine.add_contact(TON, RAW, None, "Alice", None).await.unwrap();
    let friendly = jelly_chains::chains().entry(TON).listed_spelling(RAW);
    assert_ne!(friendly, RAW);
    assert_eq!(payee(&harness, request(TON, from, &friendly)).await, Some(contact("Alice")));
    let (txid, amount) = (TxId::new(TON, "rent"), Amount::from_base_units(5));
    let paid = TxRecord::builder(AssetId::Native(TON), from, txid, TxDirection::Outgoing, amount)
        .counterparty(RAW)
        .seen_at(1_700_000_000);
    test_util::event_sink(engine).emit(WalletEvent::TxDetected(paid.build())).await;
    test_util::settled(engine).await;
    let row = engine.list_txs(TxQuery::default()).await.unwrap().rows.remove(0);
    assert_eq!(row.party, Some(contact("Alice")));

    let own = engine.list_addresses(Some(TON)).await.unwrap().remove(0);
    let to_own = || request(TON, from, &own.address);
    let own_party =
        |name: Option<&str>| Some(KnownParty { name: name.map(str::to_owned), is_own: true });
    assert_eq!(payee(&harness, to_own()).await, own_party(None));
    engine.set_address_label(own.id, Some(String::from("Savings"))).await.unwrap();
    assert_eq!(payee(&harness, to_own()).await, own_party(Some("Savings")));
    let stranger = "EQAIsixsrb93f9kDyplo_bK5OdgW5r0WCcIJZdGOUG1B282S";
    assert_eq!(payee(&harness, request(TON, from, stranger)).await, None);
}

#[tokio::test]
async fn an_address_that_people_share_is_named_by_its_tag() {
    const XRP: ChainId = ChainId::Xrp;
    const EXCHANGE: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";
    let (harness, from) = wallet(XRP).await;
    for (tag, name) in [("1", "Mine"), ("2", "Theirs")] {
        harness.engine.add_contact(XRP, EXCHANGE, Some(tag), name, None).await.unwrap();
    }
    let payee_at = async |destination_tag| {
        payee(&harness, TxRequest { destination_tag, ..request(XRP, from, EXCHANGE) }).await
    };
    let (txid, amount) = (TxId::new(XRP, "deposit"), Amount::from_base_units(5));
    let deposit =
        TxRecord::builder(AssetId::Native(XRP), from, txid, TxDirection::Incoming, amount)
            .counterparty(EXCHANGE)
            .seen_at(1_700_000_000);
    let events = test_util::event_sink(&harness.engine);
    events.emit(WalletEvent::TxDetected(deposit.build())).await;
    test_util::settled(&harness.engine).await;
    let sender =
        async || harness.engine.list_txs(TxQuery::default()).await.unwrap().rows.remove(0).party;
    assert_eq!(sender().await, None, "it could be either");
    assert_eq!(payee_at(Some(1)).await, Some(contact("Mine")));
    assert_eq!(payee_at(Some(2)).await, Some(contact("Theirs")));
    assert_eq!(payee_at(Some(3)).await, None);
    assert_eq!(payee_at(None).await, None, "both need a tag");
    harness.engine.add_contact(XRP, EXCHANGE, None, "Exchange", None).await.unwrap();
    assert_eq!(payee_at(Some(3)).await, Some(contact("Exchange")));
    assert_eq!(sender().await, Some(contact("Exchange")));
}
