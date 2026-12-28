use bitcoin::{OutPoint, ScriptBuf, Transaction, Witness};
use jelly_core::{
    ChainAdapter as _, ChainError, FeeQuote, FeeRate, FeeSelection, ScriptKind, TxCancel,
    TxDirection, TxId, TxOutcome, TxWarningKind, UnsignedTx, test_util::records,
};
use jelly_electrum::Method;
use jelly_utxo::{
    UtxoParams,
    test_util::{MINED_AT, claim_owner, signed_by, tx_paying, tx_spending_each, units},
};

use crate::common::{
    BITCOIN, CHANGE_VOUT, DOGECOIN, Harness, Ledger, MINED_LATER, Setup, TABLES, Wallet, at,
    decode, drain, kind_of, payload, quoted_rate, synced,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;
const ORIGINAL: FeeRate = FeeRate::from_sat_per_kwu(1_000);

const CANCELABLE: [(UtxoParams, ScriptKind); 5] = [
    (BITCOIN, ScriptKind::P2tr),
    (BITCOIN, ScriptKind::P2wpkh),
    (BITCOIN, ScriptKind::P2shP2wpkh),
    (BITCOIN, ScriptKind::P2pkh),
    (DOGECOIN, ScriptKind::P2pkh),
];

/// Dogecoin's floors are three orders of magnitude higher.
fn scale_of(params: &UtxoParams) -> u64 {
    if params.chain == DOGECOIN.chain { 2_000 } else { 1 }
}

fn scaled(params: &UtxoParams, rate: FeeRate) -> FeeRate {
    FeeRate::from_sat_per_kwu(rate.sat_per_kwu() * scale_of(params))
}

struct Sent {
    harness: Harness,
    wallet: Wallet,
    unsigned: UnsignedTx,
    original: Transaction,
}

/// A payment some server has. The estimator answers a rate below any replacement floor, so a
/// cancel at the normal level pays exactly the floor.
async fn sent(params: &UtxoParams, kind: ScriptKind, is_max: bool) -> Sent {
    let scale = scale_of(params);
    let (harness, wallet) = synced(Setup::on(params), kind, &[FUNDING_SAT * scale]).await;
    harness.serve(Method::EstimateFee, "0.00001");
    let rate = scaled(params, ORIGINAL).format_sat_per_vb();
    let to = wallet.theirs.address();
    let request = if is_max {
        drain(params, to, FeeSelection::Rate { rate })
    } else {
        harness.request(to, PAYMENT_SAT * scale, &rate)
    };
    let unsigned = harness.adapter.build_tx(&request).await.expect("the payment builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).expect("ours signs");
    let original = decode(signed.raw.as_bytes());
    let sent = Sent { harness, wallet, unsigned, original };
    sent.listing(&sent.original).serve(&sent.harness);
    sent.harness.sync().await.expect("a pass that sees the payment");
    sent.harness.drain();
    sent
}

async fn payment(params: &UtxoParams) -> Sent {
    sent(params, kind_of(params), false).await
}

impl Sent {
    fn ledger(&self) -> Ledger {
        Ledger::new().known(&self.wallet.funding).confirmed(&self.wallet.payment, MINED_AT)
    }

    /// What a server lists that has only `tx` beside the wallet's own payment.
    fn listing(&self, tx: &Transaction) -> Ledger {
        self.returning(self.ledger().mempool(tx), tx)
    }

    fn returning(&self, ledger: Ledger, tx: &Transaction) -> Ledger {
        let ours = self.wallet.ours.script_pubkey();
        (0..)
            .zip(&tx.output)
            .filter(|(_, txout)| txout.script_pubkey == ours)
            .fold(ledger, |ledger, (vout, txout)| {
                ledger.unconfirmed(tx, vout, txout.value.to_sat())
            })
    }

    fn cancel(&self) -> &dyn TxCancel {
        self.harness.adapter.tx_cancel().expect("the chain replaces a payment")
    }

    fn id_of(&self, tx: &Transaction) -> TxId {
        TxId::new(self.harness.params.chain, tx.compute_txid().to_string())
    }

    async fn quote(&self, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.cancel().quote_cancel(&self.id_of(&self.original), fee).await
    }

    async fn build(&self, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        self.cancel().build_cancel(&self.id_of(&self.original), fee).await
    }

    /// The outcome of canceling `tx` once a server lists it.
    async fn canceled(&self, tx: &Transaction) -> Result<UnsignedTx, ChainError> {
        self.listing(tx).serve(&self.harness);
        let fee = at(scaled(&self.harness.params, FeeRate::from_sat_per_kwu(5_000)));
        self.cancel().build_cancel(&self.id_of(tx), &fee).await
    }

    fn sign(&self, unsigned: &UnsignedTx) -> Transaction {
        let keys = [self.wallet.ours.material()];
        let signed = self.harness.adapter.sign_tx(unsigned, &keys).expect("the wallet's key signs");
        decode(signed.raw.as_bytes())
    }

    async fn discard(&self, unsigned: &UnsignedTx) {
        let tracker = self.harness.adapter.pending_tracker().expect("the adapter tracks sends");
        tracker.discard(unsigned).await.expect("nothing was sent");
    }
}

fn refusal(outcome: Result<UnsignedTx, ChainError>) -> String {
    match outcome {
        Err(error @ ChainError::InvalidInput { .. }) => error.to_string(),
        Err(error) => panic!("refused as {error:?}"),
        Ok(unsigned) => panic!("the user is asked to approve {:?}", unsigned.preview),
    }
}

/// BIP-125 rules 3 and 4, and Bitcoin Core's own rule that the rate has to rise.
#[tokio::test]
async fn a_cancel_returns_every_coin_and_meets_the_nodes_rules() {
    for (params, kind) in CANCELABLE {
        let coin = FUNDING_SAT * scale_of(&params);
        for is_max in [false, true] {
            let context = format!("{} {kind:?}, send max: {is_max}", params.chain);
            let sent = sent(&params, kind, is_max).await;
            let lowest = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());
            let dearer = FeeRate::from_sat_per_kwu(lowest.sat_per_kwu() * 10);
            for fee in [FeeSelection::NORMAL, at(lowest), at(dearer)] {
                let quote = sent.quote(&fee).await.unwrap();
                let unsigned = sent.build(&fee).await.unwrap();
                let tx = sent.sign(&unsigned);
                sent.discard(&unsigned).await;
                assert_eq!(quote.fee, unsigned.preview.fee, "{context}");
                let spent = |tx: &Transaction| -> Vec<OutPoint> {
                    tx.input.iter().map(|txin| txin.previous_output).collect()
                };
                assert_eq!(spent(&tx), spent(&sent.original), "{context}");
                assert!(tx.input.iter().all(|txin| txin.sequence.is_rbf()), "{context}");
                assert_eq!(tx.output.len(), 1, "{context}");
                assert_eq!(tx.output[0].script_pubkey, sent.wallet.ours.script_pubkey());
                let returned = tx.output[0].value.to_sat();
                assert_eq!(unsigned.preview.amount, units(returned), "{context}");
                assert_eq!(unsigned.preview.to, sent.wallet.ours.address(), "{context}");

                let (paid, vsize) = (coin - returned, tx.vsize() as u64);
                let old_fee = payload(&sent.unsigned).fee.base_units();
                let old_vsize = sent.original.vsize() as u64;
                let step = params.incremental_relay_fee.sat_per_kwu() * 4;
                assert!(
                    u128::from(paid) * 1000 >= old_fee * 1000 + u128::from(vsize * step),
                    "{context}: {paid} after {old_fee}"
                );
                assert!(
                    u128::from(paid * old_vsize) > old_fee * u128::from(vsize),
                    "{context}: {paid} over {vsize} after {old_fee} over {old_vsize}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_cancel_names_the_payment_it_stops() {
    let sent = payment(&BITCOIN).await;
    let unsigned = sent.build(&FeeSelection::NORMAL).await.unwrap();
    let expected = format!(
        "This cancels {} by returning its coins to you. Only one of the two can confirm. If the \
         original confirms first, this one never runs and costs nothing.",
        sent.original.compute_txid()
    );
    let warnings: Vec<_> = unsigned
        .preview
        .warnings
        .iter()
        .filter(|warning| warning.kind == TxWarningKind::Replacement)
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(warnings, [expected]);
}

#[tokio::test]
async fn a_canceled_payment_is_settled_and_its_coins_come_back() {
    for (params, kind) in CANCELABLE {
        let sent = sent(&params, kind, false).await;
        let unsigned = sent.build(&FeeSelection::NORMAL).await.unwrap();
        let tx = sent.sign(&unsigned);
        let returned = tx.output[0].value.to_sat();
        sent.ledger()
            .confirmed(&tx, MINED_LATER)
            .unspent(&tx, 0, returned, MINED_LATER)
            .serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        let recorded = records(&sent.harness.drain());
        let of = |tx: &Transaction| {
            let txid = sent.id_of(tx);
            recorded.iter().find(|record| record.txid == txid).cloned()
        };
        let original = of(&sent.original).expect("the payment is settled");
        assert_eq!(original.outcome, TxOutcome::Replaced, "{} {kind:?}", params.chain);
        let cancel = of(&tx).expect("the cancel is recorded");
        assert_eq!(
            (cancel.direction, cancel.amount, cancel.fee),
            (TxDirection::SelfTransfer, units(returned), Some(unsigned.preview.fee)),
            "{} {kind:?}",
            params.chain
        );
    }
}

/// The cancel spends the change of the earlier payment, as a child that speeds it up would.
#[tokio::test]
async fn a_cancel_is_never_recorded_as_a_speed_up_of_what_it_waits_for() {
    for params in [BITCOIN, DOGECOIN] {
        let sent = payment(&params).await;
        let scale = scale_of(&params);
        let rate = scaled(&params, ORIGINAL).format_sat_per_vb();
        let to = sent.wallet.theirs.address();
        let request = sent.harness.request(to, 50_000 * scale, &rate);
        let later = sent.sign(&sent.harness.adapter.build_tx(&request).await.unwrap());
        let change = OutPoint { txid: sent.original.compute_txid(), vout: CHANGE_VOUT };
        assert_eq!(later.input[0].previous_output, change);
        let listed = sent.returning(sent.ledger().mempool(&sent.original).mempool(&later), &later);
        listed.serve(&sent.harness);
        sent.harness.sync().await.unwrap();

        let fee = at(scaled(&params, FeeRate::from_sat_per_kwu(5_000)));
        let unsigned = sent.cancel().build_cancel(&sent.id_of(&later), &fee).await.unwrap();
        assert!(unsigned.replaces.as_ref().is_some_and(|replaced| replaced.is_canceled));
        let tx = sent.sign(&unsigned);
        let listed = sent.returning(sent.ledger().mempool(&sent.original).mempool(&tx), &tx);
        listed.serve(&sent.harness);
        sent.harness.drain();
        sent.harness.sync().await.unwrap();
        let recorded = records(&sent.harness.drain());
        let cancel = recorded.iter().find(|record| record.txid == sent.id_of(&tx)).unwrap();
        assert_eq!(cancel.pays_for, None, "{}: nobody asked to speed that one up", params.chain);
        assert_eq!(cancel.amount, units(tx.output[0].value.to_sat()), "{}", params.chain);
    }
}

#[tokio::test]
async fn a_payment_within_the_wallet_has_nothing_to_cancel() {
    let sent = payment(&BITCOIN).await;
    let ours = sent.wallet.ours.script_pubkey();
    for outputs in [vec![(ours.clone(), 499_000)], vec![(ours.clone(), 99_000), (ours, 400_000)]] {
        let transfer = sent.wallet.spending(&sent.wallet.payment, 0, &outputs);
        let message = refusal(sent.canceled(&transfer).await);
        assert!(message.contains("only moves coins within this wallet"), "{message}");
    }
}

#[tokio::test]
async fn a_payment_a_stranger_also_funds_cannot_be_canceled() {
    let sent = payment(&BITCOIN).await;
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let funding = tx_paying(&[(stranger.script_pubkey(), 50_000)]);
    let spent =
        [&sent.wallet.payment, &funding].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
    let outputs = [
        (sent.wallet.theirs.script_pubkey(), PAYMENT_SAT),
        (sent.wallet.ours.script_pubkey(), 449_000),
    ];
    let shared = signed_by(
        &BITCOIN,
        &[&sent.wallet.ours, &stranger],
        &[&sent.wallet.payment, &funding],
        tx_spending_each(&spent, &outputs),
    );
    sent.listing(&shared).known(&funding).serve(&sent.harness);
    let fee = at(FeeRate::from_sat_per_kwu(5_000));
    let outcome = sent.cancel().build_cancel(&sent.id_of(&shared), &fee).await;
    let message = refusal(outcome);
    assert!(message.contains("spends from an address outside this wallet"), "{message}");
}

/// Another wallet on the same seed can pay several people at once.
#[tokio::test]
async fn a_payment_to_several_people_can_be_canceled() {
    let sent = payment(&BITCOIN).await;
    let other = sent.harness.key(ScriptKind::P2wpkh, 9);
    let batch = sent.wallet.spending(
        &sent.wallet.payment,
        0,
        &[
            (sent.wallet.theirs.script_pubkey(), 100_000),
            (other.script_pubkey(), 200_000),
            (sent.wallet.ours.script_pubkey(), 199_000),
        ],
    );
    let unsigned = sent.canceled(&batch).await.unwrap();
    let returned = units(FUNDING_SAT).checked_sub(unsigned.preview.fee);
    assert_eq!(Some(unsigned.preview.amount), returned);
}

#[tokio::test]
async fn a_cancel_that_does_not_outbid_the_payment_is_refused() {
    for params in [BITCOIN, DOGECOIN] {
        let sent = payment(&params).await;
        let message = refusal(sent.build(&at(scaled(&params, ORIGINAL))).await);
        assert!(message.contains("Choose a higher fee rate"), "{}: {message}", params.chain);
        let lowest = quoted_rate(&sent.quote(&FeeSelection::NORMAL).await.unwrap());
        let below = FeeRate::from_sat_per_kwu(lowest.sat_per_kwu() * 9 / 10);
        assert!(below > scaled(&params, ORIGINAL), "{}: {lowest:?}", params.chain);
        refusal(sent.build(&at(below)).await);
        sent.build(&at(lowest)).await.unwrap();
    }
}

/// Its fee would set what the cancel pays, and a server can claim any.
#[tokio::test]
async fn a_payment_the_wallet_never_signed_cannot_be_canceled() {
    for (params, kind) in CANCELABLE {
        let sent = sent(&params, kind, false).await;
        let more_fee = bitcoin::Amount::from_sat(100 * scale_of(&params));
        let mut dearer = sent.original.clone();
        dearer.output[CHANGE_VOUT as usize].value -= more_fee;
        let mut unsigned = sent.original.clone();
        unsigned.output[CHANGE_VOUT as usize].value -= more_fee;
        for txin in &mut unsigned.input {
            txin.script_sig = ScriptBuf::new();
            txin.witness = Witness::new();
        }
        for forged in [dearer, unsigned] {
            let message = refusal(sent.canceled(&forged).await);
            assert!(
                message.contains("no valid signature from this wallet"),
                "{} {kind:?}: {message}",
                params.chain
            );
        }
        sent.canceled(&sent.original).await.expect("the wallet signed this one");
    }
}

/// A recipient who works with a server can claim any fee for what spends the payment.
#[tokio::test]
async fn a_cancel_at_a_fee_level_never_outbids_whatever_a_recipient_claims_to_have_paid() {
    for (params, claimed, is_refused) in [
        (BITCOIN, 140_000, false),
        (BITCOIN, 170_000, true),
        (DOGECOIN, 15_000_000, false),
        (DOGECOIN, 20_000_000, true),
    ] {
        let sent = payment(&params).await;
        let theirs = &sent.wallet.theirs;
        let made_up = tx_paying(&[(theirs.script_pubkey(), claimed)]);
        let spent =
            [&sent.original, &made_up].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
        let outputs = [(sent.wallet.ours.script_pubkey(), PAYMENT_SAT * scale_of(&params))];
        let child = signed_by(
            &params,
            &[theirs],
            &[&sent.original, &made_up],
            tx_spending_each(&spent, &outputs),
        );
        sent.listing(&sent.original).known(&made_up).mempool(&child).serve(&sent.harness);
        sent.harness.sync().await.unwrap();

        for &level in params.fee_levels() {
            let fee = FeeSelection::Level { level };
            let quoted = sent.quote(&fee).await.map(|quote| quote.fee);
            let built = sent.build(&fee).await.map(|unsigned| unsigned.preview.fee);
            for outcome in [quoted, built] {
                match outcome {
                    Ok(fee) => assert!(!is_refused && fee > units(claimed), "{claimed}: {fee}"),
                    Err(error) => {
                        assert!(is_refused, "{claimed}: {error}");
                        assert!(matches!(error, ChainError::InvalidInput { .. }), "{error:?}");
                        assert!(error.to_string().contains("Enter a custom fee rate"), "{error}");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a_cancel_pays_for_the_later_payment_it_also_stops() {
    let sent = payment(&BITCOIN).await;
    let alone = sent.quote(&FeeSelection::NORMAL).await.unwrap().fee;
    let kept = sent.original.output[CHANGE_VOUT as usize].value.to_sat() - 5_000;
    let stranger = sent.harness.key(ScriptKind::P2wpkh, 9);
    let outputs = [(stranger.script_pubkey(), kept)];
    let later = sent.wallet.spending(&sent.original, CHANGE_VOUT, &outputs);
    sent.ledger().mempool(&sent.original).mempool(&later).serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let unsigned = sent.build(&FeeSelection::NORMAL).await.unwrap();
    assert_eq!(unsigned.preview.fee, alone.checked_add(units(5_000)).unwrap());
    let warnings = &unsigned.preview.warnings;
    assert!(
        warnings.iter().any(|warning| warning.message.contains("also cancels a later")),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_cancel_holds_the_coins_of_the_payment_until_it_is_discarded() {
    let sent = payment(&BITCOIN).await;
    let unsigned = sent.build(&FeeSelection::NORMAL).await.unwrap();
    let owner = payload(&unsigned).tx.compute_txid();
    let spent = sent.original.input[0].previous_output;
    assert_eq!(claim_owner(&sent.harness.adapter, spent), Some(owner));
    sent.discard(&unsigned).await;
    let request = sent.harness.request(sent.wallet.theirs.address(), 450_000, "4");
    let error = sent.harness.adapter.build_tx(&request).await.unwrap_err();
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
}

#[tokio::test]
async fn only_a_chain_that_replaces_offers_a_cancel() {
    for params in TABLES {
        let harness = Harness::new(Setup::on(&params));
        let is_replacing = params.chain == BITCOIN.chain || params.chain == DOGECOIN.chain;
        assert_eq!(harness.adapter.tx_cancel().is_some(), is_replacing, "{}", params.chain);
    }
}
