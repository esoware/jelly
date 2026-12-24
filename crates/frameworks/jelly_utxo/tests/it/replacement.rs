use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use bitcoin::hashes::Hash as _;
use bitcoin::transaction::Version;
use bitcoin::{ScriptBuf, Transaction, WScriptHash};
use jelly_core::{
    ChainAdapter as _, ChainError, FeeQuote, FeeRate, FeeSelection, ScriptKind, SignedTx, TxId,
    TxOutcome, TxWarningKind, UnsignedTx,
};
use jelly_electrum::Method;
use jelly_utxo::{
    UtxoParams,
    test_util::{MINED_AT, claim_owner, claimed, tx_paying, tx_spending, tx_spending_each, units},
};

use crate::common::{
    BITCOIN, CHANGE_VOUT, Harness, Ledger, MINED_LATER, ScriptLedger, Setup, Wallet, at, decode,
    drain, kind_of, payload, quoted, quoted_rate, synced, watched,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;
const RATE: &str = "4";
const HIGHER: FeeRate = FeeRate::from_sat_per_kwu(2_000);
const LOWER: FeeRate = FeeRate::from_sat_per_kwu(1_000);

/// Dogecoin replaces too, and `tests/it/dogecoin.rs` covers it at its own scale.
const REPLACEABLE: [UtxoParams; 1] = [BITCOIN];

struct Sent {
    harness: Harness,
    wallet: Wallet,
    unsigned: UnsignedTx,
    signed: SignedTx,
    original: Transaction,
}

/// The estimator answers one base unit per virtual byte, below any replacement
/// floor, so a replacement at the normal level pays exactly the floor.
async fn sent(params: &UtxoParams) -> Sent {
    let (harness, wallet) = synced(Setup::on(params), kind_of(params), &[FUNDING_SAT]).await;
    harness.serve(Method::EstimateFee, "0.00001");
    let unsigned = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, RATE))
        .await
        .expect("the payment builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).expect("ours signs");
    let original = decode(signed.raw.as_bytes());
    Sent { harness, wallet, unsigned, signed, original }
}

impl Sent {
    fn serve_original(&self) {
        self.harness.queue_transactions(from_ref(&self.original));
        self.harness.queue_transactions(from_ref(&self.wallet.payment));
    }

    async fn bump(&self, rate: FeeRate) -> Result<UnsignedTx, ChainError> {
        self.serve_original();
        let bump = self
            .harness
            .adapter
            .fee_bump()
            .ok_or_else(|| ChainError::unsupported(String::new()))?;
        bump.build_bump(&self.signed.txid, &at(rate)).await
    }

    async fn quote(&self, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.serve_original();
        let bump = self
            .harness
            .adapter
            .fee_bump()
            .ok_or_else(|| ChainError::unsupported(String::new()))?;
        bump.quote_bump(&self.signed.txid, fee).await
    }

    fn sign(&self, unsigned: &UnsignedTx) -> SignedTx {
        self.harness
            .adapter
            .sign_tx(unsigned, &[self.wallet.ours.material()])
            .expect("the wallet's own key signs")
    }

    /// What the chain held before the send.
    fn ledger(&self) -> Ledger {
        Ledger::new().known(&self.wallet.funding).confirmed(&self.wallet.payment, MINED_AT)
    }
}

fn change_of(tx: &Transaction) -> u64 {
    tx.output[CHANGE_VOUT as usize].value.to_sat()
}

/// Drains the events.
fn outcomes_of(harness: &Harness, txid: &str) -> Vec<TxOutcome> {
    harness
        .records()
        .into_iter()
        .filter(|record| record.txid.value() == txid)
        .map(|record| record.outcome)
        .collect()
}

#[tokio::test]
async fn a_replacement_keeps_paying_the_same_recipient_and_pays_a_higher_fee() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let replacement = sent.bump(HIGHER).await.unwrap();

        let after = payload(&replacement);
        let replaced = after.replaces.expect("the replacement records its original");
        assert_eq!(replaced.to_string(), sent.signed.txid.value());
        assert_eq!(after.to, sent.wallet.theirs.address(), "the recipient is never guessed at");
        assert_eq!(after.sources, [sent.wallet.ours.address()]);
        assert_eq!(replacement.preview.amount, units(PAYMENT_SAT), "the payment is untouched");

        let before = payload(&sent.unsigned);
        assert!(after.fee > before.fee, "{} is not above {}", after.fee, before.fee);
        assert!(
            replacement
                .preview
                .warnings
                .iter()
                .any(|warning| warning.kind == TxWarningKind::Replacement),
            "{:?}",
            replacement.preview.warnings
        );
    }
}

#[tokio::test]
async fn a_replacement_reuses_the_original_inputs_and_stays_replaceable() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let replacement = sent.bump(HIGHER).await.unwrap();
        let after = payload(&replacement);

        let before: Vec<_> = sent.original.input.iter().map(|txin| txin.previous_output).collect();
        let reused: Vec<_> = after.tx.input.iter().map(|txin| txin.previous_output).collect();
        assert_eq!(reused, before, "BIP-125 rule 2 makes the original's own inputs free to keep");
        for txin in &after.tx.input {
            assert!(txin.sequence.is_rbf(), "a replacement is itself replaceable");
        }

        let recipient = params.script_pubkey(sent.wallet.theirs.address()).unwrap();
        let paid = after
            .tx
            .output
            .iter()
            .find(|txout| txout.script_pubkey == recipient)
            .map(|txout| txout.value.to_sat());
        assert_eq!(paid, Some(PAYMENT_SAT));
        let change_before = change_of(&sent.original);
        let change_after = change_of(&after.tx);
        assert!(change_after < change_before, "{change_after} is not below {change_before}");
    }
}

#[tokio::test]
async fn a_replacement_takes_over_the_claim_its_original_holds() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let held = claimed(&sent.harness.adapter);
        assert_eq!(held.len(), 1);

        let replacement = sent.bump(HIGHER).await.unwrap();
        let after = payload(&replacement);
        assert_eq!(claimed(&sent.harness.adapter), held, "the same coins, one claim");
        assert_eq!(
            claim_owner(&sent.harness.adapter, held[0]),
            Some(after.tx.compute_txid()),
            "the claim belongs to the replacement now"
        );
    }
}

#[tokio::test]
async fn the_lowest_rate_the_network_will_accept_is_above_the_originals_own() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let minimum = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());
        let asked = FeeRate::parse_sat_per_vb(RATE).unwrap();
        assert!(minimum > asked, "{minimum:?} is not above {asked:?}");
    }
}

#[tokio::test]
async fn the_replacement_floor_follows_the_servers_incremental_relay_fee() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let compiled = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());

        let raised = Harness::new(Setup::on(&params));
        raised.serve(Method::EstimateFee, "0.00001");
        raised.serve(
            Method::MempoolInfo,
            r#"{"mempoolminfee":0.00001,"minrelaytxfee":0.00001,"incrementalrelayfee":0.0001}"#,
        );
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&sent.original)
            .serve(&raised);
        raised.watch(&[wallet.address()]).await.unwrap();
        raised.sync().await.unwrap();
        raised.queue_transactions(from_ref(&sent.original));
        raised.queue_transactions(from_ref(&wallet.payment));

        let bump = raised.adapter.fee_bump().expect("the adapter can replace a transaction");
        let higher =
            quoted_rate(&bump.quote_bump(&sent.signed.txid, &FeeSelection::NORMAL).await.unwrap());
        assert!(higher > compiled, "{}: {higher:?} must exceed {compiled:?}", params.chain);
    }
}

#[tokio::test]
async fn a_replacement_at_a_level_pays_the_higher_of_the_estimate_and_the_floor() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let floor = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());

        sent.harness.clock.advance(Duration::from_secs(60));
        sent.harness.serve(Method::EstimateFee, "0.0002");
        let quote = sent.quote(&FeeSelection::NORMAL).await.unwrap();
        let busy = quoted_rate(&quote);
        assert_eq!(busy, FeeRate::from_sat_per_kwu(5_000), "the estimate is above the floor");
        assert!(busy > floor);
        let built = sent.bump(busy).await.unwrap();
        assert_eq!(built.preview.fee, quote.fee, "a quote is priced by the replacement it builds");
    }
}

#[tokio::test]
async fn a_manual_replacement_is_quoted_as_given_and_refused_below_the_floor() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let quote = sent.quote(&at(HIGHER)).await.unwrap();
        assert_eq!(quoted_rate(&quote), HIGHER);
        let error = sent.quote(&at(LOWER)).await.expect_err("below the floor");
        assert!(error.to_string().contains("Choose a higher fee rate"), "{error}");
    }
}

#[tokio::test]
async fn a_quote_nothing_can_fund_says_so_rather_than_blaming_the_rate() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), ScriptKind::P2wpkh, &[420]).await;
    let everything =
        drain(&BITCOIN, wallet.theirs.address(), FeeSelection::Rate { rate: "1".to_owned() });
    let unsigned = harness.adapter.build_tx(&everything).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let original = decode(signed.raw.as_bytes());

    harness.queue_transactions(from_ref(&original));
    harness.queue_transactions(from_ref(&wallet.payment));
    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let error =
        bump.quote_bump(&signed.txid, &FeeSelection::NORMAL).await.expect_err("nothing funds it");
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
}

#[tokio::test]
async fn a_replacement_that_does_not_raise_the_rate_is_refused_in_the_chains_own_unit() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let error = sent.bump(LOWER).await.expect_err("a replacement has to pay more");
        let text = error.to_string();
        assert!(text.contains("Choose a higher fee rate"), "{text}");
        assert!(
            text.contains(&format!("already pays 4 {}.", sent.harness.params.fee_rate_unit)),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_transaction_that_never_signalled_replaceability_is_refused_for_that() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let mut settled = sent.original.clone();
        for txin in &mut settled.input {
            txin.sequence = bitcoin::Sequence::MAX;
        }
        let txid = TxId::new(params.chain, settled.compute_txid().to_string());
        let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");

        sent.harness.queue_transactions(from_ref(&settled));
        sent.harness.queue_transactions(from_ref(&sent.wallet.payment));
        let quoted = bump
            .quote_bump(&txid, &FeeSelection::NORMAL)
            .await
            .expect_err("no replacement can be offered");
        assert!(quoted.to_string().contains("did not enable fee replacement"), "{quoted}");

        sent.harness.queue_transactions(from_ref(&settled));
        sent.harness.queue_transactions(from_ref(&sent.wallet.payment));
        let built = bump
            .build_bump(&txid, &at(HIGHER))
            .await
            .expect_err("nor can one be built at any price");
        assert_eq!(built.to_string(), quoted.to_string());
    }
}

#[tokio::test]
async fn a_server_answering_with_another_transaction_is_refused() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let mut substitute = sent.original.clone();
        substitute.version = Version::ONE;
        assert_ne!(substitute.compute_txid(), sent.original.compute_txid());

        sent.harness.queue_transactions(from_ref(&substitute));
        sent.harness.queue_transactions(from_ref(&sent.wallet.payment));
        let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        let error = bump
            .build_bump(&sent.signed.txid, &at(HIGHER))
            .await
            .expect_err("the answer is not the transaction that was asked for");
        assert!(matches!(error, ChainError::EndpointsDown { .. }), "{error}");
    }
}

#[tokio::test]
async fn a_transaction_that_does_not_spend_from_this_wallet_cannot_be_replaced() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let theirs = sent.harness.key(ScriptKind::P2wpkh, 9);
        let elsewhere = tx_spending(&sent.wallet.funding, 0, &[(theirs.script_pubkey(), 200_000)]);
        sent.harness.queue_transactions(from_ref(&elsewhere));
        sent.harness.queue_transactions(from_ref(&sent.wallet.funding));

        let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        let txid = TxId::new(params.chain, elsewhere.compute_txid().to_string());
        let error =
            bump.build_bump(&txid, &at(HIGHER)).await.expect_err("it is not ours to replace");
        assert!(error.to_string().contains("does not spend from this wallet"), "{error}");
    }
}

#[tokio::test]
async fn a_transaction_the_last_pass_saw_in_a_block_cannot_be_replaced() {
    for params in REPLACEABLE {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let txid = wallet.payment.compute_txid().to_string();
        harness.forget_calls();

        let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        for value in [txid.clone(), txid.to_ascii_uppercase()] {
            let confirmed = TxId::new(params.chain, value);
            let error = bump
                .build_bump(&confirmed, &at(HIGHER))
                .await
                .expect_err("a confirmed send is refused");
            assert!(error.to_string().contains("already confirmed"), "{error}");
            let error = bump
                .quote_bump(&confirmed, &FeeSelection::NORMAL)
                .await
                .expect_err("no replacement quote");
            assert!(error.to_string().contains("already confirmed"), "{error}");
        }
        assert_eq!(
            harness.calls(Method::GetTransaction),
            0,
            "the refusal happens before anything is fetched"
        );
    }
}

#[tokio::test]
async fn a_transaction_id_that_is_not_one_is_refused_before_anything_is_fetched() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        let broken = TxId::new(params.chain, "not a transaction id");
        sent.harness.forget_calls();
        bump.quote_bump(&broken, &FeeSelection::NORMAL).await.unwrap_err();
        bump.build_bump(&broken, &at(HIGHER)).await.unwrap_err();
        assert_eq!(sent.harness.chain.server.calls(), Vec::new(), "{}", params.chain);
    }
}

#[tokio::test]
async fn a_replacement_pays_for_the_descendants_it_evicts() {
    let sent = sent(&BITCOIN).await;
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT]);
    let change = change_of(&sent.original);
    let child_fee = 5_000;
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let child =
        tx_spending(&sent.original, CHANGE_VOUT, &[(stranger.script_pubkey(), change - child_fee)]);

    let restarted = Harness::new(Setup::on(&BITCOIN));
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&sent.original)
        .mempool(&child)
        .serve(&restarted);
    restarted.watch(&[wallet.address()]).await.unwrap();
    restarted.sync().await.unwrap();

    restarted.queue_transactions(from_ref(&sent.original));
    restarted.queue_transactions(from_ref(&wallet.payment));
    let bump = restarted.adapter.fee_bump().expect("the adapter can replace a transaction");
    let replacement = bump.build_bump(&sent.signed.txid, &at(HIGHER)).await.unwrap();
    let original_fee = payload(&sent.unsigned).fee;
    let evicted = original_fee.checked_add(units(child_fee)).unwrap();
    let paid = payload(&replacement).fee;
    assert!(
        paid > evicted,
        "the replacement pays {paid} but evicts transactions that paid {evicted} together"
    );
    assert!(
        replacement
            .preview
            .warnings
            .iter()
            .any(|warning| warning.message.contains("also cancels a later")),
        "{:?}",
        replacement.preview.warnings
    );
}

#[tokio::test]
async fn a_pass_keeps_the_claim_on_a_coin_a_pending_replacement_added() {
    for params in REPLACEABLE {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let everything =
            drain(&params, wallet.theirs.address(), FeeSelection::Rate { rate: "2".to_owned() });
        let unsigned = harness.adapter.build_tx(&everything).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
        let original = decode(signed.raw.as_bytes());

        let stranger = harness.key(ScriptKind::P2wpkh, 9);
        let elsewhere =
            tx_paying(&[(stranger.script_pubkey(), 900_000), (stranger.script_pubkey(), 1)]);
        let extra = tx_spending(&elsewhere, 0, &[(wallet.ours.script_pubkey(), 200_000)]);
        let added = bitcoin::OutPoint { txid: extra.compute_txid(), vout: 0 };
        let ledger = Ledger::new()
            .known(&wallet.funding)
            .known(&elsewhere)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&original)
            .confirmed(&extra, MINED_LATER)
            .unspent(&extra, 0, 200_000, MINED_LATER);

        let restarted = Harness::new(Setup::on(&params));
        ledger.serve(&restarted);
        restarted.watch(&[wallet.address()]).await.unwrap();
        restarted.sync().await.unwrap();

        restarted.queue_transactions(from_ref(&original));
        restarted.queue_transactions(from_ref(&wallet.payment));
        let bump = restarted.adapter.fee_bump().expect("the adapter can replace a transaction");
        let replacement = bump.build_bump(&signed.txid, &at(HIGHER)).await.unwrap();
        let after = payload(&replacement);
        assert!(
            after.tx.input.iter().any(|txin| txin.previous_output == added),
            "{}: the replacement needed the extra coin",
            params.chain
        );
        assert!(claimed(&restarted.adapter).contains(&added));

        restarted.sync().await.unwrap();
        assert!(
            claimed(&restarted.adapter).contains(&added),
            "{}: a pass freed a coin the unbroadcast replacement spends",
            params.chain
        );
    }
}

#[tokio::test]
async fn a_replaced_original_is_reported_replaced_once_its_replacement_is_mined() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let change = change_of(&sent.original);
        Ledger::new()
            .known(&sent.wallet.funding)
            .confirmed(&sent.wallet.payment, MINED_AT)
            .mempool(&sent.original)
            .unconfirmed(&sent.original, CHANGE_VOUT, change)
            .serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        sent.harness.drain();

        let unsigned = sent.bump(HIGHER).await.unwrap();
        let signed =
            sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
        let replacement = decode(signed.raw.as_bytes());
        let kept = change_of(&replacement);
        Ledger::new()
            .known(&sent.wallet.funding)
            .confirmed(&sent.wallet.payment, MINED_AT)
            .confirmed(&replacement, MINED_LATER)
            .unspent(&replacement, CHANGE_VOUT, kept, MINED_LATER)
            .serve(&sent.harness);
        sent.harness.sync().await.unwrap();

        let settled = outcomes_of(&sent.harness, sent.signed.txid.value());
        assert_eq!(
            settled,
            vec![TxOutcome::Replaced],
            "{}: the replaced original is left pending forever",
            params.chain
        );
    }
}

#[tokio::test]
async fn a_payment_from_a_previous_session_can_still_be_replaced() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        let change = change_of(&sent.original);

        let restarted = Harness::new(Setup::on(&params));
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&sent.original)
            .unconfirmed(&sent.original, CHANGE_VOUT, change)
            .serve(&restarted);
        restarted.watch(&[wallet.address()]).await.unwrap();
        restarted.sync().await.unwrap();
        assert!(claimed(&restarted.adapter).is_empty(), "it holds no claim it did not make");

        restarted.queue_transactions(from_ref(&sent.original));
        restarted.queue_transactions(from_ref(&wallet.payment));
        let bump = restarted.adapter.fee_bump().expect("the adapter can replace a transaction");
        let replacement = bump.build_bump(&sent.signed.txid, &at(HIGHER)).await.unwrap();

        let after = payload(&replacement);
        assert_eq!(after.to, wallet.theirs.address());
        assert_eq!(after.sources, [wallet.ours.address()]);
        assert_eq!(replacement.preview.amount, units(PAYMENT_SAT));
        assert!(after.fee > payload(&sent.unsigned).fee);
    }
}

#[tokio::test]
async fn a_later_payment_the_mined_replacement_cancels_is_reported_replaced() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let later =
        tx_spending(&sent.original, CHANGE_VOUT, &[(stranger.script_pubkey(), change - 5_000)]);
    Ledger::new()
        .known(&sent.wallet.funding)
        .confirmed(&sent.wallet.payment, MINED_AT)
        .mempool(&sent.original)
        .mempool(&later)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    sent.harness.drain();

    let unsigned = sent.bump(HIGHER).await.unwrap();
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.message.contains("also cancels")),
        "the preview tells the user the later payment is canceled: {:?}",
        unsigned.preview.warnings
    );
    let signed = sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);
    Ledger::new()
        .known(&sent.wallet.funding)
        .confirmed(&sent.wallet.payment, MINED_AT)
        .confirmed(&replacement, MINED_LATER)
        .unspent(&replacement, CHANGE_VOUT, kept, MINED_LATER)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let settled = outcomes_of(&sent.harness, &later.compute_txid().to_string());
    assert_eq!(
        settled,
        vec![TxOutcome::Replaced],
        "the payment the mined replacement canceled should settle as replaced, but the pass \
         reported {settled:?} for it, so its row stays pending forever"
    );
}

#[tokio::test]
async fn discarding_a_replacement_keeps_the_coin_its_broadcast_original_spends_claimed() {
    let sent = sent(&BITCOIN).await;
    sent.harness.serve(Method::Broadcast, &quoted(sent.signed.txid.value()));
    sent.harness.adapter.broadcast(&sent.signed).await.unwrap();
    let spent = sent.original.input[0].previous_output;
    assert_eq!(claimed(&sent.harness.adapter), vec![spent], "the broadcast send holds its coin");

    let replacement = sent.bump(HIGHER).await.unwrap();
    let tracker = sent.harness.adapter.pending_tracker().expect("the adapter tracks pending sends");
    tracker.discard(&replacement).await.unwrap();
    let held = claimed(&sent.harness.adapter);

    let next = sent
        .harness
        .adapter
        .build_tx(&sent.harness.request(sent.wallet.theirs.address(), 50_000, RATE))
        .await;
    let is_reused = next.as_ref().is_ok_and(|unsigned| {
        payload(unsigned).tx.input.iter().any(|txin| txin.previous_output == spent)
    });
    assert!(
        !is_reused,
        "the broadcast original's coin {spent} should stay claimed, but discarding the \
         replacement left the claims at {held:?} and a new payment spends the coin again"
    );
}

#[tokio::test]
async fn an_original_replaced_before_a_restart_is_reported_replaced_by_the_next_session() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    Ledger::new()
        .known(&sent.wallet.funding)
        .confirmed(&sent.wallet.payment, MINED_AT)
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let unsigned = sent.bump(HIGHER).await.unwrap();
    let signed = sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);

    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&sent.harness.cursors));
    Ledger::new()
        .known(&sent.wallet.funding)
        .confirmed(&sent.wallet.payment, MINED_AT)
        .confirmed(&replacement, MINED_LATER)
        .unspent(&replacement, CHANGE_VOUT, kept, MINED_LATER)
        .serve(&restarted);
    restarted.watch(&[sent.wallet.address()]).await.unwrap();
    restarted.sync().await.unwrap();

    let settled = outcomes_of(&restarted, sent.signed.txid.value());
    assert_eq!(
        settled,
        vec![TxOutcome::Replaced],
        "the original the mined replacement displaced should settle as replaced, but the first \
         pass after the restart reported {settled:?} for it, so its row stays pending forever"
    );
}

#[tokio::test]
async fn an_original_no_pass_ever_saw_is_reported_replaced_once_its_replacement_shows() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let unsigned = sent.bump(HIGHER).await.unwrap();
        let signed =
            sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
        let replacement = decode(signed.raw.as_bytes());
        let kept = change_of(&replacement);
        Ledger::new()
            .known(&sent.wallet.funding)
            .confirmed(&sent.wallet.payment, MINED_AT)
            .mempool(&replacement)
            .unconfirmed(&replacement, CHANGE_VOUT, kept)
            .serve(&sent.harness);
        sent.harness.drain();
        sent.harness.sync().await.unwrap();

        let settled = outcomes_of(&sent.harness, sent.signed.txid.value());
        assert_eq!(settled, vec![TxOutcome::Replaced], "{}", params.chain);
    }
}

#[tokio::test]
async fn an_original_a_pass_lost_sight_of_is_reported_replaced_once_its_replacement_shows() {
    for params in REPLACEABLE {
        let sent = sent(&params).await;
        let change = change_of(&sent.original);
        Ledger::new()
            .known(&sent.wallet.funding)
            .confirmed(&sent.wallet.payment, MINED_AT)
            .mempool(&sent.original)
            .unconfirmed(&sent.original, CHANGE_VOUT, change)
            .serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        let unsigned = sent.bump(HIGHER).await.unwrap();
        let signed =
            sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
        let replacement = decode(signed.raw.as_bytes());
        let kept = change_of(&replacement);

        sent.wallet.ledger().serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        Ledger::new()
            .known(&sent.wallet.funding)
            .confirmed(&sent.wallet.payment, MINED_AT)
            .mempool(&replacement)
            .unconfirmed(&replacement, CHANGE_VOUT, kept)
            .serve(&sent.harness);
        sent.harness.drain();
        sent.harness.sync().await.unwrap();

        let settled = outcomes_of(&sent.harness, sent.signed.txid.value());
        assert_eq!(settled, vec![TxOutcome::Replaced], "{}", params.chain);
    }
}

#[tokio::test]
async fn bug_a_custom_bump_rate_below_the_minimum_is_refused_and_never_raised() {
    let sent = sent(&BITCOIN).await;
    let minimum = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());
    let below = FeeRate::from_sat_per_kwu(1_100);
    assert!(LOWER < below && below < minimum, "it beats the original, but not {minimum:?}");
    let outcome = sent.bump(below).await;
    assert!(
        matches!(outcome, Err(ChainError::InvalidInput { .. })),
        "a custom rate of {below:?} under the minimum of {minimum:?} should be refused, but the \
         replacement was built at a higher fee: {:?}",
        outcome.map(|unsigned| unsigned.preview.fee)
    );
}

#[tokio::test]
async fn bug_a_custom_bump_rate_below_the_relay_floor_is_refused_like_a_sends() {
    let sent = sent(&BITCOIN).await;
    sent.harness.clock.advance(Duration::from_secs(60));
    sent.harness.serve(
        Method::MempoolInfo,
        r#"{"mempoolminfee":0.0001,"minrelaytxfee":0.00001,"incrementalrelayfee":0.00001}"#,
    );
    let outcome = sent.bump(HIGHER).await;
    assert!(
        matches!(outcome, Err(ChainError::InvalidInput { .. })),
        "the server takes nothing under 10 sat/vB, so a replacement at 8 should be refused, but \
         it was built: {:?}",
        outcome.map(|unsigned| unsigned.preview.warnings)
    );
}

#[tokio::test]
async fn bug_a_bump_before_the_first_pass_never_hides_the_payment_it_cancels() {
    let sent = sent(&BITCOIN).await;
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let kept = change_of(&sent.original) - 1_000;
    let later = tx_spending(&sent.original, CHANGE_VOUT, &[(stranger.script_pubkey(), kept)]);
    let ledger = sent.ledger().mempool(&sent.original).mempool(&later);
    ledger.serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&sent.harness.cursors));
    ledger.serve(&restarted);
    restarted.watch(&[sent.wallet.address()]).await.unwrap();
    let bump = restarted.adapter.fee_bump().expect("the adapter can replace a transaction");
    // Pays more than the original and the later payment together, as BIP-125 rule 3 asks.
    let outbidding = FeeRate::from_sat_per_kwu(5_000);
    let outcome = bump.build_bump(&sent.signed.txid, &at(outbidding)).await;
    let is_silent = outcome.is_ok_and(|unsigned| {
        !unsigned.preview.warnings.iter().any(|warning| warning.message.contains("also cancels"))
    });
    assert!(
        !is_silent,
        "the stored cursor knows a later payment spends the original's change, so the preview \
         should say the replacement cancels it"
    );
}

#[tokio::test]
async fn bug_an_original_is_settled_at_a_source_its_replacement_no_longer_pays_change_to() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [first, second, theirs] = [1, 3, 2].map(|seed| harness.key(ScriptKind::P2wpkh, seed));
    let keys = [&first, &second];
    let funding = tx_paying(&[(theirs.script_pubkey(), 114_000)]);
    let deposit = tx_spending(&funding, 0, &[(second.script_pubkey(), 104_000)]);
    let ledger = ScriptLedger::new().known(&funding).confirmed(&deposit, MINED_AT, &[&second]);
    ledger.clone().unspent(&deposit, 0, MINED_AT).serve(&harness, &keys);
    harness
        .watch(&[(7, &first), (8, &second)].map(|(id, key)| watched(&BITCOIN, id, key.address())))
        .await
        .unwrap();
    harness.sync().await.unwrap();

    let mut request = harness.request(theirs.address(), PAYMENT_SAT, RATE);
    request.from_address_ids = vec![7, 8];
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.from, [first.address(), second.address()], "the change goes first");
    let signed =
        harness.adapter.sign_tx(&unsigned, &[first.material(), second.material()]).unwrap();
    ledger.clone().known(&decode(signed.raw.as_bytes())).serve(&harness, &keys);
    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let rate = FeeRate::from_sat_per_kwu(7_000);
    let replacement = payload(&bump.build_bump(&signed.txid, &at(rate)).await.unwrap()).tx;
    assert_eq!(replacement.output.len(), 1, "the higher fee uses up the change");

    ledger.confirmed(&replacement, MINED_LATER, &[&second]).serve(&harness, &keys);
    harness.drain();
    harness.sync().await.unwrap();
    let settled: Vec<i64> = harness
        .records()
        .into_iter()
        .filter(|record| record.txid == signed.txid && record.outcome == TxOutcome::Replaced)
        .map(|record| record.address_id)
        .collect();
    assert!(
        settled.contains(&7),
        "the engine files a send under its first source, so its row stays pending when the \
         original settles only at {settled:?}"
    );
}

#[tokio::test]
async fn bug_a_server_still_listing_the_original_never_settles_its_replacement() {
    let sent = sent(&BITCOIN).await;
    let signed = sent.sign(&sent.bump(HIGHER).await.unwrap());
    let replacement = decode(signed.raw.as_bytes());
    for listed in [&sent.original, &replacement, &sent.original] {
        sent.harness.drain();
        sent.ledger()
            .mempool(listed)
            .unconfirmed(listed, CHANGE_VOUT, change_of(listed))
            .serve(&sent.harness);
        sent.harness.sync().await.unwrap();
    }

    // BIP-125 rule 3 lets only a transaction that pays more replace another.
    let settled = outcomes_of(&sent.harness, signed.txid.value());
    assert!(
        !settled.contains(&TxOutcome::Replaced),
        "the original pays less than its replacement, so a server that lists only the original \
         never took the replacement, but the pass reported it as {settled:?}"
    );
}

#[tokio::test]
async fn bug_a_send_an_address_outside_the_wallet_also_funds_is_refused_before_it_is_approved() {
    let sent = sent(&BITCOIN).await;
    let elsewhere = sent.harness.key(ScriptKind::P2wpkh, 9);
    let funding = tx_paying(&[(elsewhere.script_pubkey(), 50_000)]);
    let shared = tx_spending_each(
        &[&sent.wallet.payment, &funding]
            .map(|tx| bitcoin::OutPoint { txid: tx.compute_txid(), vout: 0 }),
        &[
            (sent.wallet.theirs.script_pubkey(), PAYMENT_SAT),
            (sent.wallet.ours.script_pubkey(), 449_000),
        ],
    );
    sent.ledger().known(&funding).known(&shared).serve(&sent.harness);

    let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let txid = TxId::new(BITCOIN.chain, shared.compute_txid().to_string());
    let outcome = bump.build_bump(&txid, &at(HIGHER)).await;
    assert!(
        matches!(outcome, Err(ChainError::InvalidInput { .. })),
        "the wallet has no key for one of the inputs, so it should refuse a replacement it can't \
         sign, but the user is asked to approve one: {outcome:?}"
    );
}

#[tokio::test]
async fn bug_the_change_of_an_original_already_replaced_never_funds_the_next_send() {
    let sent = sent(&BITCOIN).await;
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change_of(&sent.original))
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let signed = sent.sign(&sent.bump(HIGHER).await.unwrap());
    sent.harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
    sent.harness.adapter.broadcast(&signed).await.unwrap();

    let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, RATE);
    let next = sent.harness.adapter.build_tx(&request).await;
    let replaced = sent.original.compute_txid();
    let is_orphan = next.is_ok_and(|unsigned| {
        payload(&unsigned).tx.input.iter().any(|txin| txin.previous_output.txid == replaced)
    });
    assert!(
        !is_orphan,
        "the network took the replacement, so {replaced} and its change are gone, but the next \
         payment spends that change"
    );
}

#[tokio::test]
async fn bug_a_send_with_an_input_jelly_cannot_spend_is_refused_without_blaming_the_servers() {
    let sent = sent(&BITCOIN).await;
    let p2wsh = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
    let funding = tx_paying(&[(p2wsh, 50_000)]);
    let shared = tx_spending_each(
        &[&sent.wallet.payment, &funding]
            .map(|tx| bitcoin::OutPoint { txid: tx.compute_txid(), vout: 0 }),
        &[
            (sent.wallet.theirs.script_pubkey(), PAYMENT_SAT),
            (sent.wallet.ours.script_pubkey(), 449_000),
        ],
    );
    sent.ledger().known(&funding).known(&shared).serve(&sent.harness);

    let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let txid = TxId::new(BITCOIN.chain, shared.compute_txid().to_string());
    let outcome = bump.build_bump(&txid, &at(HIGHER)).await;
    assert!(
        matches!(outcome, Err(ChainError::InvalidInput { .. })),
        "every server answers with the same P2WSH input, so none of them is at fault, but the \
         bump was given up as a failure of theirs: {outcome:?}"
    );
}

#[tokio::test]
async fn the_change_of_an_original_comes_back_once_its_replacement_is_discarded() {
    let sent = sent(&BITCOIN).await;
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change_of(&sent.original))
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let replacement = sent.bump(HIGHER).await.unwrap();
    sent.harness.sync().await.unwrap();

    let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, RATE);
    let error = sent.harness.adapter.build_tx(&request).await.unwrap_err();
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
    let tracker = sent.harness.adapter.pending_tracker().unwrap();
    tracker.discard(&replacement).await.unwrap();
    let next = payload(&sent.harness.adapter.build_tx(&request).await.unwrap());
    assert_eq!(next.tx.input[0].previous_output.txid, sent.original.compute_txid());
}
