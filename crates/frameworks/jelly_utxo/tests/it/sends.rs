//! What the wallet keeps of its own payments, and what the user can do about one nobody lists.

use std::sync::Arc;
use std::time::Duration;

use bitcoin::consensus::encode::serialize_hex;
use bitcoin::{OutPoint, Transaction};
use jelly_core::{
    AssetId, BalanceUpdate, ChainAdapter as _, ChainError, CursorScope, CursorStore as _,
    FeeSelection, HeldReason, ReservationSlot, ScriptKind, SignedTx, TxDirection, TxId, TxOutcome,
    UnseenTx, UnsignedTx, test_util::balance_updates,
};
use jelly_electrum::{Method, test_util::Answer};
use jelly_utxo::test_util::{
    BLOCK_UNIX_SECONDS, MINED_AT, TIP, claimed, tx_paying, tx_spending, units,
};
use tokio::join;
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};

use crate::common::{
    AUCTIONED, BITCOIN, CHAINS, CHANGE_VOUT, Harness, Ledger, MINED_LATER, Setup, Wallet, decode,
    kind_of, payload, quoted, synced,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;
const LATER_SAT: u64 = 50_000;

async fn build(harness: &Harness, wallet: &Wallet, amount: u64) -> UnsignedTx {
    let request = harness.request(wallet.theirs.address(), amount, "5");
    harness.adapter.build_tx(&request).await.expect("the payment builds")
}

fn sign(harness: &Harness, wallet: &Wallet, unsigned: &UnsignedTx) -> SignedTx {
    harness.adapter.sign_tx(unsigned, &[wallet.ours.material()]).expect("ours signs")
}

/// Leaves it open whether the server has the payment.
async fn send_unclearly(harness: &Harness, signed: &SignedTx) {
    let answer = Answer::Error { code: 1, message: "the server is having a bad day".to_owned() };
    harness.chain.server.always(Method::Broadcast, answer);
    let sent = harness.adapter.broadcast(signed).await;
    assert!(matches!(sent, Err(ChainError::Unresolved(_))), "{sent:?}");
}

async fn restarted(harness: &Harness, wallet: &Wallet) -> Harness {
    let next = Harness::over(Setup::on(&harness.params), Arc::clone(&harness.cursors));
    wallet.ledger().serve(&next);
    next.watch(&[wallet.address()]).await.expect("the address is watchable");
    next
}

fn unseen(harness: &Harness) -> Vec<UnseenTx> {
    harness.adapter.resender().expect("no pass sends a payment again by itself").unseen()
}

async fn is_kept(harness: &Harness) -> bool {
    let scope = CursorScope::Address(7);
    let stored = harness.cursors.load_reservation(scope, ReservationSlot::UtxoSends).await;
    stored.expect("the store reads").is_some_and(|payload| !payload.is_empty())
}

#[tokio::test]
async fn bug_a_payment_no_server_lists_is_followed_through_a_restart_and_can_be_sent_again() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let signed = sign(&harness, &wallet, &build(&harness, &wallet, PAYMENT_SAT).await);
        send_unclearly(&harness, &signed).await;

        let harness = restarted(&harness, &wallet).await;
        for has_synced in [false, true] {
            if has_synced {
                harness.sync().await.unwrap();
            }
            let next = build(&harness, &wallet, PAYMENT_SAT).await;
            let warnings = &next.preview.warnings;
            assert!(
                warnings.iter().any(|warning| warning.message.contains(signed.txid.value())),
                "{}: it spends the coin of a payment that may go through: {warnings:?}",
                params.chain
            );
            harness.adapter.pending_tracker().unwrap().discard(&next).await.unwrap();
        }
        let records = harness.events.detected();
        let [record] = records.as_slice() else { panic!("{records:?}") };
        assert_eq!((&record.txid, record.outcome), (&signed.txid, TxOutcome::Unknown));
        assert_eq!(record.amount, units(PAYMENT_SAT));
        assert_eq!(record.counterparty.as_deref(), Some(wallet.theirs.address()));

        assert_eq!(unseen(&harness), [], "{}: it was only just sent", params.chain);
        let tip = TIP + 600 / params.block_interval_seconds;
        harness.chain.tip(tip, BLOCK_UNIX_SECONDS);
        harness.sync().await.unwrap();
        let lost = UnseenTx { txid: signed.txid.clone(), can_resend: true };
        assert_eq!(unseen(&harness), [lost], "{}", params.chain);
        assert_eq!(harness.calls(Method::Broadcast), 0, "the user may have paid another way");

        harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
        harness.adapter.resender().unwrap().resend(&signed.txid).await.unwrap();
        let tx = decode(signed.raw.as_bytes());
        let ledger = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
        ledger.confirmed(&tx, MINED_LATER).serve(&harness);
        harness.chain.tip(tip, BLOCK_UNIX_SECONDS);
        assert!(is_kept(&harness).await);
        harness.sync().await.unwrap();
        assert_eq!(unseen(&harness), []);
        assert!(!is_kept(&harness).await, "{}: no reorganization reaches it", params.chain);
    }
}

#[tokio::test]
async fn a_refused_payment_is_not_kept_and_gives_its_coin_back() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let unsigned = build(&harness, &wallet, PAYMENT_SAT).await;
    let signed = sign(&harness, &wallet, &unsigned);
    let refusal = Answer::Error { code: 1, message: "min relay fee not met, 1 < 141".to_owned() };
    harness.chain.server.always(Method::Broadcast, refusal);
    let sent = harness.adapter.broadcast(&signed).await;
    assert!(matches!(sent, Err(ChainError::Rejected(_))), "{sent:?}");
    assert!(!is_kept(&harness).await);
    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    assert_eq!(claimed(&harness.adapter), []);
    assert_eq!(build(&harness, &wallet, PAYMENT_SAT).await.preview.warnings, []);
}

/// Only one of the two can confirm, and the review says so.
#[tokio::test]
async fn bug_a_payment_that_may_never_have_left_does_not_lock_its_coin() {
    for params in CHAINS {
        for coins in [&[FUNDING_SAT][..], &[FUNDING_SAT, FUNDING_SAT]] {
            let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), coins).await;
            let first = build(&harness, &wallet, PAYMENT_SAT).await;
            let signed = sign(&harness, &wallet, &first);
            send_unclearly(&harness, &signed).await;
            for has_synced in [false, true] {
                if has_synced {
                    harness.sync().await.unwrap();
                }
                let next = build(&harness, &wallet, LATER_SAT).await;
                let spent = |tx: &UnsignedTx| payload(tx).tx.input[0].previous_output;
                let is_same_coin = spent(&next) == spent(&first);
                assert_eq!(is_same_coin, coins.len() == 1, "{}", params.chain);
                let has_warned = has_warned_of(&next, &signed.txid);
                assert_eq!(has_warned, is_same_coin, "{:?}", next.preview.warnings);
                harness.adapter.pending_tracker().unwrap().discard(&next).await.unwrap();
            }
        }
    }
}

/// Nobody lists the payment, so the cancel builds on the wallet's own copy of it.
#[tokio::test]
async fn a_canceled_payment_ends_and_cannot_be_sent_again() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let first = build(&harness, &wallet, PAYMENT_SAT).await;
    let signed = sign(&harness, &wallet, &first);
    send_unclearly(&harness, &signed).await;
    harness.sync().await.unwrap();
    harness.forget_calls();

    let cancel = harness.adapter.tx_cancel().expect("bitcoin replaces");
    let quote = cancel.quote_cancel(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    let unsigned = cancel.build_cancel(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    assert_eq!(harness.calls(Method::GetTransaction), 0);
    let spent = |tx: &UnsignedTx| payload(tx).tx.input[0].previous_output;
    assert_eq!(spent(&unsigned), spent(&first));
    let [returned] = &payload(&unsigned).tx.output[..] else { panic!("it pays one address") };
    assert_eq!(returned.script_pubkey, wallet.ours.script_pubkey());
    let preview = &unsigned.preview;
    assert_eq!((quote.fee, preview.to.as_str()), (preview.fee, wallet.ours.address()));
    assert_eq!(preview.amount.checked_add(preview.fee), Some(units(FUNDING_SAT)));
    let added = preview.fee.base_units() - first.preview.fee.base_units();
    assert!(added >= 11, "a node wants 0.1 sat/vB more than the first paid in all, not {added}");
    assert!(unsigned.replaces.as_ref().is_some_and(|replaced| replaced.is_canceled));
    assert!(preview.warnings[0].message.starts_with("This cancels "), "{:?}", preview.warnings);

    let canceled = sign(&harness, &wallet, &unsigned);
    send_unclearly(&harness, &canceled).await;
    let refused = harness.adapter.resender().unwrap().resend(&signed.txid).await.unwrap_err();
    assert!(refused.to_string().contains("cannot send transaction"), "{refused}");

    let tx = decode(canceled.raw.as_bytes());
    let returned = tx.output[0].value.to_sat();
    let ledger = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    ledger.mempool(&tx).unconfirmed(&tx, 0, returned).serve(&harness);
    harness.drain();
    harness.sync().await.unwrap();
    let records = harness.records();
    let outcome = |sent: &SignedTx| {
        let record = records.iter().rfind(|record| record.txid == sent.txid).unwrap();
        (record.direction, record.outcome)
    };
    assert_eq!(outcome(&signed), (TxDirection::Outgoing, TxOutcome::Replaced));
    assert_eq!(outcome(&canceled), (TxDirection::SelfTransfer, TxOutcome::Success));
}

/// Sends a payment that the server takes, and returns it.
async fn send(harness: &Harness, wallet: &Wallet, amount: u64) -> SignedTx {
    let unsigned = build(harness, wallet, amount).await;
    let signed = sign(harness, wallet, &unsigned);
    harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
    harness.adapter.broadcast(&signed).await.expect("the server takes it");
    signed
}

fn has_warned_of(unsigned: &UnsignedTx, txid: &TxId) -> bool {
    unsigned.preview.warnings.iter().any(|warning| warning.message.contains(txid.value()))
}

/// What a server lists that has `tx` beside the wallet's own payment, at `height` or in the mempool.
fn listing(wallet: &Wallet, tx: &Transaction, height: u32) -> Ledger {
    let ours = wallet.ours.script_pubkey();
    let known = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    let known = if height == 0 { known.mempool(tx) } else { known.confirmed(tx, height) };
    let kept = (0..).zip(&tx.output).filter(|(_, txout)| txout.script_pubkey == ours);
    kept.fold(known, |ledger, (vout, txout)| ledger.unspent(tx, vout, txout.value.to_sat(), height))
}

#[tokio::test(start_paused = true)]
async fn bug_a_payment_sent_before_a_restart_is_still_known_after_it() {
    for params in CHAINS {
        for is_answered in [true, false] {
            let (harness, wallet) =
                synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
            let signed = if is_answered {
                send(&harness, &wallet, PAYMENT_SAT).await
            } else {
                let unsigned = build(&harness, &wallet, PAYMENT_SAT).await;
                let signed = sign(&harness, &wallet, &unsigned);
                harness.chain.server.always(Method::Broadcast, Answer::Silence);
                let error = harness.adapter.broadcast(&signed).await.unwrap_err();
                assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
                signed
            };

            let restarted = restarted(&harness, &wallet).await;
            for has_synced in [false, true] {
                if has_synced {
                    restarted.sync().await.unwrap();
                }
                let next = build(&restarted, &wallet, LATER_SAT).await;
                assert!(
                    has_warned_of(&next, &signed.txid),
                    "{}: it spends the coin of a payment that may go through, but says only {:?}",
                    params.chain,
                    next.preview.warnings
                );
                let tracker = restarted.adapter.pending_tracker().unwrap();
                tracker.discard(&next).await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn a_payment_is_kept_until_no_reorganization_reaches_it() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let tx = decode(send(&harness, &wallet, PAYMENT_SAT).await.raw.as_bytes());
        for (height, is_expected) in [(0, true), (TIP - 4, true), (TIP - 5, false)] {
            listing(&wallet, &tx, height).serve(&harness);
            harness.sync().await.unwrap();
            assert_eq!(is_kept(&harness).await, is_expected, "{}: at {height}", params.chain);
        }
    }
}

/// A server that lacks the parent of a payment doesn't list the coin it took from that either.
#[tokio::test]
async fn bug_a_server_without_a_payments_parent_never_frees_its_other_coins() {
    for params in CHAINS {
        let values = [FUNDING_SAT, FUNDING_SAT];
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &values).await;
        let parent = decode(send(&harness, &wallet, PAYMENT_SAT).await.raw.as_bytes());
        let taken = parent.input[0].previous_output;
        let other = OutPoint { vout: 1 - taken.vout, ..taken };
        let change = parent.output[CHANGE_VOUT as usize].value.to_sat();
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&parent)
            .unconfirmed(&parent, CHANGE_VOUT, change)
            .unspent(&wallet.payment, other.vout, FUNDING_SAT, MINED_AT)
            .serve(&harness);
        harness.sync().await.unwrap();
        let child = decode(send(&harness, &wallet, 700_000).await.raw.as_bytes());
        assert_eq!(child.input.len(), 2, "it needs both coins");

        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();
        let restarted = restarted(&harness, &wallet).await;
        restarted.sync().await.unwrap();
        for harness in [&harness, &restarted] {
            let next = build(harness, &wallet, 700_000).await;
            let txid = TxId::new(params.chain, child.compute_txid().to_string());
            assert!(has_warned_of(&next, &txid), "{:?}", next.preview.warnings);
        }
    }
}

async fn called(harness: &Harness, method: Method) {
    while !harness.chain.server.has_been_called(method) {
        yield_now().await;
    }
}

#[tokio::test]
async fn a_payment_sent_during_a_pass_keeps_its_coins_whatever_the_pass_read() {
    let values = [FUNDING_SAT, FUNDING_SAT];
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &values).await;
    let parent = decode(send(&harness, &wallet, PAYMENT_SAT).await.raw.as_bytes());
    let taken = parent.input[0].previous_output;
    let other = OutPoint { vout: 1 - taken.vout, ..taken };
    listing(&wallet, &parent, 0)
        .unspent(&wallet.payment, other.vout, FUNDING_SAT, MINED_AT)
        .serve(&harness);
    harness.sync().await.unwrap();
    let unsigned = build(&harness, &wallet, 700_000).await;
    let child = sign(&harness, &wallet, &unsigned);

    wallet.ledger().serve(&harness);
    let txid = wallet.payment.compute_txid();
    let history = format!(r#"[{{"tx_hash":"{txid}","height":{MINED_AT}}}]"#);
    // The broadcast is the next request.
    harness.chain.server.always(Method::GetHistory, Answer::Deferred(history));
    harness.serve(Method::Broadcast, &quoted(child.txid.value()));
    harness.forget_calls();
    let (passed, sent) = join!(harness.sync(), async {
        called(&harness, Method::GetHistory).await;
        harness.adapter.broadcast(&child).await
    });
    passed.unwrap();
    sent.unwrap();
    let next = build(&harness, &wallet, 700_000).await;
    assert!(has_warned_of(&next, &child.txid), "it takes {other}: {:?}", next.preview.warnings);
}

#[tokio::test]
async fn a_speed_up_builds_on_the_wallets_own_copy() {
    for params in AUCTIONED {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let signed = send(&harness, &wallet, PAYMENT_SAT).await;
        let restarted = restarted(&harness, &wallet).await;
        restarted.sync().await.unwrap();
        restarted.forget_calls();
        let bump = restarted.adapter.fee_bump().unwrap();
        let fee = FeeSelection::Rate { rate: "9".to_owned() };
        let faster = bump.build_bump(&signed.txid, &fee).await.unwrap();
        assert_eq!(restarted.calls(Method::GetTransaction), 0, "{}", params.chain);
        let original = decode(signed.raw.as_bytes());
        let spent = payload(&faster).tx.input[0].previous_output;
        if params.chain == BITCOIN.chain {
            assert_eq!(spent, original.input[0].previous_output, "it replaces the payment");
        } else {
            assert_eq!(spent.txid, original.compute_txid(), "it spends the change");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_speed_up_never_waits_for_a_running_pass() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let signed = send(&harness, &wallet, PAYMENT_SAT).await;
    listing(&wallet, &decode(signed.raw.as_bytes()), 0).serve(&harness);
    harness.sync().await.unwrap();
    harness.chain.server.always(Method::GetHistory, Answer::Silence);
    let bump = harness.adapter.fee_bump().unwrap();
    let fee = FeeSelection::Rate { rate: "9".to_owned() };
    let build = async {
        sleep(Duration::from_millis(10)).await;
        timeout(Duration::from_secs(5), bump.build_bump(&signed.txid, &fee)).await
    };
    tokio::select! {
        built = build => built.expect("it doesn't wait for the pass").unwrap(),
        passed = harness.sync() => panic!("the pass ended first: {passed:?}"),
    };
}

/// The harness's clock is frozen, so a server that failed would never leave its cooldown.
#[tokio::test]
async fn bug_a_speed_up_of_a_payment_no_server_has_never_blames_the_servers() {
    for params in AUCTIONED {
        let setup = Setup { other_servers: 1, ..Setup::on(&params) };
        let (harness, wallet) = synced(setup, kind_of(&params), &[FUNDING_SAT]).await;
        for server in harness.servers() {
            let message = "No such mempool or blockchain transaction.".to_owned();
            server.server.always(Method::GetTransaction, Answer::Error { code: 2, message });
        }
        let txid = TxId::new(params.chain, "ab".repeat(32));
        let bump = harness.adapter.fee_bump().unwrap();
        let error = bump.quote_bump(&txid, &FeeSelection::NORMAL).await.unwrap_err();
        let ChainError::InvalidInput { ref detail, .. } = error else { panic!("{error:?}") };
        assert_eq!(
            *detail,
            format!(
                "The servers no longer have transaction {}, and Jelly has no copy of it, so it \
                 cannot be sped up or canceled.",
                txid.value()
            )
        );
        harness.servers().for_each(|server| wallet.ledger().serve_on(server));
        harness.sync().await.unwrap();
    }
}

#[tokio::test]
async fn the_coins_of_a_payment_no_server_lists_yet_show_as_held() {
    for params in CHAINS {
        let values = [FUNDING_SAT, 40_000];
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &values).await;
        let signed = send(&harness, &wallet, PAYMENT_SAT).await;
        harness.drain();
        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();
        let asset = AssetId::Native(params.chain);
        let whole = BalanceUpdate::new(7, asset, units(FUNDING_SAT + 40_000))
            .holding(HeldReason::Sending, units(FUNDING_SAT));
        assert_eq!(balance_updates(&harness.drain()), [whole], "{}", params.chain);

        let tx = decode(signed.raw.as_bytes());
        listing(&wallet, &tx, 0).unspent(&wallet.payment, 1, 40_000, MINED_AT).serve(&harness);
        harness.sync().await.unwrap();
        let change = tx.output[CHANGE_VOUT as usize].value.to_sat();
        let left = BalanceUpdate::new(7, asset, units(change + 40_000));
        assert_eq!(balance_updates(&harness.drain()), [left], "{}", params.chain);
    }
}

#[tokio::test]
async fn a_payment_sent_again_goes_out_as_it_was_signed() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let signed = sign(&harness, &wallet, &build(&harness, &wallet, PAYMENT_SAT).await);
        send_unclearly(&harness, &signed).await;
        let restarted = restarted(&harness, &wallet).await;
        for harness in [&harness, &restarted] {
            harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
            harness.forget_calls();
            harness.adapter.resender().unwrap().resend(&signed.txid).await.unwrap();
            let [call] = &harness.chain.server.calls_to(Method::Broadcast)[..] else {
                panic!("{}: it is offered once", params.chain);
            };
            let raw = serialize_hex(&decode(signed.raw.as_bytes()));
            assert!(call.params.contains(&raw), "{}: {call:?}", params.chain);
        }
    }
}

/// Such as one of another installation, or of a version that kept none.
#[tokio::test]
async fn a_payment_without_a_copy_is_unseen_but_cannot_be_sent_again() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let outputs =
        [(wallet.theirs.script_pubkey(), 100_000), (wallet.ours.script_pubkey(), 399_000)];
    let elsewhere = wallet.spending(&wallet.payment, 0, &outputs);
    listing(&wallet, &elsewhere, 0).serve(&harness);
    harness.sync().await.unwrap();
    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();
    harness.chain.tip(TIP + 1, BLOCK_UNIX_SECONDS);
    harness.sync().await.unwrap();
    let txid = TxId::new(BITCOIN.chain, elsewhere.compute_txid().to_string());
    assert_eq!(unseen(&harness), [UnseenTx { txid: txid.clone(), can_resend: false }]);
    let error = harness.adapter.resender().unwrap().resend(&txid).await.unwrap_err();
    assert!(error.to_string().contains("cannot send transaction"), "{error}");
    assert_eq!(harness.calls(Method::Broadcast), 0);
}

#[tokio::test]
async fn an_incoming_payment_that_vanishes_is_not_the_wallets_to_send() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let stranger = tx_paying(&[(wallet.theirs.script_pubkey(), 90_000)]);
    let incoming = tx_spending(&stranger, 0, &[(wallet.ours.script_pubkey(), 80_000)]);
    listing(&wallet, &incoming, 0).known(&stranger).serve(&harness);
    harness.sync().await.unwrap();
    wallet.ledger().serve(&harness);
    for passed in [0, 1] {
        harness.chain.tip(TIP + passed, BLOCK_UNIX_SECONDS);
        harness.sync().await.unwrap();
        assert_eq!(unseen(&harness), []);
    }
}

/// A taproot signature is another one each time, and the txid stays the same.
#[tokio::test]
async fn a_payment_built_again_goes_out_as_it_was_first_signed() {
    for kind in [ScriptKind::P2tr, ScriptKind::P2wpkh] {
        let (harness, wallet) = synced(Setup::on(&BITCOIN), kind, &[FUNDING_SAT]).await;
        let first = send(&harness, &wallet, PAYMENT_SAT).await;
        let restarted = restarted(&harness, &wallet).await;
        restarted.sync().await.unwrap();
        let again = send(&restarted, &wallet, PAYMENT_SAT).await;
        assert_eq!(again, first, "{kind:?}");
        assert_eq!(restarted.calls(Method::Broadcast), 1, "{kind:?}");
    }
}
