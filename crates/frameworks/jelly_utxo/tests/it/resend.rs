//! A payment that no server shows, and the ways out of it.

use std::time::Duration;

use bitcoin::Transaction;
use bitcoin::consensus::encode::serialize_hex;
use jelly_core::{
    ChainAdapter as _, ChainError, FeeSelection, RejectionKind, Resender, SignedTx, TxDirection,
    TxId, TxOutcome, UnseenTx,
};
use jelly_electrum::{Method, test_util::Answer};
use jelly_utxo::{
    UtxoParams,
    test_util::{BLOCK_UNIX_SECONDS, TIP, claimed, units},
};

use crate::common::{
    BITCOIN, CHANGE_VOUT, DOGECOIN, Harness, LITECOIN, MINED_LATER, Setup, TABLES, Wallet, decode,
    is_kept, kind_of, quoted, synced,
};
use crate::sends::{build, has_warned_of, listing, restarted, sign};

const TEN_MINUTES: Duration = Duration::from_mins(10);
const A_SECOND: Duration = Duration::from_secs(1);
const JUST_UNDER: Duration = Duration::from_secs(599);

/// Dogecoin's floors are three orders of magnitude higher.
fn scale_of(params: &UtxoParams) -> u64 {
    if params.chain == DOGECOIN.chain { 2_000 } else { 1 }
}

fn payment_sat(harness: &Harness) -> u64 {
    100_000 * scale_of(&harness.params)
}

async fn wallet_on(params: &UtxoParams) -> (Harness, Wallet) {
    synced(Setup::on(params), kind_of(params), &[500_000 * scale_of(params)]).await
}

async fn signed(harness: &Harness, wallet: &Wallet, amount: u64) -> SignedTx {
    let rate = (2 * scale_of(&harness.params)).to_string();
    let request = harness.request(wallet.theirs.address(), amount, &rate);
    let unsigned = harness.adapter.build_tx(&request).await.expect("the payment builds");
    sign(harness, wallet, &unsigned)
}

/// Leaves it open whether the server has the payment. One that never answered would rest until the
/// harness's frozen clock moves.
fn answer_unclearly(harness: &Harness) {
    refuse(harness, "the server is having a bad day");
}

/// A payment that nobody lists, and that may have gone out.
async fn lost(harness: &Harness, wallet: &Wallet) -> SignedTx {
    let signed = signed(harness, wallet, payment_sat(harness)).await;
    answer_unclearly(harness);
    let sent = harness.adapter.broadcast(&signed).await;
    assert!(matches!(sent, Err(ChainError::Unresolved(_))), "{sent:?}");
    harness.sync().await.expect("a pass that doesn't find it");
    signed
}

fn resender(harness: &Harness) -> &dyn Resender {
    harness.adapter.resender().expect("the family never sends a payment again by itself")
}

/// By transaction, whether each unseen payment can be sent again.
fn unseen(harness: &Harness) -> Vec<(String, bool)> {
    let unseen = resender(harness).unseen().into_iter();
    unseen.map(|UnseenTx { txid, can_resend }| (txid.value().to_owned(), can_resend)).collect()
}

fn is_lost(signed: &SignedTx) -> Vec<(String, bool)> {
    vec![(signed.txid.value().to_owned(), true)]
}

fn refuse(harness: &Harness, message: &str) {
    let answer = Answer::Error { code: 1, message: message.to_owned() };
    harness.chain.server.always(Method::Broadcast, answer);
}

fn mine(harness: &Harness, blocks: u32) {
    harness.chain.tip(TIP + blocks, BLOCK_UNIX_SECONDS);
}

fn txid_of(harness: &Harness, tx: &Transaction) -> TxId {
    TxId::new(harness.params.chain, tx.compute_txid().to_string())
}

#[tokio::test]
async fn a_payment_no_server_lists_is_unseen_after_ten_minutes() {
    for params in TABLES {
        let (harness, wallet) = wallet_on(&params).await;
        let payment = lost(&harness, &wallet).await;
        assert_eq!(unseen(&harness), [], "{}: it was only just sent", params.chain);
        harness.clock.advance(JUST_UNDER);
        harness.sync().await.unwrap();
        assert_eq!(unseen(&harness), [], "{}", params.chain);
        harness.clock.advance(A_SECOND);
        assert_eq!(unseen(&harness), is_lost(&payment), "{}", params.chain);

        listing(&wallet, &decode(payment.raw.as_bytes()), 0).serve(&harness);
        harness.sync().await.unwrap();
        assert_eq!(unseen(&harness), [], "{}: a server lists it", params.chain);
        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();
        assert_eq!(unseen(&harness), [], "{}: the count starts anew", params.chain);
        harness.clock.advance(TEN_MINUTES);
        assert_eq!(unseen(&harness), is_lost(&payment), "{}", params.chain);
    }
}

/// A restart forgets when the payment went missing, but not for how many blocks.
#[tokio::test]
async fn blocks_that_take_ten_minutes_make_a_payment_unseen_too() {
    for (params, blocks) in [(BITCOIN, 1), (LITECOIN, 4), (DOGECOIN, 10)] {
        let (harness, wallet) = wallet_on(&params).await;
        let payment = lost(&harness, &wallet).await;
        let restarted = restarted(&harness, &wallet).await;
        for passed in 0..=blocks {
            mine(&restarted, passed);
            restarted.sync().await.unwrap();
            let expected = if passed < blocks { vec![] } else { is_lost(&payment) };
            assert_eq!(unseen(&restarted), expected, "{}: after {passed}", params.chain);
        }
    }
}

/// The user may have paid another way since.
#[tokio::test]
async fn a_pass_never_sends_a_payment_again() {
    for params in TABLES {
        let (harness, wallet) = wallet_on(&params).await;
        lost(&harness, &wallet).await;
        let restarted = restarted(&harness, &wallet).await;
        for harness in [&harness, &restarted] {
            harness.forget_calls();
            for blocks in 0..8 {
                mine(harness, blocks);
                harness.clock.advance(TEN_MINUTES);
                harness.sync().await.unwrap();
            }
            assert_eq!(harness.calls(Method::Broadcast), 0, "{}", params.chain);
        }
    }
}

#[tokio::test]
async fn a_payment_sent_again_goes_out_as_it_was_signed() {
    for params in TABLES {
        for is_known in [false, true] {
            let (harness, wallet) = wallet_on(&params).await;
            let payment = lost(&harness, &wallet).await;
            let restarted = restarted(&harness, &wallet).await;
            for harness in [&harness, &restarted] {
                if is_known {
                    refuse(harness, "txn-already-in-mempool");
                } else {
                    harness.serve(Method::Broadcast, &quoted(payment.txid.value()));
                }
                harness.forget_calls();
                resender(harness).resend(&payment.txid).await.unwrap();
                let [call] = &harness.chain.server.calls_to(Method::Broadcast)[..] else {
                    panic!("{}: it is offered once", params.chain);
                };
                let raw = serialize_hex(&decode(payment.raw.as_bytes()));
                assert!(call.params.contains(&raw), "{}: {call:?}", params.chain);
            }
        }
    }
}

/// The first attempt may have reached a node that still has it.
#[tokio::test]
async fn a_refused_resend_never_frees_the_payment() {
    for params in TABLES {
        let (harness, wallet) = wallet_on(&params).await;
        let payment = lost(&harness, &wallet).await;
        let held = claimed(&harness.adapter);
        assert_eq!(held.len(), 1);
        let restarted = restarted(&harness, &wallet).await;
        for harness in [&harness, &restarted] {
            for message in ["min relay fee not met, 100 < 141", "bad-txns-inputs-missingorspent"] {
                refuse(harness, message);
                let error = resender(harness).resend(&payment.txid).await.unwrap_err();
                let ChainError::Unresolved(ref source) = error else { panic!("{error}") };
                assert!(matches!(**source, ChainError::Rejected(_)), "{source}");
                harness.sync().await.unwrap();
                assert!(is_kept(harness, 7).await, "{}: {message}", params.chain);
            }
        }
        assert_eq!(claimed(&harness.adapter), held, "{}", params.chain);
        let next = build(&restarted, &wallet, payment_sat(&restarted) / 2).await;
        if params.chain != DOGECOIN.chain {
            assert!(has_warned_of(&next.unwrap(), &payment.txid), "{}", params.chain);
        }
    }
}

/// Such as one of another installation, or of a version that kept none.
#[tokio::test]
async fn a_payment_without_a_copy_is_unseen_but_cannot_be_sent_again() {
    let (harness, wallet) = wallet_on(&BITCOIN).await;
    let outputs =
        [(wallet.theirs.script_pubkey(), 100_000), (wallet.ours.script_pubkey(), 399_000)];
    let elsewhere = wallet.spending(&wallet.payment, 0, &outputs);
    listing(&wallet, &elsewhere, 0).serve(&harness);
    harness.sync().await.unwrap();
    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();
    harness.clock.advance(TEN_MINUTES);
    let txid = txid_of(&harness, &elsewhere);
    assert_eq!(unseen(&harness), [(txid.value().to_owned(), false)]);
    harness.forget_calls();
    let error = resender(&harness).resend(&txid).await.unwrap_err();
    assert!(error.to_string().contains("no copy of transaction"), "{error}");
    assert_eq!(harness.calls(Method::Broadcast), 0);
}

#[tokio::test]
async fn an_incoming_payment_that_vanishes_is_not_the_wallets_to_send() {
    let (harness, wallet) = wallet_on(&BITCOIN).await;
    let stranger = jelly_utxo::test_util::tx_paying(&[(wallet.theirs.script_pubkey(), 90_000)]);
    let incoming =
        jelly_utxo::test_util::tx_spending(&stranger, 0, &[(wallet.ours.script_pubkey(), 80_000)]);
    wallet
        .ledger()
        .known(&stranger)
        .mempool(&incoming)
        .unconfirmed(&incoming, 0, 80_000)
        .serve(&harness);
    harness.sync().await.unwrap();
    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();
    harness.clock.advance(TEN_MINUTES);
    assert_eq!(unseen(&harness), []);
}

/// What the server takes and lists from then on.
async fn send(harness: &Harness, wallet: &Wallet, signed: &SignedTx) -> Transaction {
    harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
    harness.adapter.broadcast(signed).await.expect("the server takes it");
    let tx = decode(signed.raw.as_bytes());
    listing(wallet, &tx, 0).serve(harness);
    tx
}

/// Nobody ever had the payment, so the server takes the cancel as any other transaction. It still
/// spends the same coins and outbids it, since some other server may have it.
#[tokio::test]
async fn a_payment_no_server_ever_saw_can_be_canceled_and_sped_up() {
    for params in [BITCOIN, DOGECOIN] {
        for is_restarted in [false, true] {
            for is_cancel in [false, true] {
                let context =
                    format!("{}, restarted: {is_restarted}, cancel: {is_cancel}", params.chain);
                let (harness, wallet) = wallet_on(&params).await;
                let payment = lost(&harness, &wallet).await;
                let harness =
                    if is_restarted { restarted(&harness, &wallet).await } else { harness };
                harness.sync().await.unwrap();
                harness.clock.advance(TEN_MINUTES);
                assert_eq!(unseen(&harness), is_lost(&payment), "{context}");
                harness.forget_calls();
                let fee = FeeSelection::NORMAL;
                let unsigned = if is_cancel {
                    let cancel = harness.adapter.tx_cancel().unwrap();
                    cancel.build_cancel(&payment.txid, &fee).await.unwrap()
                } else {
                    let bump = harness.adapter.fee_bump().unwrap();
                    bump.build_bump(&payment.txid, &fee).await.unwrap()
                };
                assert_eq!(harness.calls(Method::GetTransaction), 0, "{context}: its own copy");
                let original = decode(payment.raw.as_bytes());
                let signed = sign(&harness, &wallet, &unsigned);
                let sent = send(&harness, &wallet, &signed).await;
                assert_eq!(sent.input[0].previous_output, original.input[0].previous_output);
                let spent =
                    wallet.total() - sent.output.iter().map(|it| it.value.to_sat()).sum::<u64>();
                let first = wallet.total()
                    - original.output.iter().map(|it| it.value.to_sat()).sum::<u64>();
                assert!(spent > first, "{context}: {spent} after {first}");

                harness.drain();
                harness.sync().await.unwrap();
                let records = harness.events.detected();
                let ended = records.iter().rfind(|record| record.txid == payment.txid).unwrap();
                assert_eq!(ended.outcome, TxOutcome::Replaced, "{context}");
                let taken = records.iter().rfind(|record| record.txid == signed.txid).unwrap();
                let direction =
                    if is_cancel { TxDirection::SelfTransfer } else { TxDirection::Outgoing };
                assert_eq!(taken.direction, direction, "{context}");
                harness.clock.advance(TEN_MINUTES);
                assert_eq!(unseen(&harness), [], "{context}");
                let error = resender(&harness).resend(&payment.txid).await.unwrap_err();
                assert!(matches!(error, ChainError::InvalidInput { .. }), "{context}: {error}");
            }
        }
    }
}

/// Sending it again could undo a cancel that no server answered for either.
#[tokio::test]
async fn a_payment_the_wallet_sent_another_in_place_of_cannot_be_sent_again() {
    let (harness, wallet) = wallet_on(&BITCOIN).await;
    let payment = lost(&harness, &wallet).await;
    let cancel = harness.adapter.tx_cancel().unwrap();
    let unsigned = cancel.build_cancel(&payment.txid, &FeeSelection::NORMAL).await.unwrap();
    let canceled = sign(&harness, &wallet, &unsigned);
    harness.clock.advance(TEN_MINUTES);
    assert_eq!(unseen(&harness), is_lost(&payment), "the cancel isn't sent yet");
    answer_unclearly(&harness);
    harness.adapter.broadcast(&canceled).await.unwrap_err();
    harness.sync().await.unwrap();
    harness.clock.advance(TEN_MINUTES);

    let restarted = restarted(&harness, &wallet).await;
    mine(&restarted, 1);
    restarted.sync().await.unwrap();
    for harness in [&harness, &restarted] {
        let mut unseen = unseen(harness);
        unseen.sort_by_key(|(_, can_resend)| *can_resend);
        let expected = [(&payment, false), (&canceled, true)];
        assert_eq!(unseen, expected.map(|(it, can)| (it.txid.value().to_owned(), can)));
        let error = resender(harness).resend(&payment.txid).await.unwrap_err();
        let expected = format!("sent transaction {} in place of", canceled.txid.value());
        assert!(error.to_string().contains(&expected), "{error}");
        harness.serve(Method::Broadcast, &quoted(canceled.txid.value()));
        resender(harness).resend(&canceled.txid).await.unwrap();
    }
}

/// No server takes a payment before the one whose change it spends.
#[tokio::test]
async fn a_payment_that_builds_on_an_unseen_one_waits_for_it() {
    for params in [BITCOIN, LITECOIN] {
        let (harness, wallet) = wallet_on(&params).await;
        let parent = signed(&harness, &wallet, payment_sat(&harness)).await;
        let sent = send(&harness, &wallet, &parent).await;
        harness.sync().await.unwrap();
        let child = signed(&harness, &wallet, payment_sat(&harness)).await;
        let built_on = decode(child.raw.as_bytes()).input[0].previous_output;
        assert_eq!((built_on.txid, built_on.vout), (sent.compute_txid(), CHANGE_VOUT));
        harness.serve(Method::Broadcast, &quoted(child.txid.value()));
        harness.adapter.broadcast(&child).await.unwrap();

        // The servers dropped both.
        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();
        harness.clock.advance(TEN_MINUTES);
        assert_eq!(unseen(&harness).len(), 2, "{}", params.chain);
        let expected = format!("No server has shown transaction {}", parent.txid.value());
        let bump = harness.adapter.fee_bump().unwrap();
        let fee = FeeSelection::NORMAL;
        for error in [
            resender(&harness).resend(&child.txid).await.unwrap_err(),
            bump.quote_bump(&child.txid, &fee).await.unwrap_err(),
            bump.build_bump(&child.txid, &fee).await.unwrap_err(),
        ] {
            assert!(error.to_string().starts_with(&expected), "{}: {error}", params.chain);
        }
        // A child that would pay for it builds on it too.
        let own = bump.quote_bump(&parent.txid, &fee).await;
        assert_eq!(own.is_ok(), params.chain == BITCOIN.chain, "{}: {own:?}", params.chain);

        harness.serve(Method::Broadcast, &quoted(parent.txid.value()));
        resender(&harness).resend(&parent.txid).await.unwrap();
        listing(&wallet, &sent, 0).serve(&harness);
        harness.sync().await.unwrap();
        assert_eq!(unseen(&harness), is_lost(&child), "{}", params.chain);
        harness.serve(Method::Broadcast, &quoted(child.txid.value()));
        resender(&harness).resend(&child.txid).await.unwrap();
    }
}

/// Canceling the first of them ends both, since the second can't confirm without it.
#[tokio::test]
async fn a_cancel_of_an_unseen_payment_ends_what_builds_on_it() {
    let (harness, wallet) = wallet_on(&BITCOIN).await;
    let parent = signed(&harness, &wallet, 100_000).await;
    send(&harness, &wallet, &parent).await;
    harness.sync().await.unwrap();
    let child = signed(&harness, &wallet, 100_000).await;
    harness.serve(Method::Broadcast, &quoted(child.txid.value()));
    harness.adapter.broadcast(&child).await.unwrap();
    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();

    let restarted = restarted(&harness, &wallet).await;
    mine(&restarted, 2);
    restarted.sync().await.unwrap();
    assert_eq!(unseen(&restarted).len(), 2);
    let cancel = restarted.adapter.tx_cancel().unwrap();
    let unsigned = cancel.build_cancel(&parent.txid, &FeeSelection::NORMAL).await.unwrap();
    let canceled = sign(&restarted, &wallet, &unsigned);
    restarted.serve(Method::Broadcast, &quoted(canceled.txid.value()));
    restarted.adapter.broadcast(&canceled).await.unwrap();
    let tx = decode(canceled.raw.as_bytes());
    listing(&wallet, &tx, MINED_LATER).serve(&restarted);
    mine(&restarted, 2);
    restarted.drain();
    restarted.sync().await.unwrap();
    let records = restarted.events.detected();
    for ended in [&parent, &child] {
        let record = records.iter().rfind(|record| record.txid == ended.txid).unwrap();
        assert_eq!(record.outcome, TxOutcome::Replaced);
    }
    let request = restarted.request(wallet.theirs.address(), 450_000, "2");
    let next = restarted.adapter.build_tx(&request).await.unwrap();
    assert_eq!(next.preview.amount, units(450_000), "everything is back");
}

#[tokio::test]
async fn a_confirmed_or_unknown_payment_is_not_sent_again() {
    let (harness, wallet) = wallet_on(&BITCOIN).await;
    let payment = signed(&harness, &wallet, 100_000).await;
    let tx = send(&harness, &wallet, &payment).await;
    listing(&wallet, &tx, TIP).serve(&harness);
    harness.sync().await.unwrap();
    harness.forget_calls();
    for (txid, expected) in [
        (payment.txid.clone(), "already confirmed"),
        (TxId::new(BITCOIN.chain, "ab".repeat(32)), "no copy"),
        (TxId::new(BITCOIN.chain, "nonsense"), "64-digit"),
    ] {
        let error = resender(&harness).resend(&txid).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert_eq!(harness.calls(Method::Broadcast), 0);
}

/// Every node refuses it from the first one on, and the reason says what to do.
#[tokio::test]
async fn a_resend_says_why_it_was_refused() {
    let (harness, wallet) = wallet_on(&BITCOIN).await;
    let payment = lost(&harness, &wallet).await;
    refuse(&harness, "mempool min fee not met");
    let error = resender(&harness).resend(&payment.txid).await.unwrap_err();
    let ChainError::Unresolved(source) = error else { panic!("{error}") };
    let ChainError::Rejected(rejection) = *source else { panic!("{source}") };
    assert_eq!(rejection.kind, RejectionKind::BelowRelayFee);
}
