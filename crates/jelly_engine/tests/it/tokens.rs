use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainId, Coin, CoreError, CustomToken, Token, TokenFacts,
    TokenId, TokenLogo, TxDirection, TxId, TxRecord, TxRetraction, WalletEvent,
};
use jelly_engine::{IndexLabels, TokenInspection, TxQuery, test_util};
use tokio::task::yield_now;
use tokio::time::{pause, sleep};

use crate::common::{Harness, drain, harness, run_pass};

const CHAIN: ChainId = ChainId::Ethereum;
const APE: &str = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";

fn ape() -> CustomToken {
    CustomToken::new(CHAIN, APE, 18).expect("a spelled contract")
}

fn answer(harness: &Harness, decimals: u8, name: &str, symbol: &str) {
    let facts = TokenFacts::new(decimals, Some(name), Some(symbol));
    *harness.builder.state(CHAIN).token_facts.lock() = Some(facts);
}

/// A wallet whose Ethereum adapter reads the same token at any contract.
async fn unlocked() -> Harness {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    harness.seed_wallet("tokens").await;
    answer(&harness, 18, "ApeCoin", "APE");
    harness
}

async fn add_ape(harness: &Harness) {
    harness.engine.add_token(ape(), "ApeCoin", "APE", None).await.expect("the token is added");
}

#[tokio::test]
async fn a_contract_is_inspected_under_its_one_spelling() {
    let harness = unlocked().await;
    let pasted = format!("  {} ", APE.to_ascii_lowercase());
    let inspected =
        harness.engine.inspect_token(CHAIN, &pasted, IndexLabels::default()).await.unwrap();
    assert_eq!(
        inspected,
        TokenInspection {
            token: ape(),
            name: Some(String::from("ApeCoin")),
            symbol: Some(String::from("APE")),
            resembles: None,
            has_permanent_delegate: false,
            is_mintless: false,
        }
    );

    let facts = TokenFacts::new(18, Some("ApeCoin"), Some("APE"));
    let facts = TokenFacts { has_permanent_delegate: true, is_mintless: true, ..facts };
    *harness.builder.state(CHAIN).token_facts.lock() = Some(facts);
    let taken = harness.engine.inspect_token(CHAIN, APE, IndexLabels::default()).await.unwrap();
    assert!(taken.has_permanent_delegate && taken.is_mintless);
}

#[tokio::test]
async fn a_contract_that_is_no_token_is_refused_in_words_a_user_can_act_on() {
    let harness = unlocked().await;
    *harness.builder.state(CHAIN).token_facts.lock() = None;
    let refused =
        harness.engine.inspect_token(CHAIN, APE, IndexLabels::default()).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        "There is no token at this address on Ethereum. Check the address and the chain."
    );
}

#[tokio::test]
async fn a_copy_of_a_listed_token_is_called_out_and_the_token_itself_is_not() {
    let harness = unlocked().await;
    answer(&harness, 6, "Tether USD", "USD\u{20ae}");
    let copy = harness.engine.inspect_token(CHAIN, APE, IndexLabels::default()).await.unwrap();
    assert_eq!(copy.resembles, Some(Coin::Usdt));

    let listed = TokenId::UsdtErc20;
    let real = harness
        .engine
        .inspect_token(CHAIN, listed.contract(), IndexLabels::default())
        .await
        .unwrap();
    assert_eq!(real.resembles, None);
    let token = CustomToken::new(CHAIN, listed.contract(), 6).unwrap();
    let refused = harness.engine.add_token(token, "Tether", "USDT", None).await.unwrap_err();
    assert!(matches!(refused, CoreError::AlreadyExists { entity: "token" }), "{refused:?}");
}

#[tokio::test]
async fn a_label_only_the_index_gave_is_checked_for_imitation_too() {
    let harness = unlocked().await;
    *harness.builder.state(CHAIN).token_facts.lock() = Some(TokenFacts::new(6, None, None));
    let labels = IndexLabels { name: Some("Tether USD"), symbol: Some(" USDT ") };
    let nameless = harness.engine.inspect_token(CHAIN, APE, labels).await.unwrap();
    assert_eq!(nameless.symbol.as_deref(), Some("USDT"));
    assert_eq!(nameless.resembles, Some(Coin::Usdt));

    answer(&harness, 18, "ApeCoin", "APE");
    let named = harness.engine.inspect_token(CHAIN, APE, labels).await.unwrap();
    assert_eq!(named.name.as_deref(), Some("ApeCoin"), "the chain's own label wins");
    assert_eq!(named.resembles, None);
}

#[tokio::test]
async fn hiding_a_token_during_a_rebuild_keeps_it_out_of_the_price_feed() {
    let harness = unlocked().await;
    add_ape(&harness).await;
    let shown = harness.engine.shown_tokens();
    harness.builder.hold_next_build();
    let engine = harness.engine.clone();
    let rebuild = tokio::spawn(async move { test_util::rebuild_adapters(&engine).await });
    harness.builder.build_started().await;
    harness.engine.set_token_hidden(ape().into(), true).await.unwrap();
    harness.builder.release();
    rebuild.await.unwrap().unwrap();
    assert!(shown.borrow().is_empty(), "{:?}", shown.borrow());
}

#[tokio::test]
async fn a_chain_that_is_off_or_has_no_tokens_is_refused_before_any_read() {
    let harness = unlocked().await;
    let off =
        harness.engine.inspect_token(ChainId::Bsc, APE, IndexLabels::default()).await.unwrap_err();
    assert!(matches!(off, CoreError::NoAdapter { chain: ChainId::Bsc, .. }), "{off:?}");
    let address = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    let none = harness
        .engine
        .inspect_token(ChainId::Bitcoin, address, IndexLabels::default())
        .await
        .unwrap_err();
    assert_eq!(none.to_string(), "Jelly cannot add tokens on Bitcoin.");
}

#[tokio::test]
async fn an_added_token_reaches_the_adapters_and_the_price_feed_until_it_is_removed() {
    let harness = unlocked().await;
    let shown = harness.engine.shown_tokens();
    let logo = TokenLogo { webp: vec![1, 2, 3], color: String::from("#0054fa") };
    harness.engine.add_token(ape(), " ApeCoin ", "APE", Some(logo)).await.unwrap();
    assert_eq!(harness.builder.last_request().tokens, [ape()]);
    assert_eq!(*shown.borrow(), BTreeSet::from([ape()]));
    let listed = harness.engine.list_tokens().await.unwrap();
    assert_eq!(listed.custom.len(), 1);
    assert_eq!((listed.custom[0].name.as_str(), listed.custom[0].token), ("ApeCoin", ape()));
    assert_eq!(listed.custom[0].logo.as_ref().unwrap().color, "#0054fa");

    harness.engine.update_token(ape(), "Ape", "APE2", None).await.unwrap();
    let edited = harness.engine.list_tokens().await.unwrap().custom.remove(0);
    assert_eq!((edited.name.as_str(), edited.symbol.as_str(), edited.logo), ("Ape", "APE2", None));

    harness.engine.remove_token(ape()).await.unwrap();
    assert!(harness.builder.last_request().tokens.is_empty());
    assert!(shown.borrow().is_empty());
    let left = harness.engine.list_tokens().await.unwrap();
    assert!(left.custom.is_empty() && left.hidden.is_empty(), "{left:?}");
}

#[tokio::test]
async fn a_token_change_rebuilds_its_own_chain_and_leaves_the_others_running() {
    const OTHER: ChainId = ChainId::Bitcoin;
    let harness = harness().await;
    harness.builder.install(&[CHAIN, OTHER]);
    harness.seed_wallet("tokens").await;
    answer(&harness, 18, "ApeCoin", "APE");
    for chain in [CHAIN, OTHER] {
        test_util::wait_for_pass(&harness.engine, chain, 0).await;
    }
    let other = harness.builder.weak(OTHER);
    let passes = test_util::sync_passes(&harness.engine, OTHER);

    for is_adding in [true, false] {
        let replaced = harness.builder.weak(CHAIN);
        let passes = test_util::sync_passes(&harness.engine, CHAIN);
        if is_adding {
            add_ape(&harness).await;
        } else {
            harness.engine.remove_token(ape()).await.unwrap();
        }
        let request = harness.builder.last_request();
        assert!(request.chains.contains(&CHAIN) && !request.chains.contains(&OTHER));
        test_util::wait_for_pass(&harness.engine, CHAIN, passes).await;
        assert!(replaced.upgrade().is_none(), "the adapter without the change was kept");
    }
    assert!(other.upgrade().is_some(), "an adapter nothing changed for was replaced");
    assert_eq!(test_util::sync_passes(&harness.engine, OTHER), passes, "its loop started over");
    run_pass(&harness, OTHER).await;
}

#[tokio::test]
async fn a_token_added_while_another_chain_is_rebuilt_reaches_its_adapter() {
    const OTHER: ChainId = ChainId::Bitcoin;
    let harness = harness().await;
    harness.builder.install(&[CHAIN, OTHER]);
    harness.seed_wallet("tokens").await;
    answer(&harness, 18, "ApeCoin", "APE");
    harness.builder.hold_next_build();
    let engine = harness.engine.clone();
    let rebuild = tokio::spawn(async move { engine.set_chain_enabled(OTHER, true).await });
    harness.builder.build_started().await;
    let engine = harness.engine.clone();
    let adding = tokio::spawn(async move { engine.add_token(ape(), "ApeCoin", "APE", None).await });
    while harness.engine.list_tokens().await.unwrap().custom.is_empty() {
        yield_now().await;
    }
    harness.builder.release();
    adding.await.unwrap().unwrap();
    rebuild.await.unwrap().unwrap();

    let request = harness.builder.last_request();
    assert_eq!(request.tokens, [ape()]);
    assert!(request.chains.contains(&CHAIN) && !request.chains.contains(&OTHER));
    for chain in [CHAIN, OTHER] {
        assert!(harness.builder.weak(chain).upgrade().is_some(), "{chain} has no adapter");
        run_pass(&harness, chain).await;
    }
}

#[tokio::test]
async fn the_scale_is_read_from_the_chain_and_never_taken_from_the_caller() {
    let harness = unlocked().await;
    answer(&harness, 6, "ApeCoin", "APE");
    let refused = harness.engine.add_token(ape(), "ApeCoin", "APE", None).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        "This token has changed since you looked it up. Look it up again."
    );
    answer(&harness, 39, "Fine", "FINE");
    let too_fine =
        harness.engine.inspect_token(CHAIN, APE, IndexLabels::default()).await.unwrap_err();
    assert_eq!(too_fine.to_string(), "This token has more decimals than Jelly supports.");
    assert!(harness.engine.list_tokens().await.unwrap().custom.is_empty());
}

#[tokio::test]
async fn a_hidden_token_keeps_syncing_but_is_neither_priced_nor_totaled() {
    let harness = unlocked().await;
    add_ape(&harness).await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let sink = test_util::event_sink(&harness.engine);
    for asset in [AssetId::Token(ape().into()), AssetId::Token(TokenId::UsdtErc20.into())] {
        let balance = Amount::from_base_units(5);
        let update = BalanceUpdate::new(added.id, asset, balance);
        sink.emit(WalletEvent::BalanceChanged(update)).await;
    }
    test_util::settled(&harness.engine).await;
    assert_eq!(harness.engine.list_balance_totals().await.unwrap().len(), 2);

    let shown = harness.engine.shown_tokens();
    let tokens = [Token::Custom(ape()), Token::Listed(TokenId::UsdtErc20)];
    for token in tokens {
        harness.engine.set_token_hidden(token, true).await.unwrap();
    }
    assert!(shown.borrow().is_empty());
    assert!(harness.engine.list_balance_totals().await.unwrap().is_empty());
    let mut hidden = harness.engine.list_tokens().await.unwrap().hidden;
    hidden.sort_unstable_by_key(|token| matches!(token, Token::Listed(_)));
    assert_eq!(hidden, tokens);
    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    assert_eq!(harness.builder.last_request().tokens, [ape()], "it misses nothing meanwhile");

    harness.engine.set_token_hidden(ape().into(), false).await.unwrap();
    assert_eq!(*shown.borrow(), BTreeSet::from([ape()]));
}

#[tokio::test]
async fn locking_or_switching_a_chain_off_stops_pricing_its_tokens() {
    let harness = unlocked().await;
    add_ape(&harness).await;
    let shown = harness.engine.shown_tokens();
    harness.engine.set_chain_enabled(CHAIN, false).await.unwrap();
    assert!(shown.borrow().is_empty());
    harness.engine.set_chain_enabled(CHAIN, true).await.unwrap();
    assert_eq!(shown.borrow().len(), 1);
    harness.engine.lock_wallet().await;
    assert!(shown.borrow().is_empty());
    let locked = harness.engine.list_tokens().await.unwrap_err();
    assert!(matches!(locked, CoreError::Locked), "{locked:?}");
}

#[tokio::test]
async fn a_retraction_lands_at_its_place_among_the_records() {
    let harness = unlocked().await;
    let added = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    let mut events = harness.engine.subscribe();
    let sink = test_util::event_sink(&harness.engine);
    let native = |txid: &str| {
        TxRecord::builder(
            AssetId::Native(CHAIN),
            added.id,
            TxId::new(CHAIN, txid),
            TxDirection::Outgoing,
            Amount::from_base_units(5),
        )
        .build()
    };
    let retract = |txid: &str| {
        let retraction = TxRetraction { address_id: added.id, txid: TxId::new(CHAIN, txid) };
        WalletEvent::TxRetracted(retraction)
    };
    sink.emit(WalletEvent::TxDetected(native("0x01"))).await;
    sink.emit(retract("0x01")).await;
    sink.emit(retract("0x02")).await;
    sink.emit(WalletEvent::TxDetected(native("0x02"))).await;
    test_util::settled(&harness.engine).await;
    let rows = harness.engine.list_txs(TxQuery::default()).await.unwrap().rows;
    let txids: Vec<&str> = rows.iter().map(|row| row.txid.as_str()).collect();
    assert_eq!(txids, ["0x02"]);

    let mut retracted = Vec::new();
    for event in drain(&mut events) {
        if let WalletEvent::TxRetracted(retraction) = event {
            retracted.push(retraction.txid.value().to_owned());
        }
    }
    assert_eq!(retracted, ["0x01"], "one that deletes nothing is not announced");
}

#[tokio::test]
async fn bug_a_token_read_in_flight_does_not_keep_the_keys_past_a_lock() {
    let harness = unlocked().await;
    let request = harness.builder.last_request();
    let session_key = &request.account_keys[&ChainId::Monero];
    let state = harness.builder.state(CHAIN);
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let engine = harness.engine.clone();
    let _adding =
        tokio::spawn(async move { engine.add_token(ape(), "ApeCoin", "APE", None).await });
    state.read_started.notified().await;

    let holders_while_open = Arc::strong_count(session_key);
    harness.engine.lock_wallet().await;
    pause();
    sleep(Duration::from_secs(1)).await;
    assert!(
        Arc::strong_count(session_key) < holders_while_open,
        "a locked wallet must drop its session and the seed in it, not keep them for as long as a \
         node takes to answer"
    );
}
