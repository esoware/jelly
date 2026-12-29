//! What the wallet keeps of its own payments, and what the user can do about one nobody lists.

use std::sync::Arc;

use jelly_core::{
    ChainAdapter as _, ChainError, CursorScope, CursorStore as _, FeeSelection, ReservationSlot,
    SignedTx, TxDirection, TxOutcome, UnseenTx, UnsignedTx,
};
use jelly_electrum::{Method, test_util::Answer};
use jelly_utxo::test_util::{BLOCK_UNIX_SECONDS, MINED_AT, TIP, claimed, units};

use crate::common::{
    BITCOIN, CHAINS, Harness, Ledger, MINED_LATER, Setup, Wallet, decode, kind_of, payload, quoted,
    synced,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;

async fn build(harness: &Harness, wallet: &Wallet) -> UnsignedTx {
    let request = harness.request(wallet.theirs.address(), PAYMENT_SAT, "5");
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
        let signed = sign(&harness, &wallet, &build(&harness, &wallet).await);
        send_unclearly(&harness, &signed).await;

        let harness = restarted(&harness, &wallet).await;
        for has_synced in [false, true] {
            if has_synced {
                harness.sync().await.unwrap();
            }
            let next = build(&harness, &wallet).await;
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
    let unsigned = build(&harness, &wallet).await;
    let signed = sign(&harness, &wallet, &unsigned);
    let refusal = Answer::Error { code: 1, message: "min relay fee not met, 1 < 141".to_owned() };
    harness.chain.server.always(Method::Broadcast, refusal);
    let sent = harness.adapter.broadcast(&signed).await;
    assert!(matches!(sent, Err(ChainError::Rejected(_))), "{sent:?}");
    assert!(!is_kept(&harness).await);
    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    assert_eq!(claimed(&harness.adapter), []);
    assert_eq!(build(&harness, &wallet).await.preview.warnings, []);
}

/// Nobody lists the payment, so the cancel builds on the wallet's own copy of it.
#[tokio::test]
async fn a_canceled_payment_ends_and_cannot_be_sent_again() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let first = build(&harness, &wallet).await;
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
