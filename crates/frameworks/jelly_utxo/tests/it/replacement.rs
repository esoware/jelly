use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use bitcoin::hashes::Hash as _;
use bitcoin::sighash::{EcdsaSighashType, SighashCache};
use bitcoin::transaction::Version;
use bitcoin::{ScriptBuf, Transaction, WScriptHash, Witness};
use jelly_core::{
    ChainAdapter as _, ChainError, FeeQuote, FeeRate, FeeSelection, ScriptKind, SignedTx, TxId,
    TxOutcome, TxWarningKind, UnsignedTx,
};
use jelly_electrum::Method;
use jelly_keypair::Secp256k1Key;
use jelly_utxo::{
    UtxoParams,
    test_util::{
        MINED_AT, TestKey, claim_owner, claimed, signed_by, tx_paying, tx_spending,
        tx_spending_each, units,
    },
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
    sent_from(params, kind_of(params)).await
}

async fn sent_from(params: &UtxoParams, kind: ScriptKind) -> Sent {
    let (harness, wallet) = synced(Setup::on(params), kind, &[FUNDING_SAT]).await;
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
        let bump = self.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        bump.build_bump(&self.signed.txid, &at(rate)).await
    }

    async fn quote(&self, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.serve_original();
        let bump = self.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        bump.quote_bump(&self.signed.txid, fee).await
    }

    fn sign(&self, unsigned: &UnsignedTx) -> SignedTx {
        self.harness
            .adapter
            .sign_tx(unsigned, &[self.wallet.ours.material()])
            .expect("the wallet's own key signs")
    }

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
    let sent = sent(&BITCOIN).await;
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

#[tokio::test]
async fn a_replacement_reuses_the_original_inputs_and_stays_replaceable() {
    let sent = sent(&BITCOIN).await;
    let replacement = sent.bump(HIGHER).await.unwrap();
    let after = payload(&replacement);

    let before: Vec<_> = sent.original.input.iter().map(|txin| txin.previous_output).collect();
    let reused: Vec<_> = after.tx.input.iter().map(|txin| txin.previous_output).collect();
    assert_eq!(reused, before, "BIP-125 rule 2 makes the original's own inputs free to keep");
    for txin in &after.tx.input {
        assert!(txin.sequence.is_rbf(), "a replacement is itself replaceable");
    }

    let recipient = BITCOIN.script_pubkey(sent.wallet.theirs.address()).unwrap();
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

#[tokio::test]
async fn a_replacement_takes_over_the_claim_its_original_holds() {
    let sent = sent(&BITCOIN).await;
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

#[tokio::test]
async fn the_replacement_floor_follows_the_servers_incremental_relay_fee() {
    let sent = sent(&BITCOIN).await;
    let compiled = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());

    let raised = Harness::new(Setup::on(&BITCOIN));
    raised.serve(Method::EstimateFee, "0.00001");
    raised.serve(
        Method::MempoolInfo,
        r#"{"mempoolminfee":0.00001,"minrelaytxfee":0.00001,"incrementalrelayfee":0.0001}"#,
    );
    sent.ledger().mempool(&sent.original).serve(&raised);
    raised.watch(&[sent.wallet.address()]).await.unwrap();
    raised.sync().await.unwrap();
    raised.queue_transactions(from_ref(&sent.original));
    raised.queue_transactions(from_ref(&sent.wallet.payment));

    let bump = raised.adapter.fee_bump().expect("the adapter can replace a transaction");
    let higher =
        quoted_rate(&bump.quote_bump(&sent.signed.txid, &FeeSelection::NORMAL).await.unwrap());
    assert!(higher > compiled, "{higher:?} must exceed {compiled:?}");
}

#[tokio::test]
async fn a_replacement_at_a_level_pays_the_higher_of_the_estimate_and_the_floor() {
    let sent = sent(&BITCOIN).await;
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

#[tokio::test]
async fn a_manual_replacement_is_quoted_as_given_and_refused_below_the_floor() {
    let sent = sent(&BITCOIN).await;
    let quote = sent.quote(&at(HIGHER)).await.unwrap();
    assert_eq!(quoted_rate(&quote), HIGHER);
    let error = sent.quote(&at(LOWER)).await.expect_err("below the floor");
    assert!(error.to_string().contains("Choose a higher fee rate"), "{error}");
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
    let sent = sent(&BITCOIN).await;
    let error = sent.bump(LOWER).await.expect_err("a replacement has to pay more");
    let text = error.to_string();
    assert!(text.contains("Choose a higher fee rate"), "{text}");
    assert!(
        text.contains(&format!("already pays 4 {}.", sent.harness.params.fee_rate_unit)),
        "{text}"
    );
}

#[tokio::test]
async fn a_transaction_that_never_signalled_replaceability_is_refused_for_that() {
    let sent = sent(&BITCOIN).await;
    let mut settled = sent.original.clone();
    for txin in &mut settled.input {
        txin.sequence = bitcoin::Sequence::MAX;
    }
    let settled = signed_by(&BITCOIN, &[&sent.wallet.ours], &[&sent.wallet.payment], settled);
    let txid = TxId::new(BITCOIN.chain, settled.compute_txid().to_string());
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
    let built =
        bump.build_bump(&txid, &at(HIGHER)).await.expect_err("nor can one be built at any price");
    assert_eq!(built.to_string(), quoted.to_string());
}

#[tokio::test]
async fn a_server_answering_with_another_transaction_is_refused() {
    let sent = sent(&BITCOIN).await;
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

#[tokio::test]
async fn a_transaction_that_does_not_spend_from_this_wallet_cannot_be_replaced() {
    let sent = sent(&BITCOIN).await;
    let theirs = sent.harness.key(ScriptKind::P2wpkh, 9);
    let elsewhere = tx_spending(&sent.wallet.funding, 0, &[(theirs.script_pubkey(), 200_000)]);
    sent.harness.queue_transactions(from_ref(&elsewhere));
    sent.harness.queue_transactions(from_ref(&sent.wallet.funding));

    let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let txid = TxId::new(BITCOIN.chain, elsewhere.compute_txid().to_string());
    let error = bump.build_bump(&txid, &at(HIGHER)).await.expect_err("it is not ours to replace");
    assert!(error.to_string().contains("does not spend from this wallet"), "{error}");
}

#[tokio::test]
async fn a_transaction_the_last_pass_saw_in_a_block_cannot_be_replaced() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let txid = wallet.payment.compute_txid().to_string();
    harness.forget_calls();

    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    for value in [txid.clone(), txid.to_ascii_uppercase()] {
        let confirmed = TxId::new(BITCOIN.chain, value);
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

#[tokio::test]
async fn a_transaction_id_that_is_not_one_is_refused_before_anything_is_fetched() {
    let sent = sent(&BITCOIN).await;
    let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let broken = TxId::new(BITCOIN.chain, "not a transaction id");
    sent.harness.forget_calls();
    bump.quote_bump(&broken, &FeeSelection::NORMAL).await.unwrap_err();
    bump.build_bump(&broken, &at(HIGHER)).await.unwrap_err();
    assert_eq!(sent.harness.chain.server.calls(), Vec::new());
}

#[tokio::test]
async fn a_replacement_pays_for_the_descendants_it_evicts() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    let child_fee = 5_000;
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let kept = [(stranger.script_pubkey(), change - child_fee)];
    let child = sent.wallet.spending(&sent.original, CHANGE_VOUT, &kept);

    let restarted = Harness::new(Setup::on(&BITCOIN));
    sent.ledger().mempool(&sent.original).mempool(&child).serve(&restarted);
    restarted.watch(&[sent.wallet.address()]).await.unwrap();
    restarted.sync().await.unwrap();

    restarted.queue_transactions(from_ref(&sent.original));
    restarted.queue_transactions(from_ref(&sent.wallet.payment));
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
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let everything =
        drain(&BITCOIN, wallet.theirs.address(), FeeSelection::Rate { rate: "2".to_owned() });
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

    let restarted = Harness::new(Setup::on(&BITCOIN));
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
        "the replacement needed the extra coin"
    );
    assert!(claimed(&restarted.adapter).contains(&added));

    restarted.sync().await.unwrap();
    assert!(
        claimed(&restarted.adapter).contains(&added),
        "a pass freed a coin the unbroadcast replacement spends"
    );
}

#[tokio::test]
async fn a_replaced_original_is_reported_replaced_once_its_replacement_is_mined() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    sent.harness.drain();

    let unsigned = sent.bump(HIGHER).await.unwrap();
    let signed = sent.sign(&unsigned);
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);
    sent.ledger()
        .confirmed(&replacement, MINED_LATER)
        .unspent(&replacement, CHANGE_VOUT, kept, MINED_LATER)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let settled = outcomes_of(&sent.harness, sent.signed.txid.value());
    assert_eq!(settled, vec![TxOutcome::Replaced], "the replaced original is left pending forever");
}

#[tokio::test]
async fn a_payment_from_a_previous_session_can_still_be_replaced() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);

    let restarted = Harness::new(Setup::on(&BITCOIN));
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change)
        .serve(&restarted);
    restarted.watch(&[sent.wallet.address()]).await.unwrap();
    restarted.sync().await.unwrap();
    assert!(claimed(&restarted.adapter).is_empty(), "it holds no claim it did not make");

    restarted.queue_transactions(from_ref(&sent.original));
    restarted.queue_transactions(from_ref(&sent.wallet.payment));
    let bump = restarted.adapter.fee_bump().expect("the adapter can replace a transaction");
    let replacement = bump.build_bump(&sent.signed.txid, &at(HIGHER)).await.unwrap();

    let after = payload(&replacement);
    assert_eq!(after.to, sent.wallet.theirs.address());
    assert_eq!(after.sources, [sent.wallet.ours.address()]);
    assert_eq!(replacement.preview.amount, units(PAYMENT_SAT));
    assert!(after.fee > payload(&sent.unsigned).fee);
}

#[tokio::test]
async fn a_later_payment_the_mined_replacement_cancels_is_reported_replaced() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let kept = [(stranger.script_pubkey(), change - 5_000)];
    let later = sent.wallet.spending(&sent.original, CHANGE_VOUT, &kept);
    sent.ledger().mempool(&sent.original).mempool(&later).serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    sent.harness.drain();

    let unsigned = sent.bump(HIGHER).await.unwrap();
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.message.contains("also cancels")),
        "the preview tells the user the later payment is canceled: {:?}",
        unsigned.preview.warnings
    );
    let signed = sent.sign(&unsigned);
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);
    sent.ledger()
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
    assert_eq!(claimed(&sent.harness.adapter), vec![spent]);

    let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, RATE);
    let error = sent.harness.adapter.build_tx(&request).await.unwrap_err();
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
}

#[tokio::test]
async fn an_original_replaced_before_a_restart_is_reported_replaced_by_the_next_session() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let unsigned = sent.bump(HIGHER).await.unwrap();
    let signed = sent.sign(&unsigned);
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);

    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&sent.harness.cursors));
    sent.ledger()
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
    let sent = sent(&BITCOIN).await;
    let unsigned = sent.bump(HIGHER).await.unwrap();
    let signed = sent.sign(&unsigned);
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);
    sent.ledger()
        .mempool(&replacement)
        .unconfirmed(&replacement, CHANGE_VOUT, kept)
        .serve(&sent.harness);
    sent.harness.drain();
    sent.harness.sync().await.unwrap();

    let settled = outcomes_of(&sent.harness, sent.signed.txid.value());
    assert_eq!(settled, vec![TxOutcome::Replaced]);
}

#[tokio::test]
async fn an_original_a_pass_lost_sight_of_is_reported_replaced_once_its_replacement_shows() {
    let sent = sent(&BITCOIN).await;
    let change = change_of(&sent.original);
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let unsigned = sent.bump(HIGHER).await.unwrap();
    let signed = sent.sign(&unsigned);
    let replacement = decode(signed.raw.as_bytes());
    let kept = change_of(&replacement);

    sent.wallet.ledger().serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    sent.ledger()
        .mempool(&replacement)
        .unconfirmed(&replacement, CHANGE_VOUT, kept)
        .serve(&sent.harness);
    sent.harness.drain();
    sent.harness.sync().await.unwrap();

    let settled = outcomes_of(&sent.harness, sent.signed.txid.value());
    assert_eq!(settled, vec![TxOutcome::Replaced]);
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
    let kept = [(stranger.script_pubkey(), change_of(&sent.original) - 1_000)];
    let later = sent.wallet.spending(&sent.original, CHANGE_VOUT, &kept);
    let ledger = sent.ledger().mempool(&sent.original).mempool(&later);
    ledger.serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&sent.harness.cursors));
    ledger.serve(&restarted);
    restarted.watch(&[sent.wallet.address()]).await.unwrap();
    let bump = restarted.adapter.fee_bump().expect("the adapter can replace a transaction");
    // Pays more than the original and the later payment together, as BIP-125 rule 3 asks.
    let outbidding = FeeRate::from_sat_per_kwu(5_000);
    let unsigned = bump.build_bump(&sent.signed.txid, &at(outbidding)).await.unwrap();
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.message.contains("also cancels")),
        "the stored cursor knows a later payment spends the original's change, so the preview \
         should say the replacement cancels it: {:?}",
        unsigned.preview.warnings
    );
}

/// Up to 0.5.0 a send paid its change to the first source, even one that it spent nothing from.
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

    let outputs = [(theirs.script_pubkey(), PAYMENT_SAT), (first.script_pubkey(), 3_436)];
    let unsigned = tx_spending(&deposit, 0, &outputs);
    let original = signed_by(&BITCOIN, &[&second], &[&deposit], unsigned);
    let original_txid = TxId::new(BITCOIN.chain, original.compute_txid().to_string());
    ledger.clone().known(&original).serve(&harness, &keys);
    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let rate = FeeRate::from_sat_per_kwu(7_000);
    let unsigned = payload(&bump.build_bump(&original_txid, &at(rate)).await.unwrap()).tx;
    let replacement = signed_by(&BITCOIN, &[&second], &[&deposit], unsigned);
    assert_eq!(replacement.output.len(), 1, "the higher fee uses up the change");

    ledger.confirmed(&replacement, MINED_LATER, &[&second]).serve(&harness, &keys);
    harness.drain();
    harness.sync().await.unwrap();
    let settled: Vec<i64> = harness
        .records()
        .into_iter()
        .filter(|record| record.txid == original_txid && record.outcome == TxOutcome::Replaced)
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

    let settled = outcomes_of(&sent.harness, signed.txid.value());
    assert!(
        !settled.contains(&TxOutcome::Replaced),
        "the original pays less than its replacement, so a server that lists only the original \
         never took the replacement, but the pass reported it as {settled:?}"
    );
}

async fn bump_of_a_send_also_funded_by(
    sent: &Sent,
    script: ScriptBuf,
) -> Result<UnsignedTx, ChainError> {
    let funding = tx_paying(&[(script, 50_000)]);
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
    bump.build_bump(&txid, &at(HIGHER)).await
}

#[tokio::test]
async fn bug_a_send_an_address_outside_the_wallet_also_funds_is_refused_before_it_is_approved() {
    let sent = sent(&BITCOIN).await;
    let elsewhere = sent.harness.key(ScriptKind::P2wpkh, 9);
    let outcome = bump_of_a_send_also_funded_by(&sent, elsewhere.script_pubkey()).await;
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
    assert!(
        matches!(next, Err(ChainError::InsufficientFunds { .. })),
        "the network took the replacement, so {} and its change are gone and nothing is left to \
         spend: {next:?}",
        sent.signed.txid.value()
    );
}

#[tokio::test]
async fn bug_a_send_with_an_input_jelly_cannot_spend_is_refused_without_blaming_the_servers() {
    let sent = sent(&BITCOIN).await;
    let p2wsh = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
    let outcome = bump_of_a_send_also_funded_by(&sent, p2wsh).await;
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

#[tokio::test]
async fn bug_a_replacement_built_again_keeps_its_change_spendable() {
    for kind in [ScriptKind::P2pkh, ScriptKind::P2wpkh] {
        let sent = sent_from(&BITCOIN, kind).await;
        let first = sent.sign(&sent.bump(HIGHER).await.unwrap());
        let replacement = decode(first.raw.as_bytes());
        for listed in [&replacement, &sent.original] {
            sent.ledger()
                .mempool(listed)
                .unconfirmed(listed, CHANGE_VOUT, change_of(listed))
                .serve(&sent.harness);
            sent.harness.sync().await.unwrap();
        }

        let again = sent.sign(&sent.bump(HIGHER).await.unwrap());
        assert_eq!(again.txid, first.txid, "the same coin, payment, and fee");
        sent.ledger()
            .mempool(&replacement)
            .unconfirmed(&replacement, CHANGE_VOUT, change_of(&replacement))
            .serve(&sent.harness);
        sent.harness.sync().await.unwrap();

        let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, RATE);
        let next = sent.harness.adapter.build_tx(&request).await;
        let next = next.unwrap_or_else(|error| {
            panic!("{kind:?}: the balance holds the change, but the next payment fails: {error}")
        });
        let spent = payload(&next).tx.input[0].previous_output.txid;
        assert_eq!(spent, replacement.compute_txid());
    }
}

/// What a server can make of a send it was given: leave its signature, sign with a key of its own, or
/// reuse one of the wallet's that covers no output, which Jelly never makes.
#[tokio::test]
async fn bug_a_transaction_the_wallet_never_signed_cannot_be_replaced() {
    let sent = sent(&BITCOIN).await;
    let attacker = sent.harness.key(ScriptKind::P2wpkh, 66);
    let mut forged = sent.original.clone();
    forged.output[0].script_pubkey = attacker.script_pubkey();
    let signed = |key: &TestKey, sighash_type: EcdsaSighashType| {
        let value = sent.wallet.payment.output[0].value;
        let digest = SighashCache::new(&forged)
            .p2wpkh_signature_hash(0, &key.script_pubkey(), value, sighash_type)
            .unwrap();
        let secret = Secp256k1Key::try_from(&key.material()).unwrap();
        let mut signature = secret.sign_prehash_der(digest.as_byte_array());
        signature.push(sighash_type.to_u32().to_le_bytes()[0]);
        let mut signed = forged.clone();
        signed.input[0].witness = Witness::from_slice(&[&signature[..], key.pubkey()]);
        signed
    };

    let txid = TxId::new(BITCOIN.chain, forged.compute_txid().to_string());
    for served in [
        forged.clone(),
        signed(&attacker, EcdsaSighashType::All),
        signed(&sent.wallet.ours, EcdsaSighashType::None),
    ] {
        sent.ledger().mempool(&served).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        let adapter = &sent.harness.adapter;
        let bumped = adapter.fee_bump().unwrap().build_bump(&txid, &at(HIGHER)).await;
        let canceled = adapter.tx_cancel().unwrap().build_cancel(&txid, &at(HIGHER)).await;
        for outcome in [bumped, canceled] {
            assert!(
                matches!(outcome, Err(ChainError::InvalidInput { ref detail, .. })
                    if detail.contains("no valid signature from this wallet")),
                "the user is asked to approve {:?}",
                outcome.map(|unsigned| unsigned.preview)
            );
        }
    }
}

/// Another wallet on the seed sent it, so this one has no copy.
#[tokio::test]
async fn bug_a_payment_the_first_server_lacks_is_replaced_from_the_next() {
    let sent = sent(&BITCOIN).await;
    let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
    for chain in harness.servers() {
        sent.ledger().serve_on(chain);
    }
    harness.watch(&[sent.wallet.address()]).await.unwrap();
    let bump = harness.adapter.fee_bump().unwrap();
    let lost = bump.build_bump(&sent.signed.txid, &at(HIGHER)).await.unwrap_err().to_string();
    assert!(lost.starts_with("The servers no longer have transaction"), "{lost}");
    sent.ledger().mempool(&sent.original).serve_on(&harness.others[0]);
    bump.build_bump(&sent.signed.txid, &at(HIGHER)).await.unwrap();
}

/// A batch another wallet sent, and change it paid to an address this one never derived.
#[tokio::test]
async fn bug_a_replacement_never_keeps_an_output_its_review_leaves_out() {
    let sent = sent(&BITCOIN).await;
    let unknown = sent.harness.key(ScriptKind::P2wpkh, 9).script_pubkey();
    let outputs = [
        (sent.wallet.theirs.script_pubkey(), 100_000),
        (unknown, 390_000),
        (sent.wallet.ours.script_pubkey(), 9_000),
    ];
    let batch = sent.wallet.spending(&sent.wallet.payment, 0, &outputs);
    sent.ledger().mempool(&batch).serve(&sent.harness);
    let txid = TxId::new(BITCOIN.chain, batch.compute_txid().to_string());
    let refused = sent.harness.adapter.fee_bump().unwrap().build_bump(&txid, &at(HIGHER)).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("has an output Jelly does not recognize"), "{refused}");
    // A cancel pays none of them.
    let cancel = sent.harness.adapter.tx_cancel().unwrap();
    cancel.build_cancel(&txid, &at(HIGHER)).await.unwrap();
}

/// Another wallet on the same seed pays its change to a new address and can put it first.
#[tokio::test]
async fn bug_a_bump_names_the_stranger_and_not_the_wallets_change_in_front() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, change, theirs] = [1, 3, 2].map(|seed| harness.key(ScriptKind::P2wpkh, seed));
    let funding = tx_paying(&[(theirs.script_pubkey(), 510_000)]);
    let payment = tx_spending(&funding, 0, &[(ours.script_pubkey(), 500_000)]);
    let outputs = [(change.script_pubkey(), 489_436), (theirs.script_pubkey(), 10_000)];
    let unsigned = tx_spending(&payment, 0, &outputs);
    let original = signed_by(&BITCOIN, &[&ours], &[&payment], unsigned);
    ScriptLedger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT, &[&ours])
        .confirmed(&original, 0, &[&ours, &change])
        .unspent(&original, 0, 0)
        .serve(&harness, &[&ours, &change]);
    harness
        .watch(&[(7, &ours), (8, &change)].map(|(id, key)| watched(&BITCOIN, id, key.address())))
        .await
        .unwrap();
    harness.sync().await.unwrap();

    harness.queue_transactions(from_ref(&original));
    harness.queue_transactions(from_ref(&payment));
    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let txid = TxId::new(BITCOIN.chain, original.compute_txid().to_string());
    let replacement = bump.build_bump(&txid, &at(HIGHER)).await.unwrap();
    assert_eq!(replacement.preview.to, theirs.address());
    assert_eq!(replacement.preview.amount, units(10_000));
    let outputs = payload(&replacement).tx.output;
    assert_eq!(outputs[0], original.output[1], "the stranger is paid the same");
    let kept = units(outputs[1].value.to_sat());
    assert_eq!(outputs[1].script_pubkey, change.script_pubkey());
    assert_eq!(kept.checked_add(replacement.preview.fee), Some(units(490_000)));
}

/// Most public servers negotiate below the protocol that added `mempool.get_info`.
#[tokio::test]
async fn bug_an_old_servers_relay_fee_is_the_least_a_send_pays_and_a_replacement_adds() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    harness.serve(Method::ServerVersion, r#"["ElectrumX 1.16.0","1.4"]"#);
    harness.serve(Method::RelayFee, "0.00001");
    harness.serve(Method::EstimateFee, "0.00001");
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT]);
    wallet.ledger().serve(&harness);
    harness.watch(&[wallet.address()]).await.unwrap();
    harness.sync().await.unwrap();

    let to = wallet.theirs.address();
    let refused = harness.adapter.build_tx(&harness.request(to, PAYMENT_SAT, "0.5")).await;
    assert!(
        matches!(refused, Err(ChainError::InvalidInput { ref detail, .. })
            if detail.contains("below the network minimum of 1 sat/vB")),
        "the server's node takes nothing under 1 sat/vB: {refused:?}"
    );

    let unsigned = harness.adapter.build_tx(&harness.request(to, PAYMENT_SAT, "1")).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let original = decode(signed.raw.as_bytes());
    harness.queue_transactions(from_ref(&original));
    harness.queue_transactions(from_ref(&wallet.payment));
    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let replacement = bump.build_bump(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    let old_fee = FUNDING_SAT - PAYMENT_SAT - change_of(&original);
    let paid = replacement.preview.fee;
    assert!(
        paid >= units(old_fee + 141),
        "a node that adds 1 sat/vB for each replacement wants {}, not {paid}",
        old_fee + 141
    );
}

#[tokio::test]
async fn bug_a_replacement_pays_for_a_payment_no_pass_has_seen() {
    let sent = sent(&BITCOIN).await;
    sent.ledger()
        .mempool(&sent.original)
        .unconfirmed(&sent.original, CHANGE_VOUT, change_of(&sent.original))
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let alone = sent.quote(&FeeSelection::NORMAL).await.unwrap().fee;

    let adapter = &sent.harness.adapter;
    let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, "10");
    let later = adapter.build_tx(&request).await.unwrap();
    assert_eq!(payload(&later).tx.input[0].previous_output.txid, sent.original.compute_txid());
    let prepared = sent.quote(&FeeSelection::NORMAL).await.unwrap().fee;
    assert_eq!(prepared, alone, "a payment nobody sent is in no mempool");

    let signed = sent.sign(&later);
    sent.harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
    adapter.broadcast(&signed).await.unwrap();
    let quote = sent.quote(&FeeSelection::NORMAL).await.unwrap();
    sent.serve_original();
    let bump = adapter.fee_bump().expect("the adapter can replace a transaction");
    let replacement = bump.build_bump(&sent.signed.txid, &FeeSelection::NORMAL).await.unwrap();
    let paid = replacement.preview.fee;
    let evicted = payload(&sent.unsigned).fee.checked_add(later.preview.fee).unwrap();
    assert!(paid > evicted, "{paid} doesn't outbid the {evicted} it evicts");
    assert_eq!(quote.fee, paid);
    let warnings = &replacement.preview.warnings;
    assert!(
        warnings.iter().any(|warning| warning.message.contains("also cancels a later")),
        "{warnings:?}"
    );
}
