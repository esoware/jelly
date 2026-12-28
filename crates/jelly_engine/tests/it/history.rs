use std::fs;

use jelly_core::{
    Amount, AssetId, ChainId, CoreError, CustomToken, TokenFacts, TokenId, TxDetection,
    TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder, WalletEvent,
};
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

const FIRST_UNIX_SECS: i64 = 1_700_000_000;

fn moved(
    asset: AssetId,
    address_id: i64,
    txid: &str,
    direction: TxDirection,
    units: u128,
) -> TxRecordBuilder {
    let id = TxId::new(asset.chain(), txid);
    TxRecord::builder(asset, address_id, id, direction, Amount::from_base_units(units))
}

/// Pending and replaced rows stay out, and hidden tokens and switched-off chains stay in.
#[tokio::test]
async fn the_history_file_matches_its_golden_copy_and_replaces_no_other() {
    use TxDirection::{Incoming, Outgoing, SelfTransfer};
    let chains = [ChainId::Bitcoin, ChainId::Ethereum, ChainId::Solana];
    let harness = harness().await;
    harness.builder.install(&chains);
    harness.seed_wallet("books").await;
    let engine = &harness.engine;
    let mut ids = Vec::new();
    for chain in chains {
        ids.push(add_synced_address(&harness, chain).await.id);
    }
    let [bitcoin, ethereum, solana] = ids.try_into().unwrap();
    let [btc, eth, sol] = chains.map(AssetId::Native);
    let odd = CustomToken::new(ChainId::Ethereum, "0x4d224452801ACEd8B2F0aebE155379bb5D594381", 18)
        .unwrap();
    let facts = TokenFacts::new(18, Some("Odd"), Some("=1+2"));
    *harness.builder.state(ChainId::Ethereum).token_facts.lock() = Some(facts);
    engine.add_token(odd, "Odd", "=1+2", None).await.unwrap();

    let fee = Amount::from_base_units;
    let mined = [
        moved(btc, bitcoin, "received", Incoming, 123_456_789).counterparty("bc1qstranger"),
        moved(btc, bitcoin, "moved", SelfTransfer, 5_000).fee(fee(200)),
        moved(btc, bitcoin, "sent", Outgoing, 1).fee(fee(141)).counterparty("bc1qstranger"),
        moved(eth, ethereum, "failed", Outgoing, 1_000_000_000_000_000_000)
            .fee(fee(21_000_000_000_000))
            .counterparty("0xstranger")
            .outcome(TxOutcome::Failed),
        moved(AssetId::Token(TokenId::UsdtErc20.into()), ethereum, "token", Outgoing, 2_500_000)
            .fee(fee(40_000_000_000_000))
            .counterparty("0xstranger"),
        moved(AssetId::Token(odd.into()), ethereum, "odd", Incoming, 1).counterparty("0xstranger"),
        moved(eth, ethereum, "delta:0xowner:100", Incoming, 1_000_000_000_000_000_000)
            .detection(TxDetection::BalanceDelta)
            .outcome(TxOutcome::Unknown),
        moved(AssetId::Token(TokenId::UsdtSpl.into()), solana, "swap", Outgoing, 3_500_000)
            .fee(fee(5_000))
            .rent(fee(2_039_280))
            .counterparty("Stranger"),
    ];
    for (second, builder) in (FIRST_UNIX_SECS..).zip(mined) {
        emit(&harness, builder.confirmed_at(100, Some(second), 100).build()).await;
    }
    let native_leg = moved(sol, solana, "swap", Outgoing, 1_500_000_000)
        .fee(fee(5_000))
        .counterparty("Stranger")
        .confirmed_at(100, Some(FIRST_UNIX_SECS + 7), 100);
    let pending = moved(btc, bitcoin, "pending", Outgoing, 7).seen_at(FIRST_UNIX_SECS);
    let replaced = moved(btc, bitcoin, "replaced", Outgoing, 8)
        .seen_at(FIRST_UNIX_SECS)
        .outcome(TxOutcome::Replaced);
    for builder in [native_leg, pending, replaced] {
        emit(&harness, builder.build()).await;
    }
    engine.set_token_hidden(odd.into(), true).await.unwrap();
    engine.set_chain_enabled(ChainId::Solana, false).await.unwrap();

    let folder = tempfile::tempdir().unwrap();
    let first = engine.save_history_file(folder.path().to_path_buf()).await.unwrap();
    assert_eq!(first, folder.path().join("jelly-history.csv"));
    let golden = include_str!("../golden/history.csv");
    assert_eq!(fs::read_to_string(&first).unwrap(), golden);

    fs::write(&first, b"mine").unwrap();
    let second = engine.save_history_file(folder.path().to_path_buf()).await.unwrap();
    assert_eq!(second, folder.path().join("jelly-history-2.csv"));
    assert_eq!(fs::read(&first).unwrap(), b"mine");

    engine.lock_wallet().await;
    let refused = engine.save_history_file(folder.path().to_path_buf()).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn a_note_follows_the_payment_and_a_strangers_link_stays_hidden() {
    const STRANGER: &str = "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx";
    let chain = ChainId::Ton;
    let harness = harness().await;
    harness.builder.install(&[chain]);
    harness.seed_wallet("noted").await;
    let address = add_synced_address(&harness, chain).await;
    let payment = |txid: &str, direction, amount, reference: &str| {
        let id = TxId::new(chain, txid);
        let amount = Amount::from_base_units(amount);
        TxRecord::builder(AssetId::Native(chain), address.id, id, direction, amount)
            .counterparty(STRANGER)
            .seen_at(FIRST_UNIX_SECS)
            .reference(reference)
            .build()
    };
    let listed = async |txid: &str| {
        let query = TxQuery { txid: Some(txid.to_owned()), ..TxQuery::default() };
        let mut rows = harness.engine.list_txs(query).await.unwrap().rows;
        rows.pop().map(|row| (row.reference, row.note)).unwrap()
    };
    let text = |text: &str| Some(text.to_owned());
    for (txid, reference) in [("spam", "Claim at bonus.example"), ("rent", " May\u{202e} rent\n")] {
        emit(&harness, payment(txid, TxDirection::Incoming, 5, reference)).await;
    }
    assert_eq!(listed("spam").await, (None, None));
    assert_eq!(listed("rent").await, (text("May rent"), None));

    let rent = TxId::new(chain, "rent");
    harness.engine.set_tx_note(rent.clone(), Some(" From Bob ")).await.unwrap();
    assert_eq!(listed("rent").await.1, text("From Bob"));
    harness.engine.set_tx_note(rent, Some(" ")).await.unwrap();
    assert_eq!(listed("rent").await.1, None);

    emit(&harness, payment("nothing", TxDirection::Outgoing, 0, "")).await;
    assert_eq!(listed("spam").await.0, None, "a transfer of nothing paid nobody");
    emit(&harness, payment("paid", TxDirection::Outgoing, 5, "")).await;
    assert_eq!(listed("spam").await.0, text("Claim at bonus.example"));
    assert_eq!(listed("paid").await.0, text(""));
}
