//! What the wallet keeps of its own payments.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bitcoin::{OutPoint, Transaction};
use jelly_core::{
    AssetId, BalanceUpdate, ChainAdapter as _, ChainError, FeeSelection, HeldReason, ScriptKind,
    SignedTx, TxDirection, TxId, TxOutcome, TxSource, UnsignedTx, test_util::balance_updates,
};
use jelly_electrum::{Method, test_util::Answer};
use jelly_utxo::test_util::{MINED_AT, TIP, claimed, tx_paying, tx_spending, units};
use tokio::join;
use tokio::task::yield_now;
use tokio::time::timeout;

use crate::common::{
    AUCTIONED, BITCOIN, CHAINS, CHANGE_VOUT, Harness, Ledger, MINED_LATER, Setup, Wallet, decode,
    is_kept, kind_of, payload, quoted, synced,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;
const LATER_SAT: u64 = 50_000;

pub(crate) async fn build(
    harness: &Harness,
    wallet: &Wallet,
    amount: u64,
) -> Result<UnsignedTx, ChainError> {
    harness.adapter.build_tx(&harness.request(wallet.theirs.address(), amount, "2")).await
}

pub(crate) fn sign(harness: &Harness, wallet: &Wallet, unsigned: &UnsignedTx) -> SignedTx {
    harness.adapter.sign_tx(unsigned, &[wallet.ours.material()]).expect("ours signs")
}

/// Sends a payment that the server takes, and returns it.
pub(crate) async fn send(harness: &Harness, wallet: &Wallet, amount: u64) -> SignedTx {
    let unsigned = build(harness, wallet, amount).await.expect("the payment builds");
    let signed = sign(harness, wallet, &unsigned);
    harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
    harness.adapter.broadcast(&signed).await.expect("the server takes it");
    signed
}

pub(crate) async fn restarted(harness: &Harness, wallet: &Wallet) -> Harness {
    let next = Harness::over(Setup::on(&harness.params), Arc::clone(&harness.cursors));
    wallet.ledger().serve(&next);
    next.watch(&[wallet.address()]).await.expect("the address is watchable");
    next
}

pub(crate) fn has_warned_of(unsigned: &UnsignedTx, txid: &TxId) -> bool {
    unsigned.preview.warnings.iter().any(|warning| warning.message.contains(txid.value()))
}

/// What a server lists that has `tx` beside the wallet's own payment, at `height` or in the mempool.
pub(crate) fn listing(wallet: &Wallet, tx: &Transaction, height: u32) -> Ledger {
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
                let unsigned = build(&harness, &wallet, PAYMENT_SAT).await.unwrap();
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
                let next = build(&restarted, &wallet, LATER_SAT).await.unwrap();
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

/// The app can close before the engine records what it sent.
#[tokio::test]
async fn a_payment_no_server_lists_is_reported_until_one_does() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let signed = send(&harness, &wallet, PAYMENT_SAT).await;
        let tx = decode(signed.raw.as_bytes());

        let restarted = restarted(&harness, &wallet).await;
        for _ in 0..2 {
            restarted.sync().await.unwrap();
            let records = restarted.events.detected();
            let [record] =
                records.iter().filter(|it| it.txid == signed.txid).collect::<Vec<_>>()[..]
            else {
                panic!("{}: {records:?}", params.chain);
            };
            assert_eq!((record.address_id, record.source), (7, TxSource::Broadcast));
            assert_eq!(
                (record.direction, record.outcome),
                (TxDirection::Outgoing, TxOutcome::Unknown)
            );
            assert_eq!(record.amount.base_units(), u128::from(PAYMENT_SAT));
            let kept = tx.output.iter().map(|txout| txout.value.to_sat()).sum::<u64>();
            assert_eq!(record.fee.unwrap().base_units(), u128::from(FUNDING_SAT - kept));
            assert_eq!(record.counterparty.as_deref(), Some(wallet.theirs.address()));
        }

        listing(&wallet, &tx, 0).serve(&restarted);
        restarted.sync().await.unwrap();
        let records = restarted.events.detected();
        let sources: Vec<TxSource> =
            records.iter().filter(|it| it.txid == signed.txid).map(|it| it.source).collect();
        assert_eq!(sources, [TxSource::Whole], "{}", params.chain);
    }
}

#[tokio::test]
async fn a_payment_that_cannot_be_stored_never_reaches_a_server() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let unsigned = build(&harness, &wallet, PAYMENT_SAT).await.unwrap();
        let signed = sign(&harness, &wallet, &unsigned);
        harness.cursors.reservation_refusal().store(true, Ordering::SeqCst);
        let error = harness.adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(error, ChainError::Storage { .. }), "{}: {error}", params.chain);
        assert_eq!(harness.calls(Method::Broadcast), 0, "{}", params.chain);
    }
}

#[tokio::test]
async fn a_refused_payment_is_not_kept_and_gives_its_coin_back() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let unsigned = build(&harness, &wallet, PAYMENT_SAT).await.unwrap();
        let signed = sign(&harness, &wallet, &unsigned);
        let message = "min relay fee not met, 100 < 141".to_owned();
        harness.chain.server.always(Method::Broadcast, Answer::Error { code: 1, message });
        let error = harness.adapter.broadcast(&signed).await.unwrap_err();
        assert!(matches!(error, ChainError::Rejected(_)), "{}: {error}", params.chain);
        assert!(!is_kept(&harness, 7).await, "{}", params.chain);
        harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();

        harness.sync().await.unwrap();
        assert!(harness.records().iter().all(|record| record.txid != signed.txid));
        let next = build(&harness, &wallet, LATER_SAT).await.unwrap();
        assert!(!has_warned_of(&next, &signed.txid), "{}", params.chain);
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
            assert_eq!(is_kept(&harness, 7).await, is_expected, "{}: at {height}", params.chain);
        }
    }
}

#[tokio::test]
async fn a_payment_another_one_took_the_coin_of_is_reported_replaced_and_no_longer_kept() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let signed = send(&harness, &wallet, PAYMENT_SAT).await;
        let restarted = restarted(&harness, &wallet).await;
        // Another wallet with the same key sent it.
        let rival = wallet.spending(
            &wallet.payment,
            0,
            &[(wallet.theirs.script_pubkey(), FUNDING_SAT - 90_000)],
        );
        listing(&wallet, &rival, MINED_LATER).serve(&restarted);
        restarted.sync().await.unwrap();
        let records = restarted.events.detected();
        let ended = records.iter().rfind(|record| record.txid == signed.txid).unwrap();
        assert_eq!(ended.outcome, TxOutcome::Replaced, "{}", params.chain);
        assert!(!is_kept(&restarted, 7).await, "{}", params.chain);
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
        assert!(
            claimed(&harness.adapter).contains(&other),
            "{}: the payment just made may spend {other}, but the next one could take it",
            params.chain
        );
        let restarted = restarted(&harness, &wallet).await;
        restarted.sync().await.unwrap();
        let next = build(&restarted, &wallet, 700_000).await.unwrap();
        let txid = TxId::new(params.chain, child.compute_txid().to_string());
        assert!(has_warned_of(&next, &txid), "{:?}", next.preview.warnings);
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
    let unsigned = build(&harness, &wallet, 700_000).await.unwrap();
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
    assert!(claimed(&harness.adapter).contains(&other), "the next payment could take {other}");
}

#[tokio::test]
async fn a_pass_beside_a_broadcast_that_is_refused_never_remembers_the_payment() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let unsigned = build(&harness, &wallet, PAYMENT_SAT).await.unwrap();
    let signed = sign(&harness, &wallet, &unsigned);
    // The pass makes the next request.
    let message = "min relay fee not met, 100 < 141".to_owned();
    harness.chain.server.always(Method::Broadcast, Answer::DeferredError { code: 1, message });
    harness.forget_calls();
    let (sent, passed) = join!(harness.adapter.broadcast(&signed), async {
        called(&harness, Method::Broadcast).await;
        harness.sync().await
    });
    let error = sent.unwrap_err();
    assert!(matches!(error, ChainError::Rejected(_)), "{error}");
    passed.unwrap();
    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    let next = build(&harness, &wallet, LATER_SAT).await.unwrap();
    assert!(!has_warned_of(&next, &signed.txid), "nobody has it: {:?}", next.preview.warnings);
}

/// Whatever became of the parent, the money isn't locked up for good.
#[tokio::test]
async fn the_coins_of_a_payment_no_server_lists_for_six_blocks_can_be_spent_with_a_warning() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
    let stranger = harness.key(ScriptKind::P2wpkh, 9);
    let elsewhere = tx_paying(&[(stranger.script_pubkey(), 900_000)]);
    let parent = tx_spending(&elsewhere, 0, &[(wallet.ours.script_pubkey(), 200_000)]);
    let with_parent = wallet.ledger().known(&elsewhere).confirmed(&parent, MINED_LATER).unspent(
        &parent,
        0,
        200_000,
        MINED_LATER,
    );
    with_parent.serve(&harness);
    harness.sync().await.unwrap();
    let signed = send(&harness, &wallet, 600_000).await;

    for blocks in 0..=6 {
        wallet.ledger().serve(&harness);
        harness.chain.tip(TIP + blocks, jelly_utxo::test_util::BLOCK_UNIX_SECONDS);
        harness.sync().await.unwrap();
        let next = build(&harness, &wallet, LATER_SAT).await;
        if blocks < 6 {
            assert!(next.is_err(), "after {blocks} blocks: {next:?}");
        } else {
            assert!(has_warned_of(&next.unwrap(), &signed.txid));
        }
    }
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
        tokio::time::sleep(Duration::from_millis(10)).await;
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
                "No server has transaction {} any more, and Jelly has no copy of it, so it cannot \
                 be sped up or canceled.",
                txid.value()
            )
        );
        harness.servers().for_each(|server| wallet.ledger().serve_on(server));
        harness.sync().await.unwrap();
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
