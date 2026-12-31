use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainError, ChainId, Clock as _, CoreError, ErrorCode, FeeSelection,
    PendingTxId, RejectionKind, RetryPolicy, SendAmount, TokenId, TxDirection, TxId, TxOutcome,
    TxRecord, TxRequest, TxWarningKind, WalletEvent, test_util::TxRequestBuilder,
};
use jelly_engine::{PassphraseInput, PendingChange, TxQuery, test_util};
use jelly_keypair::test_util::TEST_PHRASE;
use tokio::task::yield_now;
use tokio::time::{advance, pause, sleep, timeout};

use crate::common::{
    Harness, OTHER_PASSWORD, PASSWORD, Step, add_synced_address, detected_so_far, harness,
    next_announced, run_pass, secret,
};

const RECIPIENT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
const CHAIN: ChainId = ChainId::Bitcoin;
const EVM_RECIPIENT: &str = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";

/// Bitcoin gives a review five minutes.
const PAST_EXPIRY: Duration = Duration::from_secs(301);

async fn ready() -> (Harness, i64) {
    ready_on(CHAIN).await
}

/// Adds the address only after the unlock's first pass finishes. A pass still running
/// could hand the fake a new watch set between two builds and change the sender its
/// previews name.
async fn ready_on(chain: ChainId) -> (Harness, i64) {
    let harness = harness().await;
    harness.builder.install(&[chain]);
    harness.seed_wallet("spender").await;
    test_util::wait_for_pass(&harness.engine, chain, 0).await;
    let added = add_synced_address(&harness, chain).await;
    (harness, added.id)
}

fn rate(sat_per_vb: &str) -> FeeSelection {
    FeeSelection::Rate { rate: String::from(sat_per_vb) }
}

fn request(from: i64) -> TxRequest {
    TxRequestBuilder::new(from, RECIPIENT, AssetId::Native(CHAIN), Amount::from_base_units(10_000))
        .build()
}

async fn send(harness: &Harness, request: TxRequest) -> TxId {
    let prepared = harness.engine.prepare_tx(request).await.expect("the send is prepared");
    let sent = harness.engine.submit_tx(prepared.id, secret(PASSWORD));
    sent.await.expect("the send is broadcast")
}

#[tokio::test]
async fn a_prepared_transaction_is_signed_broadcast_and_recorded() {
    let (harness, from) = ready().await;
    let quote = harness.engine.quote_fees(request(from)).await.unwrap();
    assert_eq!(quote.fee, Amount::from_base_units(1_000));

    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    assert_eq!(prepared.preview.to, RECIPIENT);
    assert_eq!(test_util::list_pending_txs(&harness.engine).await.unwrap().len(), 1);

    let mut events = harness.engine.subscribe();
    let txid = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap();
    assert_eq!(
        detected_so_far(&mut events).len(),
        1,
        "the recorded transaction is announced once it is durable"
    );
    let state = harness.builder.state(CHAIN);
    assert_eq!(state.broadcast_count(), 1);
    assert_eq!(state.discards(), 0, "a sent transaction keeps its reservation");
    assert!(test_util::list_pending_txs(&harness.engine).await.unwrap().is_empty());

    let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].txid, txid.value());
    assert_eq!(page.rows[0].counterparty.as_deref(), Some(RECIPIENT));
}

#[tokio::test]
async fn a_sent_transaction_is_recorded_with_the_rent_its_review_showed() {
    let (harness, from) = ready().await;
    harness.builder.state(CHAIN).charge_rent(Amount::from_base_units(2_039_280));
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    assert_eq!(prepared.preview.rent, Some(Amount::from_base_units(2_039_280)));
    harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap();

    let page = harness.engine.list_txs(TxQuery::default()).await.unwrap();
    let row = page.rows.first().expect("the sent row");
    assert_eq!(row.fee, Some(Amount::from_base_units(1_000)));
    assert_eq!(row.rent, Some(Amount::from_base_units(2_039_280)));
}

#[tokio::test]
async fn unsupported_payment_fields_are_not_silently_ignored_on_other_chains() {
    let (harness, from) = ready().await;
    for (request, wanted) in [
        (
            TxRequest { destination_tag: Some(0), ..request(from) },
            "Only XRP payments use a destination tag.",
        ),
        (
            TxRequest { comment: Some(String::from("order 123")), ..request(from) },
            "Only TON and Solana payments use a comment.",
        ),
        (
            TxRequest { should_delete_account: true, ..request(from) },
            "Only an XRP account can be deleted.",
        ),
        (TxRequest { nonce: Some(7), ..request(from) }, "Only an EVM send takes a nonce."),
        (
            TxRequest { data: Some(String::from("0xd0e30db0")), ..request(from) },
            "Only an EVM send carries data.",
        ),
    ] {
        for error in [
            harness.engine.prepare_tx(request.clone()).await.unwrap_err(),
            harness.engine.quote_fees(request).await.unwrap_err(),
        ] {
            assert!(matches!(
                error,
                CoreError::InvalidInput { detail } if detail == wanted
            ));
        }
    }
}

#[tokio::test]
async fn a_payment_uri_reaches_the_adapter_as_its_bare_address() {
    let (harness, from) = ready().await;
    let to = format!("bitcoin:{}?amount=0.0001&label=Shop", RECIPIENT.to_uppercase());
    let prepared = harness.engine.prepare_tx(TxRequest { to, ..request(from) }).await.unwrap();
    assert_eq!(prepared.preview.to, RECIPIENT);
}

#[tokio::test]
async fn a_guessed_or_spent_token_is_refused() {
    let (harness, from) = ready().await;
    let guessed = PendingTxId::from_bytes([0u8; PendingTxId::LEN]);
    let refused = harness.engine.submit_tx(guessed, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::UnknownPendingTx(_))), "{refused:?}");

    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap();
    let again = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(again, Err(CoreError::UnknownPendingTx(_))), "{again:?}");
    assert_eq!(harness.builder.state(CHAIN).broadcast_count(), 1);
}

#[tokio::test]
async fn two_submits_of_one_authorization_at_once_broadcast_once() {
    let (harness, from) = ready().await;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let submit = || harness.engine.submit_tx(prepared.id, secret(PASSWORD));
    let (first, second) = tokio::join!(submit(), submit());
    let (sent, refused) = if first.is_ok() { (first, second) } else { (second, first) };
    sent.expect("one of them is sent");
    assert!(matches!(refused, Err(CoreError::UnknownPendingTx(_))), "{refused:?}");
    assert_eq!(harness.builder.state(CHAIN).broadcast_count(), 1);
}

#[tokio::test]
async fn a_wrong_password_leaves_the_token_unspent() {
    let (harness, from) = ready().await;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();

    let refused = harness.engine.submit_tx(prepared.id, secret(OTHER_PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::WrongPassword)), "{refused:?}");
    assert_eq!(harness.builder.state(CHAIN).broadcast_count(), 0);
    assert_eq!(test_util::list_pending_txs(&harness.engine).await.unwrap().len(), 1);

    harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap();
}

#[tokio::test]
async fn a_fee_above_the_chains_limit_is_warned_about_and_still_signs() {
    let (harness, from) = ready().await;
    let limit = jelly_chains::chains().spec(CHAIN).high_fee;
    harness.builder.state(CHAIN).charge(limit.checked_add(Amount::from_base_units(1)).unwrap());
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let kinds: Vec<TxWarningKind> =
        prepared.preview.warnings.iter().map(|warning| warning.kind).collect();
    assert_eq!(kinds, [TxWarningKind::HighFee]);
    harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap();
}

#[tokio::test]
async fn locking_clears_every_authorization() {
    let harness = harness().await;
    harness.builder.install(&[CHAIN]);
    let created = harness.seed_wallet("spender").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    let from = add_synced_address(&harness, CHAIN).await.id;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    harness.engine.lock_wallet().await;

    let refused = test_util::list_pending_txs(&harness.engine).await;
    assert!(matches!(refused, Err(CoreError::Locked)), "{refused:?}");

    harness.engine.unlock_wallet(created.wallet.id, secret(PASSWORD), None).await.unwrap();
    assert!(test_util::list_pending_txs(&harness.engine).await.unwrap().is_empty());

    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::UnknownPendingTx(_))), "{refused:?}");
}

#[tokio::test]
async fn discarding_an_authorization_releases_its_reservation() {
    let (harness, from) = ready().await;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    harness.engine.delete_pending_tx(prepared.id).await.unwrap();
    assert!(test_util::list_pending_txs(&harness.engine).await.unwrap().is_empty());
    assert_eq!(harness.builder.state(CHAIN).discards(), 1);

    let refused = harness.engine.delete_pending_tx(prepared.id).await;
    assert!(matches!(refused, Err(CoreError::UnknownPendingTx(_))), "{refused:?}");
}

#[tokio::test]
async fn an_expired_authorization_is_refused_and_released() {
    let (harness, from) = ready().await;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    harness.clock.advance(PAST_EXPIRY);
    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::RebuildRequired)), "{refused:?}");
    let state = harness.builder.state(CHAIN);
    assert_eq!(state.broadcast_count(), 0);
    assert_eq!(state.discards(), 1);
}

#[tokio::test]
async fn bug_a_review_is_built_again_before_its_network_stops_taking_it() {
    for (chain, to, secs) in [
        (ChainId::Solana, "5tzFkiKscXHK5ZXCGbXZxdw7gTjjD1mBwuoFbhUvuAi9", 12),
        (ChainId::Xrp, "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe", 40),
        (ChainId::Ton, "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx", 120),
        (CHAIN, RECIPIENT, 300),
    ] {
        let (harness, from) = ready_on(chain).await;
        for (waited_secs, is_sent) in [(secs - 1, true), (secs, false)] {
            let prepared = harness.engine.prepare_tx(request_on(chain, from, to)).await.unwrap();
            harness.clock.advance(Duration::from_secs(waited_secs));
            let sent = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
            let is_rebuild = matches!(sent, Err(CoreError::RebuildRequired));
            assert_eq!((sent.is_ok(), is_rebuild), (is_sent, !is_sent), "{chain:?}: {sent:?}");
        }
        let state = harness.builder.state(chain);
        assert_eq!((state.broadcast_count(), state.discards()), (1, 1), "{chain:?}");
    }
}

#[tokio::test]
async fn bug_a_review_does_not_outlive_a_computer_that_slept() {
    let (harness, from) = ready().await;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    harness.clock.suspend(PAST_EXPIRY);
    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::RebuildRequired)), "{refused:?}");
    assert_eq!(harness.builder.state(CHAIN).broadcast_count(), 0);
}

#[tokio::test]
async fn an_authorization_that_expires_while_signing_is_never_broadcast() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.sign_slowly(Arc::clone(&harness.clock), PAST_EXPIRY);

    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::RebuildRequired)), "{refused:?}");
    assert_eq!(state.signs.load(Ordering::SeqCst), 1, "it expired during signing, not before");
    assert_eq!(state.broadcast_count(), 0);
    assert_eq!(state.discards(), 1);
}

#[tokio::test]
async fn a_payment_its_adapter_finds_expired_is_released_and_built_again() {
    for step in [Step::Sign, Step::Broadcast] {
        let (harness, from) = ready().await;
        let state = harness.builder.state(CHAIN);
        *state.expires_at.lock() = Some(step);
        let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
        let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
        assert_eq!(refused.unwrap_err().code(), ErrorCode::RebuildRequired, "{step:?}");
        assert_eq!(state.broadcast_count(), 0, "{step:?}");

        *state.expires_at.lock() = None;
        send(&harness, request(from)).await;
        assert_eq!((state.broadcast_count(), state.discards()), (1, 1), "{step:?}");
    }
}

#[tokio::test]
async fn a_refusal_releases_the_reservation() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.refuse(RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand);
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::Chain(ChainError::Rejected(_)))), "{refused:?}");
    assert_eq!(state.discards(), 1);
}

/// An endpoint has read the signed bytes, so building the payment again by itself could pay twice.
#[tokio::test]
async fn a_payment_refused_as_stale_ends_as_refused_and_is_not_built_again() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.refuse(RejectionKind::StaleReference, RetryPolicy::DidNotLand);
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(
        matches!(refused, Err(CoreError::Chain(ChainError::Rejected(ref rejection)))
            if rejection.kind == RejectionKind::StaleReference),
        "{refused:?}"
    );
    assert_eq!((state.broadcast_count(), state.discards()), (1, 1));
    let again = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(again, Err(CoreError::UnknownPendingTx(_))), "{again:?}");
}

#[tokio::test]
async fn an_unresolved_broadcast_is_reported_with_its_txid_and_listed_as_pending() {
    for (chain, recipient) in [(CHAIN, RECIPIENT), (ChainId::Ethereum, EVM_RECIPIENT)] {
        let (harness, from) = ready_on(chain).await;
        let state = harness.builder.state(chain);
        state.leave_unresolved();
        let send = TxRequestBuilder::new(
            from,
            recipient,
            AssetId::Native(chain),
            Amount::from_base_units(10_000),
        )
        .build();
        let prepared = harness.engine.prepare_tx(send).await.unwrap();
        let mut events = harness.engine.subscribe();

        let outcome = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
        assert!(
            matches!(outcome, Err(CoreError::Unresolved { ref txid, .. }) if txid.value() == "signed-0"),
            "{chain}: {outcome:?}"
        );
        assert_eq!(state.discards(), 0, "{chain}: the transaction may have landed");

        let rows = harness.engine.list_txs(TxQuery::default()).await.unwrap().rows;
        assert_eq!(rows.len(), 1, "{chain}");
        assert_eq!(detected_so_far(&mut events).len(), 1, "{chain}");
        for row in rows {
            assert_eq!(row.outcome, TxOutcome::Unknown);
            assert_eq!(row.confirmations, 0);
            assert_eq!(row.counterparty.as_deref(), Some(recipient));
        }
    }
}

#[tokio::test]
async fn a_store_failure_after_a_broadcast_is_not_an_error() {
    let (harness, from) = ready().await;
    harness.builder.state(CHAIN).break_record_after_broadcast(harness.engine.clone(), from);
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let mut events = harness.engine.subscribe();

    harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap();
    assert_eq!(harness.builder.state(CHAIN).broadcast_count(), 1);
    // Any announcement is published before `submit_tx` returns, so an empty drain is
    // enough.
    assert!(detected_so_far(&mut events).is_empty(), "a row that was never written was announced");
}

#[tokio::test]
async fn a_clock_failure_after_a_broadcast_still_reports_the_payment_as_sent() {
    let (harness, from) = ready().await;
    harness.builder.state(CHAIN).break_clock_on_broadcast(Arc::clone(&harness.clock));
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let mut events = harness.engine.subscribe();

    let outcome = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(
        outcome.is_ok(),
        "the network accepted the payment, so submit must answer with its txid, but it \
         answered {outcome:?}"
    );
    assert!(detected_so_far(&mut events).is_empty(), "a row that was never written was announced");
}

#[tokio::test]
async fn a_build_that_previews_another_chain_is_refused() {
    let (harness, from) = ready().await;
    let sent = send(&harness, request(from)).await;

    harness.builder.state(CHAIN).preview_chain(ChainId::Solana);
    let refused = harness.engine.prepare_tx(request(from)).await;
    assert!(matches!(refused, Err(CoreError::Internal { .. })), "{refused:?}");

    let refused = harness.engine.prepare_change(&sent, PendingChange::SpeedUp, &rate("20")).await;
    assert!(matches!(refused, Err(CoreError::Internal { .. })), "{refused:?}");

    assert!(
        test_util::list_pending_txs(&harness.engine).await.unwrap().is_empty(),
        "nothing was authorized"
    );
}

#[tokio::test]
async fn a_send_from_a_chain_with_no_adapter_is_refused() {
    let (harness, from) = ready().await;
    harness.engine.set_chain_enabled(CHAIN, false).await.unwrap();
    let refused = harness.engine.prepare_tx(request(from)).await;
    assert!(matches!(refused, Err(CoreError::NoAdapter { reason: None, .. })), "{refused:?}");
}

#[tokio::test]
async fn a_bump_of_an_unknown_transaction_is_not_found() {
    let (harness, _from) = ready().await;
    let unknown = TxId::new(CHAIN, "deadbeef");
    let refused =
        harness.engine.prepare_change(&unknown, PendingChange::SpeedUp, &rate("20")).await;
    assert!(matches!(refused, Err(CoreError::NotFound { .. })), "{refused:?}");

    let elsewhere = TxId::new(ChainId::Monero, "deadbeef");
    let refused = harness
        .engine
        .quote_change(&elsewhere, PendingChange::SpeedUp, &FeeSelection::NORMAL)
        .await;
    assert!(
        matches!(refused, Err(CoreError::NoAdapter { chain: ChainId::Monero, .. })),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_cancel_is_quoted_planned_and_signed_like_a_bump() {
    let (harness, from) = ready().await;
    let sent = send(&harness, request(from)).await;

    let quote = harness
        .engine
        .quote_change(&sent, PendingChange::Cancel, &FeeSelection::NORMAL)
        .await
        .unwrap();
    assert_eq!(quote.fee, Amount::from_base_units(1_000));
    assert!(
        test_util::list_pending_txs(&harness.engine).await.unwrap().is_empty(),
        "a quote reserves nothing"
    );

    let cancel = harness
        .engine
        .prepare_change(&sent, PendingChange::Cancel, &FeeSelection::NORMAL)
        .await
        .unwrap();
    let canceled = harness.engine.submit_tx(cancel.id, secret(PASSWORD)).await.unwrap();

    let rows = harness.engine.list_txs(TxQuery::default()).await.unwrap().rows;
    let [row] = rows.as_slice() else { panic!("only one of the two can confirm: {rows:?}") };
    assert_eq!(row.txid, canceled.value());
    assert_eq!((row.replaced_txid.as_deref(), row.is_cancel), (Some(sent.value()), true));
    assert_eq!(row.direction, TxDirection::SelfTransfer, "the cancel is a send to itself");
    assert_eq!(row.amount, Amount::ZERO);
    assert_eq!(row.sender_ids, vec![from]);
}

#[tokio::test]
async fn a_cancel_of_an_unknown_transaction_is_not_found() {
    let (harness, _from) = ready().await;
    let unknown = TxId::new(CHAIN, "deadbeef");
    let refused =
        harness.engine.prepare_change(&unknown, PendingChange::Cancel, &FeeSelection::NORMAL).await;
    assert!(matches!(refused, Err(CoreError::NotFound { .. })), "{refused:?}");

    let elsewhere = TxId::new(ChainId::Monero, "deadbeef");
    let refused =
        harness.engine.quote_change(&elsewhere, PendingChange::Cancel, &FeeSelection::NORMAL).await;
    assert!(
        matches!(refused, Err(CoreError::NoAdapter { chain: ChainId::Monero, .. })),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_send_another_transaction_replaced_is_listed_as_replaced_with_no_fee_paid() {
    let (harness, from) = ready().await;
    let sent = send(&harness, request(from)).await;

    let mut events = harness.engine.subscribe();
    let replaced = TxRecord::builder(
        AssetId::Native(CHAIN),
        from,
        sent.clone(),
        TxDirection::Outgoing,
        Amount::ZERO,
    )
    .outcome(TxOutcome::Replaced)
    .fee(Amount::ZERO)
    .build();
    test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(replaced)).await;
    assert_eq!(next_announced(&mut events).await, sent.value());

    for query in [
        TxQuery { txid: Some(sent.value().to_owned()), ..Default::default() },
        TxQuery {
            txid: Some(sent.value().to_owned()),
            address_id: Some(from),
            ..Default::default()
        },
    ] {
        let rows = harness.engine.list_txs(query).await.unwrap().rows;
        let row = rows.first().expect("the send is listed");
        assert_eq!(row.outcome, TxOutcome::Replaced);
        assert_eq!(row.amount, Amount::from_base_units(10_000));
        assert_eq!(row.fee, Some(Amount::ZERO), "the fee the send was previewed at was never paid");
    }
}

#[tokio::test]
async fn a_page_token_this_build_did_not_issue_is_refused() {
    let (harness, _from) = ready().await;
    let query = TxQuery { cursor: Some(String::from("not-a-token")), ..Default::default() };
    let refused = harness.engine.list_txs(query).await;
    assert!(
        matches!(refused, Err(CoreError::InvalidInput { ref detail })
            if detail == "Could not read this history page. Reload the list."),
        "{refused:?}"
    );
}

#[tokio::test]
async fn an_authorization_is_refused_after_its_adapter_is_rebuilt() {
    let (harness, from) = ready().await;
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();

    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::RebuildRequired)), "{refused:?}");
    assert_eq!(harness.builder.state(CHAIN).broadcast_count(), 0);
}

#[tokio::test]
async fn an_endpoint_edit_ends_only_a_review_on_its_own_chain() {
    const OTHER: ChainId = ChainId::Litecoin;
    let harness = harness().await;
    harness.builder.install(&[CHAIN, OTHER]);
    harness.seed_wallet("spender").await;
    test_util::wait_for_pass(&harness.engine, CHAIN, 0).await;
    let from = add_synced_address(&harness, CHAIN).await.id;
    pause();
    for (edited, is_sent) in [(OTHER, true), (CHAIN, false)] {
        let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
        let builds = harness.builder.builds();
        harness.engine.endpoints_changed(&[edited]);
        // The rebuild holds off the send until the new adapters are in place.
        harness.builder.builds_reach(builds + 1).await;
        let sent = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
        let is_rebuild = matches!(sent, Err(CoreError::RebuildRequired));
        assert_eq!((sent.is_ok(), is_rebuild), (is_sent, !is_sent), "{edited:?}: {sent:?}");
    }
}

#[tokio::test]
async fn a_bump_of_a_send_between_own_addresses_signs_with_the_payer() {
    let (harness, from) = ready().await;
    let own = harness.engine.add_address(CHAIN, None, None).await.unwrap();
    run_pass(&harness, CHAIN).await;
    let to_own = TxRequest { to: own.address.clone(), ..request(from) };
    let sent = send(&harness, to_own).await;

    let mut events = harness.engine.subscribe();
    let arrival = TxRecord::builder(
        AssetId::Native(CHAIN),
        own.id,
        sent.clone(),
        TxDirection::Incoming,
        Amount::from_base_units(10_000),
    )
    .seen_at(harness.clock.now_secs().unwrap())
    .build();
    test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(arrival)).await;
    assert_eq!(next_announced(&mut events).await, sent.value());

    let quote = harness
        .engine
        .quote_change(&sent, PendingChange::SpeedUp, &FeeSelection::NORMAL)
        .await
        .unwrap();
    assert_eq!(quote.fee, Amount::from_base_units(2_000));
    let bump =
        harness.engine.prepare_change(&sent, PendingChange::SpeedUp, &rate("20")).await.unwrap();
    assert_eq!(bump.preview.to, format!("replacement-of-{}", sent.value()));
    let replaced = harness.engine.submit_tx(bump.id, secret(PASSWORD)).await.unwrap();
    let query = TxQuery { txid: Some(replaced.value().to_owned()), ..Default::default() };
    let rows = harness.engine.list_txs(query).await.unwrap().rows;
    assert_eq!(
        rows.iter().flat_map(|row| row.sender_ids.clone()).collect::<Vec<_>>(),
        vec![from],
        "the replacement belongs to the address that paid for the original"
    );
}

#[tokio::test]
async fn an_address_has_a_pending_send_until_a_block_takes_it() {
    let (harness, from) = ready().await;
    let idle = add_synced_address(&harness, CHAIN).await.id;
    let has_pending = async |ids: &[i64]| harness.engine.has_pending_sends(ids).await.unwrap();
    assert!(!has_pending(&[from, idle]).await);
    let sent = send(&harness, request(from)).await;
    assert!(has_pending(&[idle, from]).await);
    assert!(!has_pending(&[idle]).await);

    let amount = Amount::from_base_units(10_000);
    let mined =
        TxRecord::builder(AssetId::Native(CHAIN), from, sent, TxDirection::Outgoing, amount)
            .confirmed_at(100, Some(1_700_000_000), 100)
            .build();
    test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(mined)).await;
    test_util::settled(&harness.engine).await;
    assert!(!has_pending(&[idle, from]).await);
}

#[tokio::test]
async fn bug_a_payment_that_reached_no_node_releases_its_reservation() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.lose_every_endpoint();
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();

    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert!(
        matches!(refused, Err(CoreError::Chain(ChainError::EndpointsDown { .. }))),
        "{refused:?}"
    );
    assert_eq!(
        state.discards(),
        1,
        "nothing was sent, so the coins must be free for the next try, but the adapter still \
         holds them"
    );
}

#[tokio::test]
async fn bug_a_late_sent_record_keeps_the_fee_and_time_the_chain_reported() {
    const ETHEREUM: ChainId = ChainId::Ethereum;
    const MINED_AT_UNIX_SECS: i64 = 1_800_000_000;
    let (harness, from) = ready_on(ETHEREUM).await;
    let state = harness.builder.state(ETHEREUM);
    state.leave_unresolved();
    let paid = Amount::from_base_units(700);
    let mined = TxRecord::builder(
        AssetId::Native(ETHEREUM),
        from,
        TxId::new(ETHEREUM, "signed-0"),
        TxDirection::Outgoing,
        Amount::from_base_units(10_000),
    )
    .fee(paid)
    .counterparty(EVM_RECIPIENT)
    .confirmed_at(100, Some(MINED_AT_UNIX_SECS), 100)
    .build();
    state.record_during_broadcast(harness.engine.clone(), mined);

    let send = TxRequestBuilder::new(
        from,
        EVM_RECIPIENT,
        AssetId::Native(ETHEREUM),
        Amount::from_base_units(10_000),
    )
    .build();
    let prepared = harness.engine.prepare_tx(send).await.unwrap();
    harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await.unwrap_err();

    let rows = harness.engine.list_txs(TxQuery::default()).await.unwrap().rows;
    let row = rows.first().expect("the payment is listed");
    assert_eq!(
        (row.height, row.fee, row.timestamp_unix_secs),
        (Some(100), Some(paid), Some(MINED_AT_UNIX_SECS)),
        "a mined row shows what the chain charged and the block's time, not the review's estimate \
         and the time of the send"
    );
}

#[tokio::test]
async fn bug_locking_does_not_wait_for_a_fee_quote_in_flight() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let engine = harness.engine.clone();
    let _quoting = tokio::spawn(async move { engine.quote_fees(request(from)).await });
    state.read_started.notified().await;

    pause();
    let locked = timeout(Duration::from_secs(5), harness.engine.lock_wallet()).await;
    assert!(
        locked.is_ok(),
        "a quote reserves nothing, so the wallet must lock at once, but it is still {:?}",
        harness.engine.lock_state_now()
    );
}

#[tokio::test]
async fn neither_a_quote_nor_a_lock_waits_for_what_is_read_ahead() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_read_ahead.store(true, Ordering::SeqCst);
    let quoted = timeout(Duration::from_secs(10), harness.engine.quote_fees(request(from))).await;
    quoted.expect("the quote is there first").unwrap();
    state.read_ahead_started.notified().await;

    pause();
    let locked = timeout(Duration::from_secs(5), harness.engine.lock_wallet()).await;
    assert!(locked.is_ok(), "the wallet is still {:?}", harness.engine.lock_state_now());
}

#[tokio::test]
async fn what_is_read_ahead_ends_when_a_rebuild_replaces_its_adapter() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_read_ahead.store(true, Ordering::SeqCst);
    harness.engine.quote_fees(request(from)).await.unwrap();
    state.read_ahead_started.notified().await;

    let replaced = harness.builder.weak(CHAIN);
    test_util::rebuild_adapters(&harness.engine).await.unwrap();
    let ended = timeout(Duration::from_secs(10), async {
        while replaced.upgrade().is_some() {
            sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(ended.await.is_ok(), "the old route or endpoint is still in use");
}

#[tokio::test]
async fn a_quote_that_outlasts_its_adapter_reads_nothing_ahead() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let engine = harness.engine.clone();
    let quoting = tokio::spawn(async move { engine.quote_fees(request(from)).await });
    state.read_started.notified().await;
    test_util::rebuild_adapters(&harness.engine).await.unwrap();

    pause();
    advance(Duration::from_secs(3600)).await;
    quoting.await.unwrap().unwrap();
    yield_now().await;
    assert_eq!(state.read_aheads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn only_a_request_with_a_quote_is_read_ahead() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_fail_quote.store(true, Ordering::SeqCst);
    harness.engine.quote_fees(request(from)).await.unwrap_err();
    yield_now().await;
    assert_eq!(state.read_aheads.load(Ordering::SeqCst), 0);

    state.should_fail_quote.store(false, Ordering::SeqCst);
    harness.engine.quote_fees(request(from)).await.unwrap();
    state.read_ahead_started.notified().await;
    assert_eq!(state.read_aheads.load(Ordering::SeqCst), 1);
}

/// The fake's build waits for the pass that is running, as on TON, XRP, and Zcash.
#[tokio::test]
async fn bug_neither_a_running_pass_nor_a_hanging_quote_holds_up_a_send() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_sync.store(true, Ordering::SeqCst);
    let handed = state.watch_set_count();
    harness.engine.sync_now(None).await.unwrap();
    state.watch_sets_reach(handed + 1).await;
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let engine = harness.engine.clone();
    let _quoting = tokio::spawn(async move { engine.quote_fees(request(from)).await });
    state.read_started.notified().await;

    timeout(Duration::from_secs(10), send(&harness, request(from))).await.expect("it goes out");
    assert_eq!(test_util::last_sync_failure(&harness.engine, CHAIN), None);
}

#[tokio::test]
async fn bug_a_new_review_releases_the_one_a_crashed_page_abandoned() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    let abandoned = harness.engine.prepare_tx(request(from)).await.unwrap();
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    assert_eq!(state.discards(), 1, "the second build has to find the first one's nonce free");

    let refused = harness.engine.submit_tx(abandoned.id, secret(PASSWORD)).await;
    assert!(matches!(refused, Err(CoreError::UnknownPendingTx(_))), "{refused:?}");
    let sent = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    let sent = sent.unwrap();

    harness.engine.prepare_tx(request(from)).await.unwrap();
    let bump =
        harness.engine.prepare_change(&sent, PendingChange::SpeedUp, &rate("20")).await.unwrap();
    let cancel = harness
        .engine
        .prepare_change(&sent, PendingChange::Cancel, &FeeSelection::NORMAL)
        .await
        .unwrap();
    assert_eq!(state.discards(), 3);
    let held = test_util::list_pending_txs(&harness.engine).await.unwrap();
    assert_eq!(held.iter().map(|held| held.id).collect::<Vec<_>>(), [cancel.id]);
    let refused = harness.engine.delete_pending_tx(bump.id).await;
    assert!(matches!(refused, Err(CoreError::UnknownPendingTx(_))), "{refused:?}");
}

#[tokio::test]
async fn a_payment_link_fills_what_the_form_leaves_out_and_never_contradicts_it() {
    const TON: ChainId = ChainId::Ton;
    let (harness, from) = ready_on(TON).await;
    let to = "ton://transfer/UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx?text=4711";
    let amount = Amount::from_base_units(10_000);
    let linked = TxRequestBuilder::new(from, to, AssetId::Native(TON), amount).build();
    let preview = harness.engine.prepare_tx(linked.clone()).await.unwrap().preview;
    assert_eq!(preview.comment.as_deref(), Some("4711"));
    let tether = AssetId::Token(TokenId::UsdtJetton.into());
    let to_jetton = format!("{to}&jetton={}", TokenId::UsdtJetton.contract());
    let paid = TxRequest { asset: tether, to: to_jetton.clone(), ..linked.clone() };
    harness.engine.prepare_tx(paid).await.unwrap();
    let contradicted = TxRequest { comment: Some("other".to_owned()), ..linked.clone() };
    let other_asset = TxRequest { to: to_jetton, ..linked.clone() };
    let expired = TxRequest { to: format!("{to}&exp=946684800"), ..linked };
    for refused in [contradicted, other_asset, expired] {
        let refused = harness.engine.prepare_tx(refused).await;
        assert!(matches!(refused, Err(CoreError::InvalidInput { .. })), "{refused:?}");
    }
}

#[tokio::test]
async fn history_names_who_was_paid_and_hides_the_links_of_strangers() {
    const TON: ChainId = ChainId::Ton;
    const FRIEND: &str = "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx";
    let (harness, own) = ready_on(TON).await;
    harness.engine.add_contact(TON, FRIEND, None, "Friend", None).await.unwrap();
    let sink = test_util::event_sink(&harness.engine);
    for (txid, from, text) in [
        ("greeting", FRIEND, "See t.me/friend"),
        ("order", "a stranger", "order 7."),
        ("spam", "a stranger", "Claim at ton-bonus.org?id=1"),
    ] {
        let amount = Amount::from_base_units(1);
        let txid = TxId::new(TON, txid);
        let record =
            TxRecord::builder(AssetId::Native(TON), own, txid, TxDirection::Incoming, amount)
                .counterparty(from)
                .reference(text)
                .build();
        sink.emit(WalletEvent::TxDetected(record)).await;
    }
    test_util::settled(&harness.engine).await;
    let mut rows = harness.engine.list_txs(TxQuery::default()).await.unwrap().rows;
    rows.sort_by(|one, other| one.txid.cmp(&other.txid));
    let shown: Vec<_> = rows
        .iter()
        .map(|row| {
            let name = row.party.as_ref().and_then(|party| party.name.as_deref());
            (name, row.reference.as_deref())
        })
        .collect();
    assert_eq!(
        shown,
        [(Some("Friend"), Some("See t.me/friend")), (None, Some("order 7.")), (None, None)]
    );
}

async fn ready_on_both(first: ChainId, second: ChainId) -> (Harness, i64, i64) {
    let harness = harness().await;
    harness.builder.install(&[first, second]);
    harness.seed_wallet("spender").await;
    let mut from = [0; 2];
    for (chain, from) in [first, second].into_iter().zip(&mut from) {
        test_util::wait_for_pass(&harness.engine, chain, 0).await;
        *from = add_synced_address(&harness, chain).await.id;
    }
    (harness, from[0], from[1])
}

fn request_on(chain: ChainId, from: i64, to: &str) -> TxRequest {
    let amount = Amount::from_base_units(10_000);
    TxRequestBuilder::new(from, to, AssetId::Native(chain), amount).build()
}

#[tokio::test]
async fn bug_a_quote_that_hangs_holds_up_nothing_else() {
    const HANGING: ChainId = ChainId::Zcash;
    let (harness, slow, from) = ready_on_both(HANGING, CHAIN).await;
    let state = harness.builder.state(HANGING);
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let hanging = {
        let engine = harness.engine.clone();
        let to = "t1b9xfAk3kZp5Qk3rinDPq7zzLkJGHTChDS";
        tokio::spawn(async move { engine.quote_fees(request_on(HANGING, slow, to)).await })
    };
    state.read_started.notified().await;

    let others = async {
        harness.engine.quote_fees(request(from)).await.unwrap();
        send(&harness, request(from)).await;
        test_util::rebuild_adapters(&harness.engine).await.unwrap();
    };
    timeout(Duration::from_secs(30), others).await.expect("nothing waits for the quote");
    assert!(!hanging.is_finished());
}

#[tokio::test]
async fn no_pass_starts_while_a_send_is_out() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_broadcast.store(true, Ordering::SeqCst);
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let submitting = {
        let engine = harness.engine.clone();
        tokio::spawn(async move { engine.submit_tx(prepared.id, secret(PASSWORD)).await })
    };
    state.read_started.notified().await;

    let handed = state.watch_set_count();
    harness.engine.sync_now(Some(CHAIN)).await.unwrap();
    pause();
    sleep(Duration::from_secs(60)).await;
    assert_eq!(state.watch_set_count(), handed);
    submitting.abort();
    state.watch_sets_reach(handed + 1).await;
}

#[tokio::test]
async fn a_payment_that_repeats_a_pending_one_is_warned_about() {
    const ETHEREUM: ChainId = ChainId::Ethereum;
    let (harness, from) = ready_on(ETHEREUM).await;
    let is_warned = async |to: &str, amount: u128| {
        let amount = SendAmount::Exact { value: Amount::from_base_units(amount) };
        let request = TxRequest { amount, ..request_on(ETHEREUM, from, to) };
        let prepared = harness.engine.prepare_tx(request).await.unwrap();
        let mut warnings = prepared.preview.warnings.iter();
        warnings.any(|warning| warning.kind == TxWarningKind::RepeatedPayment)
    };
    assert!(!is_warned(EVM_RECIPIENT, 10_000).await);
    let sent = send(&harness, request_on(ETHEREUM, from, EVM_RECIPIENT)).await;

    assert!(is_warned(EVM_RECIPIENT, 10_000).await);
    assert!(!is_warned(EVM_RECIPIENT, 10_001).await);
    assert!(!is_warned("0x9d8A62f656a8d1615C1294fd71e9CFb3E4855A4F", 10_000).await);
    let bump =
        harness.engine.prepare_change(&sent, PendingChange::SpeedUp, &rate("20")).await.unwrap();
    assert!(bump.preview.warnings.is_empty(), "a replacement repeats what it replaces");

    let mined = TxRecord::builder(
        AssetId::Native(ETHEREUM),
        from,
        sent,
        TxDirection::Outgoing,
        Amount::from_base_units(10_000),
    )
    .confirmed_at(100, Some(1_800_000_000), 100)
    .build();
    test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(mined)).await;
    test_util::settled(&harness.engine).await;
    assert!(!is_warned(EVM_RECIPIENT, 10_000).await, "that payment has landed");
}

#[tokio::test]
async fn a_tag_inside_the_address_is_the_one_of_the_payment_and_tells_its_payee() {
    const ACCOUNT: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";
    let (harness, from) = ready_on(ChainId::Xrp).await;
    let tagged = request_on(ChainId::Xrp, from, &format!("xrpl:{ACCOUNT}?dt=123"));
    let contradicted = TxRequest { destination_tag: Some(124), ..tagged.clone() };
    let refused = harness.engine.prepare_tx(contradicted).await;
    assert!(matches!(refused, Err(CoreError::InvalidInput { .. })), "{refused:?}");
    let sent = send(&harness, tagged.clone()).await;
    let query = TxQuery { txid: Some(sent.value().to_owned()), ..TxQuery::default() };
    let row = harness.engine.list_txs(query).await.unwrap().rows.remove(0);
    assert_eq!(row.counterparty.as_deref(), Some(ACCOUNT));
    assert_eq!(row.reference.as_deref(), Some("123"));

    let is_repeat = async |destination_tag| {
        let request = TxRequest { to: ACCOUNT.to_owned(), destination_tag, ..tagged.clone() };
        let prepared = harness.engine.prepare_tx(request).await.unwrap();
        let mut warnings = prepared.preview.warnings.iter();
        warnings.any(|warning| warning.kind == TxWarningKind::RepeatedPayment)
    };
    assert!(is_repeat(Some(123)).await);
    assert!(!is_repeat(Some(124)).await, "another tag names another payee");
    assert!(!is_repeat(None).await);
}

#[tokio::test]
async fn bug_a_lock_shows_at_once_while_a_broadcast_hangs() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_hang_broadcast.store(true, Ordering::SeqCst);
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();
    let submitting = {
        let engine = harness.engine.clone();
        tokio::spawn(async move { engine.submit_tx(prepared.id, secret(PASSWORD)).await })
    };
    state.read_started.notified().await;

    pause();
    let locking = harness.engine.lock_wallet();
    timeout(Duration::from_secs(5), locking).await.expect_err("the broadcast has to end first");
    assert!(!harness.engine.lock_state_now().is_unlocked(), "the wallet is still on screen");
    submitting.abort();
}

#[tokio::test]
async fn a_send_that_cannot_be_stored_is_refused_as_a_storage_failure() {
    let (harness, from) = ready().await;
    let state = harness.builder.state(CHAIN);
    state.should_reserve.store(true, Ordering::SeqCst);
    // The store reads the clock before it writes.
    state.break_clock_on_broadcast(Arc::clone(&harness.clock));
    let prepared = harness.engine.prepare_tx(request(from)).await.unwrap();

    let refused = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    assert_eq!(refused.unwrap_err().code(), ErrorCode::Storage);
    assert_eq!(state.broadcast_count(), 0);
    assert_eq!(state.discards(), 1);
}

/// The all-abandon phrase's first two Zcash addresses, and the first as a TEX address, encoded by a
/// script that also reproduces ZIP 320's pair.
const ZCASH_FIRST_TEX: &str = "tex1j4jdnlkjg7vxk9dz747skwcr9m4js3mvsg2wra";
const ZCASH_FIRST: &str = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
/// ZIP 320's pair.
const STRANGERS_TEX: &str = "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte";
const STRANGERS: &str = "t1VmmGiyjVNeCjxDZzg7vZmd99WyzVby9yC";

/// The two ids of the phrase's first two addresses.
async fn zcash_wallet() -> (Harness, [i64; 2]) {
    const ZCASH: ChainId = ChainId::Zcash;
    let harness = harness().await;
    harness.builder.install(&[ZCASH]);
    harness.restore(TEST_PHRASE, PassphraseInput::None).await.expect("the wallet imports");
    test_util::wait_for_pass(&harness.engine, ZCASH, 0).await;
    let first = add_synced_address(&harness, ZCASH).await;
    assert_eq!(first.address, ZCASH_FIRST, "the phrase's first address");
    let second = add_synced_address(&harness, ZCASH).await;
    (harness, [first.id, second.id])
}

async fn zcash_row(harness: &Harness, txid: &str) -> (TxDirection, Option<String>) {
    let query = TxQuery { txid: Some(txid.to_owned()), ..TxQuery::default() };
    let row = harness.engine.list_txs(query).await.expect("the row is listed").rows.remove(0);
    (row.direction, row.counterparty)
}

#[tokio::test]
async fn bug_a_payment_to_another_spelling_of_an_own_address_reads_as_a_self_transfer() {
    let (harness, [first, second]) = zcash_wallet().await;
    for (from, counterparty) in [(first, None), (second, Some(ZCASH_FIRST.to_owned()))] {
        let sent = send(&harness, request_on(ChainId::Zcash, from, ZCASH_FIRST_TEX)).await;
        let own = (TxDirection::SelfTransfer, counterparty);
        assert_eq!(zcash_row(&harness, sent.value()).await, own, "sent from {from}");
    }
    let sent = send(&harness, request_on(ChainId::Zcash, second, STRANGERS_TEX)).await;
    let theirs = (TxDirection::Outgoing, Some(STRANGERS.to_owned()));
    assert_eq!(zcash_row(&harness, sent.value()).await, theirs);
}

#[tokio::test]
async fn bug_a_pass_that_names_an_own_address_in_another_spelling_reports_a_self_transfer() {
    let (harness, [_, second]) = zcash_wallet().await;
    let sink = test_util::event_sink(&harness.engine);
    let txid = TxId::new(ChainId::Zcash, "aa".repeat(32));
    let record = TxRecord::builder(
        AssetId::Native(ChainId::Zcash),
        second,
        txid.clone(),
        TxDirection::Outgoing,
        Amount::from_base_units(5),
    )
    .counterparty(ZCASH_FIRST_TEX)
    .seen_at(1_700_000_000)
    .build();
    sink.emit(WalletEvent::TxDetected(record)).await;
    test_util::settled(&harness.engine).await;
    let own = (TxDirection::SelfTransfer, Some(ZCASH_FIRST.to_owned()));
    assert_eq!(zcash_row(&harness, txid.value()).await, own);
}
