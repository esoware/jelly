use std::sync::Arc;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, CustomToken, TokenFacts,
    TokenReader as _, TxDirection, TxSource,
    test_util::{FakeEventSink, MemoryCursorStore, balances, records},
};
use jelly_tron::{
    Route, TronConfig,
    test_util::{OWNER, OWNER_KEY, RECIPIENT},
};

use crate::common::{
    Answer, Call, FakeNode, Harness, TRX, balances_only, detail, funded, history_page,
    key_material, pass, quiet_history, request, returned, watched, word,
};
use jelly_core::test_util::assert_refused;

const USDD: &str = "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz";
const STRANGER: &str = "TBdQCi6AvGhCNk17Pmhqx9eoXMRFqEBiqo";

const RESCALED: &str = "This token's contract answers with other decimals than when you added it. \
     Remove the token and add it again, or try another endpoint.";

fn usdd() -> CustomToken {
    CustomToken::new(ChainId::Tron, USDD, 18).expect("a spelled contract")
}

fn usdd_asset() -> AssetId {
    AssetId::Token(usdd().into())
}

fn text(label: &str) -> String {
    let length = word(label.len() as u128);
    format!("{}{length}{:0<64}", word(32), hex::encode(label))
}

fn view(signature: &str) -> String {
    format!(r#""{USDD}","function_selector":"{signature}""#)
}

/// What a mainnet node answers for an address that holds no contract.
const NO_CONTRACT: &str =
    r#"{"result":{"code":"CONTRACT_VALIDATE_ERROR","message":"Smart contract is not exist."}}"#;

/// What it answers for a contract without the asked method.
const NO_METHOD: &str = r#"{"result":{"result":true,"message":"524556455254206f70636f6465206578656375746564"},"constant_result":[""]}"#;

#[tokio::test]
async fn a_contract_answers_its_scale_and_labels() {
    let fake = FakeNode::new();
    fake.on_matching(Route::ConstantContract, &view("balanceOf(address)"), returned(&word(0)))
        .on_matching(Route::ConstantContract, &view("decimals()"), returned(&word(18)))
        .on_matching(Route::ConstantContract, &view("name()"), returned(&text("Decentralized USD")))
        .on_matching(Route::ConstantContract, &view("symbol()"), Answer::body(NO_METHOD));
    let facts = Harness::new(&fake).adapter.token_facts(USDD).await.unwrap();
    let expected = TokenFacts::new(18, Some("Decentralized USD"), None);
    assert_eq!(facts, Some(expected), "a label is optional");
}

#[tokio::test]
async fn an_address_without_balances_or_decimals_is_no_token() {
    for (balance, decimals) in [
        (Answer::body(NO_CONTRACT), Answer::body(NO_CONTRACT)),
        (Answer::body(NO_METHOD), returned(&word(8))),
        (returned(&word(0)), Answer::body(NO_METHOD)),
        (returned(&word(0)), returned(&word(300))),
    ] {
        let fake = FakeNode::new();
        fake.on_matching(Route::ConstantContract, &view("balanceOf(address)"), balance)
            .on_matching(Route::ConstantContract, &view("decimals()"), decimals);
        assert_eq!(Harness::new(&fake).adapter.token_facts(USDD).await.unwrap(), None);
    }
}

#[tokio::test]
async fn an_endpoint_that_fails_is_not_mistaken_for_a_missing_token() {
    let fake = FakeNode::new();
    fake.on(Route::ConstantContract, Answer::Transport);
    let error = Harness::new(&fake).adapter.token_facts(USDD).await.expect_err("nothing answered");
    assert!(!matches!(error, ChainError::InvalidInput { .. }), "{error:?}");
}

fn incoming_row() -> String {
    format!(
        r#"{{"transaction_id":"ab","token_info":{{"address":"{USDD}"}},"from":"{STRANGER}",
            "to":"{OWNER}","type":"Transfer","value":"7000",
            "block_timestamp":1786000000000}}"#
    )
}

async fn owned(tokens: &[CustomToken], cursors: &Arc<MemoryCursorStore>) -> Harness {
    let fake = quiet_history(&balances_only(OWNER));
    fake.always(Route::TokenHistory, history_page(&[&incoming_row()], None));
    fake.on(Route::TransactionInfoById, Answer::body(r#"{"blockNumber":85000000}"#));
    fake.on_matching(Route::ConstantContract, &view("balanceOf(address)"), returned(&word(7_000)));
    let harness = Harness::carrying(tokens, &fake, TronConfig::default(), Arc::clone(cursors));
    harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.expect("the owner is watched");
    harness
}

#[tokio::test]
async fn adding_a_token_reads_the_transfers_an_earlier_pass_passed_over() {
    let cursors = Arc::new(MemoryCursorStore::new());
    let sink = FakeEventSink::new();
    let before = owned(&[], &cursors).await;
    assert!(pass(&before, &sink).await.is_history_complete);
    assert!(records(&sink.drain()).is_empty(), "a transfer of an unknown token is left out");

    let after = owned(&[usdd()], &cursors).await;
    assert!(pass(&after, &sink).await.is_history_complete);
    let events = sink.drain();
    assert!(balances(&events).contains(&(1, usdd_asset(), Amount::from_base_units(7_000))));
    let [received] = records(&events).try_into().expect("the older transfer, once");
    assert_eq!((received.asset, received.direction), (usdd_asset(), TxDirection::Incoming));
    assert_eq!(received.amount, Amount::from_base_units(7_000));
}

#[tokio::test]
async fn a_token_added_again_at_another_scale_reads_its_transfers_again() {
    let rescaled = CustomToken::new(ChainId::Tron, USDD, 6).unwrap();
    // A pass without the token moves no cursor of a quiet address.
    for passes_without in 0..=2 {
        let cursors = Arc::new(MemoryCursorStore::new());
        let sink = FakeEventSink::new();
        pass(&owned(&[usdd()], &cursors).await, &sink).await;
        for _ in 0..passes_without {
            pass(&owned(&[], &cursors).await, &sink).await;
        }
        sink.drain();
        pass(&owned(&[rescaled], &cursors).await, &sink).await;
        let [received] = records(&sink.drain()).try_into().expect("the older transfer, once");
        assert_eq!(received.asset, AssetId::Token(rescaled.into()), "{passes_without}");
    }
}

/// An owner's transfer of the token, for which its contract pays the owner 5 sun.
fn paid_transfer_row() -> String {
    let data = format!("a9059cbb{}{}", word(1), word(7_000));
    format!(
        r#"{{"txID":"cd","blockNumber":85000000,"block_timestamp":1786000000000,
            "ret":[{{"contractRet":"SUCCESS","fee":900}}],
            "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
              "data":"{data}","owner_address":"{OWNER}","contract_address":"{USDD}"}}}}}}]}},
            "internal_transactions":[{{"from_address":"{USDD}","to_address":"{OWNER}",
              "data":{{"note":"call","rejected":false,"call_value":{{"_":5}}}}}}]}}"#
    )
}

#[tokio::test]
async fn removing_a_token_puts_the_fee_of_its_transfer_back_on_the_trx_it_moved() {
    let cursors = Arc::new(MemoryCursorStore::new());
    for (tokens, fees) in [
        (&[usdd()][..], vec![(TRX, None), (usdd_asset(), Some(900))]),
        (&[], vec![(TRX, Some(900))]),
    ] {
        let fake = quiet_history(&balances_only(OWNER));
        fake.always(Route::NativeHistory, history_page(&[&paid_transfer_row()], None));
        let harness = Harness::carrying(tokens, &fake, TronConfig::default(), Arc::clone(&cursors));
        harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
        let sink = FakeEventSink::new();
        pass(&harness, &sink).await;
        let reported = records(&sink.drain());
        let is_trx_whole = reported
            .iter()
            .filter(|record| record.asset == TRX)
            .all(|record| record.source == TxSource::Whole);
        assert!(is_trx_whole, "a stored fee would stay on the TRX row");
        let mut recorded: Vec<(AssetId, Option<u128>)> = reported
            .iter()
            .map(|record| (record.asset, record.fee.map(Amount::base_units)))
            .collect();
        recorded.sort_unstable();
        assert_eq!(recorded, fees, "{tokens:?}");
    }
}

/// The node answers the first page of the native history and then only refuses.
#[tokio::test]
async fn a_token_added_and_removed_around_a_failed_walk_leaves_the_fee_on_its_trx_row() {
    let cursors = Arc::new(MemoryCursorStore::new());
    let mut fees = Vec::new();
    for (tokens, has_failed) in [(&[][..], false), (&[usdd()], true), (&[], false)] {
        let fake = quiet_history(&balances_only(OWNER));
        let later = paid_transfer_row().replace("1786000000000", "1786000003000");
        let later = later.replace(r#""txID":"cd""#, r#""txID":"ce""#);
        let next = has_failed.then_some("Fp1");
        fake.always(Route::NativeHistory, history_page(&[&paid_transfer_row(), &later], next));
        fake.on_matching(Route::NativeHistory, "_timestamp=1786000003000", Answer::Status(429));
        if has_failed {
            fake.always(Route::TokenHistory, Answer::Status(429));
            fake.always(Route::InternalHistory, Answer::Status(429));
        }
        let harness = Harness::carrying(tokens, &fake, TronConfig::default(), Arc::clone(&cursors));
        harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
        let sink = FakeEventSink::new();
        assert_eq!(pass(&harness, &sink).await.is_history_complete, !has_failed);
        let reported = records(&sink.drain());
        let row = reported.iter().find(|record| record.asset == TRX).expect("the TRX it moved");
        fees.push(row.fee.map(Amount::base_units));
    }
    assert_eq!(fees, [Some(900), None, Some(900)]);
}

#[tokio::test]
async fn a_send_of_an_added_token_calls_its_contract_and_never_repeats_its_ticker() {
    let fake = quiet_history(&funded(100_000_000));
    fake.on_matching(Route::ConstantContract, &view("decimals()"), returned(&word(18)));
    let harness = Harness::carrying(
        &[usdd()],
        &fake,
        TronConfig::default(),
        Arc::new(MemoryCursorStore::new()),
    );
    harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let unsigned =
        harness.adapter.build_tx(&request(usdd_asset(), RECIPIENT, 1_000)).await.unwrap();
    assert_eq!(unsigned.preview.asset, usdd_asset());
    assert_eq!(unsigned.preview.to, RECIPIENT);
    assert_eq!(detail(&unsigned.preview.details, "Token contract"), Some(USDD));
    let contract = detail(&unsigned.preview.details, "Contract");
    assert_eq!(contract, Some("Transfer of a token you added"));
    harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).expect("the owner signs");

    let stranger = Harness::new(&quiet_history(&funded(100_000_000)));
    stranger.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let error = stranger
        .adapter
        .sign_tx(&unsigned, &[key_material(OWNER_KEY)])
        .expect_err("a token this wallet does not carry");
    assert!(matches!(error, ChainError::Signing(_)), "{error:?}");
}

#[tokio::test]
async fn an_added_token_is_sent_only_while_its_contract_answers_the_same_decimals() {
    let fake = quiet_history(&funded(100_000_000));
    fake.on_matching(Route::ConstantContract, &view("decimals()"), returned(&word(6))).on_matching(
        Route::ConstantContract,
        &view("decimals()"),
        returned(&word(18)),
    );
    let harness = Harness::carrying(
        &[usdd()],
        &fake,
        TronConfig::default(),
        Arc::new(MemoryCursorStore::new()),
    );
    harness.adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    let send = request(usdd_asset(), RECIPIENT, 1_000);
    let error = harness.adapter.build_tx(&send).await.expect_err("the contract answers six");
    assert_refused(&error, RESCALED);

    for _ in 0..2 {
        harness.adapter.quote_fee(&send).await.expect("the contract answered eighteen");
    }
    let is_decimals =
        |call: &&Call| call.body.as_ref().is_some_and(|body| body.contains("decimals()"));
    assert_eq!(fake.calls().iter().filter(is_decimals).count(), 2, "the match is remembered");
}
