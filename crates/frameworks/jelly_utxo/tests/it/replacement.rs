use std::collections::BTreeMap;
use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use bitcoin::hashes::Hash as _;
use bitcoin::transaction::Version;
use bitcoin::{OutPoint, ScriptBuf, Transaction, TxOut, WScriptHash, Witness};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, FeeLevel, FeeQuote, FeeRate, FeeSelection,
    ReplacedTx, ScriptKind, SignedTx, TxDirection, TxId, TxOutcome, TxWarning, TxWarningKind,
    UnsignedTx, WalletEvent,
    test_util::{balances, records},
};
use jelly_electrum::{
    Method,
    test_util::{Answer, script_hash},
};
use jelly_utxo::{
    UtxoParams,
    test_util::{
        BLOCK_UNIX_SECONDS, MINED_AT, TIP, claim_owner, claimed, signed_by, test_key, tx_paying,
        tx_spending, tx_spending_each, units,
    },
};

use crate::common::{
    BITCOIN, CHANGE_VOUT, DOGECOIN, Harness, LITECOIN, Ledger, MINED_LATER, REFUSED_HISTORY,
    ScriptLedger, Setup, Wallet, at, decode, drain, kind_of, payload, quoted, quoted_rate, synced,
    watched,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;
const RATE: &str = "4";
const HIGHER: FeeRate = FeeRate::from_sat_per_kwu(2_000);
const LOWER: FeeRate = FeeRate::from_sat_per_kwu(1_000);

/// Every kind of input a replacement can keep.
const REPLACEABLE: [(UtxoParams, ScriptKind); 5] = [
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
    signed: SignedTx,
    original: Transaction,
}

/// The estimator answers one base unit per virtual byte, below any replacement
/// floor, so a replacement at the normal level pays exactly the floor.
async fn sent(params: &UtxoParams) -> Sent {
    sent_from(params, kind_of(params)).await
}

async fn sent_from(params: &UtxoParams, kind: ScriptKind) -> Sent {
    let recipient = test_key(params, kind_of(params), 2);
    sent_to(params, kind, recipient.address()).await
}

async fn sent_to(params: &UtxoParams, kind: ScriptKind, address: &str) -> Sent {
    let scale = scale_of(params);
    let (harness, wallet) = synced(Setup::on(params), kind, &[FUNDING_SAT * scale]).await;
    harness.serve(Method::EstimateFee, "0.00001");
    let rate = scaled(params, LOWER).format_sat_per_vb();
    let unsigned = harness
        .adapter
        .build_tx(&harness.request(address, PAYMENT_SAT * scale, &rate))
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

    /// What a server lists that has only `tx` beside the wallet's own payment.
    fn listing(&self, tx: &Transaction) -> Ledger {
        let ours = self.wallet.ours.script_pubkey();
        (0..)
            .zip(&tx.output)
            .filter(|(_, txout)| txout.script_pubkey == ours)
            .fold(self.ledger().mempool(tx), |ledger, (vout, txout)| {
                ledger.unconfirmed(tx, vout, txout.value.to_sat())
            })
    }

    /// The transactions a payment built on `harness` says it conflicts with, after a server that
    /// has neither them nor the send gave its coin back.
    async fn conflicts_on(&self, harness: &Harness) -> Vec<TxWarning> {
        self.wallet.ledger().serve(harness);
        harness.sync().await.expect("a pass that finds neither");
        harness.drain();
        let scale = scale_of(&harness.params);
        let rate = scaled(&harness.params, LOWER).format_sat_per_vb();
        let request = harness.request(self.wallet.theirs.address(), 50_000 * scale, &rate);
        let unsigned = harness.adapter.build_tx(&request).await.expect("the coin is listed again");
        let tracker = harness.adapter.pending_tracker().expect("the adapter tracks pending sends");
        tracker.discard(&unsigned).await.expect("nothing was sent");
        unsigned.preview.warnings
    }

    async fn bump_of(&self, tx: &Transaction) -> Result<UnsignedTx, ChainError> {
        let bump = self.harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        let txid = TxId::new(self.harness.params.chain, tx.compute_txid().to_string());
        bump.build_bump(&txid, &at(scaled(&self.harness.params, HIGHER))).await
    }

    /// What a server can make of a send it was given, without a key.
    fn forgeries(&self) -> [(&'static str, Transaction); 4] {
        let attacker = self.harness.key(ScriptKind::P2pkh, 66).script_pubkey();
        let more_fee = bitcoin::Amount::from_sat(100 * scale_of(&self.harness.params));
        let mut redirected = self.original.clone();
        redirected.output[0].script_pubkey.clone_from(&attacker);
        redirected.output[CHANGE_VOUT as usize].value -= more_fee;
        let mut emptied = redirected.clone();
        for txout in &mut emptied.output {
            txout.script_pubkey.clone_from(&attacker);
        }
        let mut extended = self.original.clone();
        let change = &mut extended.output[CHANGE_VOUT as usize];
        let taken = change.value / 2;
        change.value -= taken + more_fee;
        extended.output.insert(1, TxOut { value: taken, script_pubkey: attacker });
        let unsigned = without_signatures(&redirected);
        [
            ("another recipient", redirected),
            ("every output", emptied),
            ("an output added", extended),
            ("no signature", unsigned),
        ]
    }
}

fn without_signatures(tx: &Transaction) -> Transaction {
    let mut stripped = tx.clone();
    for txin in &mut stripped.input {
        txin.script_sig = ScriptBuf::new();
        txin.witness = Witness::new();
    }
    stripped
}

fn is_refused_as_unsigned(outcome: &Result<UnsignedTx, ChainError>) -> bool {
    matches!(*outcome, Err(ChainError::InvalidInput { ref detail, .. })
        if detail.contains("no valid signature from this wallet"))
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
async fn bug_a_transaction_the_wallet_never_signed_cannot_be_replaced() {
    for (params, kind) in REPLACEABLE {
        let sent = sent_from(&params, kind).await;
        for (forgery, forged) in sent.forgeries() {
            sent.ledger().mempool(&forged).serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            let outcome = sent.bump_of(&forged).await;
            assert!(
                is_refused_as_unsigned(&outcome),
                "{} {kind:?}: only a server ever wrote this copy of the send with {forgery}, but \
                 the user is asked to sign a replacement for it: {:?}",
                params.chain,
                outcome.map(|unsigned| unsigned.preview)
            );
        }
        sent.ledger().mempool(&sent.original).serve(&sent.harness);
        let replacement = sent.bump_of(&sent.original).await.expect("the wallet signed this one");
        assert_eq!(replacement.preview.to, sent.wallet.theirs.address());
    }
}

/// A server can also claim a block for it and take that back.
#[tokio::test]
async fn bug_a_transaction_the_wallet_never_signed_cannot_be_replaced_after_a_claimed_reorg() {
    for (params, kind) in REPLACEABLE {
        let sent = sent_from(&params, kind).await;
        for (forgery, forged) in sent.forgeries() {
            sent.ledger().confirmed(&forged, TIP).serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            sent.ledger().mempool(&forged).serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            let outcome = sent.bump_of(&forged).await;
            assert!(
                is_refused_as_unsigned(&outcome),
                "{} {kind:?}, {forgery}: {:?}",
                params.chain,
                outcome.map(|unsigned| unsigned.preview)
            );
        }
    }
}

/// Every kind on every chain whose signatures a pass checks.
const CHECKED: [(UtxoParams, ScriptKind); 8] = [
    REPLACEABLE[0],
    REPLACEABLE[1],
    REPLACEABLE[2],
    REPLACEABLE[3],
    REPLACEABLE[4],
    (LITECOIN, ScriptKind::P2wpkh),
    (LITECOIN, ScriptKind::P2shP2wpkh),
    (LITECOIN, ScriptKind::P2pkh),
];

#[tokio::test]
async fn an_unconfirmed_send_of_every_kind_is_recorded_and_its_change_spent() {
    for (params, kind) in CHECKED {
        let sent = sent_from(&params, kind).await;
        let scale = scale_of(&params);
        sent.listing(&sent.original).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        let emitted = sent.harness.drain();
        let records = records(&emitted);
        assert_eq!(records.len(), 1, "{} {kind:?}: {records:?}", params.chain);
        assert_eq!(records[0].txid, sent.signed.txid);
        assert_eq!(records[0].amount, units(PAYMENT_SAT * scale));
        let change = units(change_of(&sent.original));
        assert_eq!(balance_in(&emitted), Some(change), "{} {kind:?}", params.chain);
        let rate = scaled(&params, LOWER).format_sat_per_vb();
        let next = sent.harness.request(sent.wallet.theirs.address(), 50_000 * scale, &rate);
        sent.harness.adapter.build_tx(&next).await.expect("the wallet trusts its own change");
    }
}

fn balance_in(emitted: &[WalletEvent]) -> Option<Amount> {
    balances(emitted).last().map(|(_, _, balance)| *balance)
}

fn names(warnings: &[TxWarning], tx: &Transaction) -> bool {
    let txid = tx.compute_txid().to_string();
    warnings.iter().any(|warning| warning.message.contains(&txid))
}

#[tokio::test]
async fn bug_a_forged_conflict_never_settles_the_real_send_or_adds_a_coin() {
    for (params, kind) in CHECKED {
        let sent = sent_from(&params, kind).await;
        for (forgery, forged) in sent.forgeries() {
            let context = format!("{} {kind:?}, {forgery}", params.chain);
            sent.listing(&sent.original).serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            sent.harness.drain();

            sent.listing(&forged).serve(&sent.harness);
            // The second starts from what the first remembered.
            for pass in ["the first pass", "the second pass"] {
                let progress = sent.harness.sync().await.unwrap();
                assert!(progress.is_history_complete, "{context}: {pass} is never done");
                let emitted = sent.harness.drain();
                assert!(
                    records(&emitted).is_empty(),
                    "{context}: nobody signed the only transaction that conflicts with the send, \
                     but {pass} reported {:?}",
                    records(&emitted)
                );
                assert_eq!(balance_in(&emitted), Some(Amount::ZERO), "{context}: {pass}");
            }
            let rate = scaled(&params, LOWER).format_sat_per_vb();
            let next = sent.harness.request(
                sent.wallet.theirs.address(),
                50_000 * scale_of(&params),
                &rate,
            );
            let built = sent.harness.adapter.build_tx(&next).await;
            assert!(
                matches!(built, Err(ChainError::InsufficientFunds { .. })),
                "{context}: the forged change is no coin, but it funds {built:?}"
            );
        }
        sent.listing(&sent.original).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        sent.bump_of(&sent.original).await.expect("the real send can still be sped up");
    }
}

/// Jelly sees no proof of a block, so the record stays what the server says it is.
#[tokio::test]
async fn bug_a_forged_conflict_claimed_mined_never_settles_the_real_send() {
    for (params, kind) in REPLACEABLE {
        let sent = sent_from(&params, kind).await;
        for (forgery, forged) in sent.forgeries() {
            let context = format!("{} {kind:?}, {forgery}", params.chain);
            sent.listing(&sent.original).serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            sent.harness.drain();

            let txid = forged.compute_txid().to_string();
            for (pass, is_mined) in [true, true, false, false].into_iter().enumerate() {
                if is_mined {
                    sent.ledger().confirmed(&forged, TIP).serve(&sent.harness);
                } else {
                    sent.listing(&forged).serve(&sent.harness);
                }
                sent.harness.sync().await.unwrap();
                let emitted = sent.harness.drain();
                let recorded: Vec<(String, Option<u64>)> = records(&emitted)
                    .into_iter()
                    .map(|record| (record.txid.value().to_owned(), record.height.value()))
                    .collect();
                let expected = (pass == 0).then(|| (txid.clone(), Some(u64::from(TIP))));
                assert_eq!(recorded, Vec::from_iter(expected), "{context}: pass {pass}");
                let is_taken_back = emitted.iter().any(|event| {
                    matches!(*event, WalletEvent::TxDropped(ref dropped) if dropped.value() == txid)
                });
                assert_eq!(is_taken_back, pass == 2, "{context}: pass {pass}");
            }
            let warnings = sent.conflicts_on(&sent.harness).await;
            assert!(names(&warnings, &sent.original), "{context}: {warnings:?}");
            assert!(!names(&warnings, &forged), "{context}: {warnings:?}");
        }
    }
}

/// Checks no signature in a pass, as versions up to 0.5.0 did on every chain.
const UNCHECKED: UtxoParams = UtxoParams { has_fork_id: true, ..BITCOIN };

#[tokio::test]
async fn bug_a_forged_transaction_an_older_version_stored_is_forgotten() {
    let sent = sent(&BITCOIN).await;
    for (forgery, forged) in sent.forgeries() {
        let older = Harness::new(Setup::on(&UNCHECKED));
        older.watch(&[sent.wallet.address()]).await.unwrap();
        sent.listing(&forged).mempool(&sent.original).serve(&older);
        older.sync().await.unwrap();
        let stored = older.records();
        let txid = forged.compute_txid().to_string();
        assert!(stored.iter().any(|record| record.txid.value() == txid), "{stored:?}");

        let upgraded = Harness::over(Setup::on(&BITCOIN), Arc::clone(&older.cursors));
        upgraded.watch(&[sent.wallet.address()]).await.unwrap();
        sent.listing(&forged).serve(&upgraded);
        for pass in ["the first pass", "the second pass"] {
            upgraded.sync().await.unwrap();
            let emitted = upgraded.drain();
            assert!(
                records(&emitted).is_empty(),
                "{forgery}: a failed check settles neither row, but {pass} reported {:?}",
                records(&emitted)
            );
            assert_eq!(balance_in(&emitted), Some(Amount::ZERO), "{forgery}: {pass}");
        }
        let warnings = sent.conflicts_on(&upgraded).await;
        assert!(names(&warnings, &sent.original), "{forgery}: {warnings:?}");
        assert!(!names(&warnings, &forged), "{forgery}: {warnings:?}");
    }
}

/// The address the forged change pays is never read again, so only another address's history
/// shows that the wallet didn't sign it.
#[tokio::test]
async fn bug_a_forged_change_an_older_version_stored_leaves_an_address_the_server_refuses() {
    let older = Harness::new(Setup::on(&UNCHECKED));
    let [ours, other, theirs] = [1, 3, 2].map(|seed| older.key(ScriptKind::P2wpkh, seed));
    let funding = tx_paying(&[(theirs.script_pubkey(), 510_000)]);
    let payment = tx_spending(&funding, 0, &[(ours.script_pubkey(), FUNDING_SAT)]);
    let outputs = [(theirs.script_pubkey(), PAYMENT_SAT), (other.script_pubkey(), 390_000)];
    let forged = tx_spending(&payment, 0, &outputs);
    let keys = [&ours, &other];
    let ledger = ScriptLedger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT, &[&ours])
        .pending(&forged, &keys)
        .unspent(&forged, CHANGE_VOUT, 0);
    let addresses = [(7, &ours), (8, &other)].map(|(id, key)| watched(&BITCOIN, id, key.address()));
    ledger.serve(&older, &keys);
    older.watch(&addresses).await.unwrap();
    older.sync().await.unwrap();
    let bitcoin = AssetId::Native(BITCOIN.chain);
    assert!(balances(&older.drain()).contains(&(8, bitcoin, units(390_000))));

    let upgraded = Harness::over(Setup::on(&BITCOIN), Arc::clone(&older.cursors));
    ledger.serve(&upgraded, &keys);
    let listed = format!(
        r#"[{{"tx_hash":"{}","height":{MINED_AT}}},{{"tx_hash":"{}","height":0}}]"#,
        payment.compute_txid(),
        forged.compute_txid()
    );
    upgraded.chain.server.always(
        Method::GetHistory,
        Answer::Keyed(BTreeMap::from([
            (script_hash(&ours.script_pubkey()), listed),
            (script_hash(&other.script_pubkey()), REFUSED_HISTORY.to_owned()),
        ])),
    );
    upgraded.watch(&addresses).await.unwrap();
    for pass in ["the first pass", "the second pass"] {
        upgraded.sync().await.unwrap();
        let emitted = upgraded.drain();
        assert!(records(&emitted).is_empty(), "{pass}: {:?}", records(&emitted));
        assert_eq!(
            balances(&emitted),
            [(7, bitcoin, Amount::ZERO), (8, bitcoin, Amount::ZERO)],
            "{pass}"
        );
    }
}

#[tokio::test]
async fn bug_a_real_send_served_with_a_damaged_witness_waits_for_a_server_that_has_the_right_one() {
    let sent = sent(&BITCOIN).await;
    let damaged = without_signatures(&sent.original);
    assert_eq!(damaged.compute_txid(), sent.original.compute_txid());
    sent.listing(&damaged).serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let emitted = sent.harness.drain();
    assert!(records(&emitted).is_empty(), "{:?}", records(&emitted));
    assert_eq!(balance_in(&emitted), Some(Amount::ZERO));

    sent.listing(&sent.original).serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let emitted = sent.harness.drain();
    let recorded: Vec<TxId> = records(&emitted).into_iter().map(|record| record.txid).collect();
    assert_eq!(recorded, vec![sent.signed.txid.clone()]);
    assert_eq!(balance_in(&emitted), Some(units(change_of(&sent.original))));
}

/// A pass had read the send with its signature, so a later copy without one says nothing.
#[tokio::test]
async fn bug_a_damaged_witness_never_makes_the_wallet_forget_a_pending_send() {
    for kind in [ScriptKind::P2tr, ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh] {
        for is_restarted in [false, true] {
            let context = format!("{kind:?}, restarted: {is_restarted}");
            let sent = sent_from(&BITCOIN, kind).await;
            let mut damaged = sent.original.clone();
            damaged.input[0].witness = Witness::new();
            sent.listing(&sent.original).serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            // Either way the session no longer holds the good copy.
            let restarted;
            let harness = if is_restarted {
                let cursors = Arc::clone(&sent.harness.cursors);
                restarted = Harness::over(Setup::on(&BITCOIN), cursors);
                restarted.watch(&[sent.wallet.address()]).await.unwrap();
                &restarted
            } else {
                sent.wallet.ledger().serve(&sent.harness);
                sent.harness.sync().await.unwrap();
                &sent.harness
            };
            harness.drain();

            sent.listing(&damaged).serve(harness);
            for _ in 0..2 {
                assert!(harness.sync().await.unwrap().is_history_complete, "{context}");
                let emitted = harness.drain();
                assert!(records(&emitted).is_empty(), "{context}: {:?}", records(&emitted));
                let change = units(change_of(&sent.original));
                assert_eq!(balance_in(&emitted), Some(change), "{context}");
            }
            let warnings = sent.conflicts_on(harness).await;
            assert!(names(&warnings, &sent.original), "{context}: {warnings:?}");

            let outputs = [(sent.wallet.theirs.script_pubkey(), FUNDING_SAT - 9_000)];
            let rival = sent.wallet.spending(&sent.wallet.payment, 0, &outputs);
            sent.ledger().confirmed(&rival, TIP).serve(harness);
            harness.sync().await.unwrap();
            let ended = outcomes_of(harness, sent.signed.txid.value());
            assert_eq!(ended, [TxOutcome::Replaced], "{context}");
        }
    }
}

/// No pass has read the send yet, so only its claim says that it is the wallet's.
#[tokio::test]
async fn bug_a_damaged_witness_never_frees_the_coin_of_a_send_just_made() {
    for kind in [ScriptKind::P2tr, ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh] {
        let sent = sent_from(&BITCOIN, kind).await;
        let mut damaged = sent.original.clone();
        damaged.input[0].witness = Witness::new();
        sent.listing(&damaged).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        sent.wallet.ledger().serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, "4");
        let next = sent.harness.adapter.build_tx(&request).await;
        assert!(matches!(next, Err(ChainError::InsufficientFunds { .. })), "{kind:?}: {next:?}");

        sent.listing(&sent.original).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        sent.harness.adapter.build_tx(&request).await.expect("the change is there");
        assert!(
            claimed(&sent.harness.adapter)
                .iter()
                .all(|coin| { coin.txid == sent.original.compute_txid() })
        );
    }
}

/// The first server to list the mined replacement damaged its witness.
#[tokio::test]
async fn bug_a_damaged_witness_of_a_mined_replacement_never_leaves_the_original_pending() {
    for is_restarted in [false, true] {
        let sent = sent(&BITCOIN).await;
        sent.listing(&sent.original).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        sent.harness.drain();
        let outputs = [
            (sent.wallet.theirs.script_pubkey(), PAYMENT_SAT),
            (sent.wallet.ours.script_pubkey(), 395_000),
        ];
        let replacement = sent.wallet.spending(&sent.wallet.payment, 0, &outputs);
        let mined = |tx: &Transaction| {
            sent.ledger().confirmed(tx, TIP).unspent(tx, CHANGE_VOUT, 395_000, TIP)
        };
        mined(&without_signatures(&replacement)).serve(&sent.harness);
        for _ in 0..2 {
            sent.harness.sync().await.unwrap();
            assert_eq!(outcomes_of(&sent.harness, sent.signed.txid.value()), []);
        }

        let restarted;
        let harness = if is_restarted {
            let cursors = Arc::clone(&sent.harness.cursors);
            restarted = Harness::over(Setup::on(&BITCOIN), cursors);
            restarted.watch(&[sent.wallet.address()]).await.unwrap();
            &restarted
        } else {
            &sent.harness
        };
        mined(&replacement).serve(harness);
        let mut ended = Vec::new();
        for _ in 0..2 {
            harness.sync().await.unwrap();
            ended.extend(outcomes_of(harness, sent.signed.txid.value()));
        }
        assert_eq!(ended, [TxOutcome::Replaced], "restarted: {is_restarted}");
    }
}

/// A txid doesn't commit to a witness, so any server can serve the real one with another.
#[tokio::test]
async fn bug_a_real_send_served_with_a_damaged_witness_cannot_be_replaced() {
    for kind in [ScriptKind::P2tr, ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh] {
        let sent = sent_from(&BITCOIN, kind).await;
        let mut cleared = sent.original.clone();
        cleared.input[0].witness = Witness::new();
        let mut padded = sent.original.clone();
        padded.input[0].witness.push(vec![0; 100_000]);
        for copy in [cleared, padded] {
            assert_eq!(copy.compute_txid(), sent.original.compute_txid());
            sent.ledger().mempool(&copy).serve(&sent.harness);
            let outcome = sent.bump_of(&copy).await;
            assert!(
                is_refused_as_unsigned(&outcome),
                "{kind:?}: the size and rate of the original come from this witness: {:?}",
                outcome.map(|unsigned| unsigned.preview.fee)
            );
        }
        sent.ledger().mempool(&sent.original).serve(&sent.harness);
        sent.bump_of(&sent.original).await.expect("another server has the right witness");
    }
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

/// BIP-125 rule 2 limits only the inputs a replacement adds.
#[tokio::test]
async fn an_original_that_spends_an_unconfirmed_coin_can_be_replaced() {
    let sent = sent(&BITCOIN).await;
    sent.listing(&sent.original).serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, RATE);
    let second = sent.sign(&sent.harness.adapter.build_tx(&request).await.unwrap());
    let second = decode(second.raw.as_bytes());
    let change = OutPoint { txid: sent.original.compute_txid(), vout: CHANGE_VOUT };
    assert_eq!(second.input[0].previous_output, change);
    sent.ledger()
        .mempool(&sent.original)
        .mempool(&second)
        .unconfirmed(&second, CHANGE_VOUT, change_of(&second))
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let replacement = payload(&sent.bump_of(&second).await.unwrap());
    assert_eq!(replacement.tx.input.len(), 1);
    assert_eq!(replacement.tx.input[0].previous_output, change);
    assert_eq!(replacement.tx.output[0], second.output[0]);
}

#[tokio::test]
async fn a_transfer_of_everything_to_oneself_shrinks_and_stays_a_transfer() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
    let ours = wallet.ours.address();
    let everything = drain(&BITCOIN, ours, FeeSelection::Rate { rate: RATE.to_owned() });
    let unsigned = harness.adapter.build_tx(&everything).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let original = decode(signed.raw.as_bytes());
    let listing = |tx: &Transaction| {
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(tx)
            .unconfirmed(tx, 0, tx.output[0].value.to_sat())
    };
    listing(&original).serve(&harness);
    harness.sync().await.unwrap();
    harness.drain();

    let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
    let unsigned = bump.build_bump(&signed.txid, &at(HIGHER)).await.unwrap();
    let replaced = ReplacedTx { txid: signed.txid.clone(), is_canceled: false };
    assert_eq!(unsigned.replaces.as_ref(), Some(&replaced), "though it pays the wallet itself");
    assert_eq!(unsigned.preview.to, ours);
    let replacement = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let replacement = decode(replacement.raw.as_bytes());
    assert_eq!(replacement.output.len(), 1);
    assert!(replacement.output[0].value < original.output[0].value);

    listing(&replacement).serve(&harness);
    harness.sync().await.unwrap();
    let recorded: Vec<(String, TxDirection, TxOutcome)> = harness
        .records()
        .into_iter()
        .map(|record| (record.txid.value().to_owned(), record.direction, record.outcome))
        .collect();
    let transfer = TxDirection::SelfTransfer;
    assert_eq!(
        recorded,
        [
            (replacement.compute_txid().to_string(), transfer, TxOutcome::Success),
            (signed.txid.value().to_owned(), transfer, TxOutcome::Replaced),
        ]
    );
}

/// The fee and the virtual size a node counts.
fn priced(tx: &Transaction, spent: u64) -> (u64, u64) {
    let paid: u64 = tx.output.iter().map(|txout| txout.value.to_sat()).sum();
    (spent - paid, tx.weight().to_vbytes_ceil())
}

/// BIP-125 rules 3 and 4, and Bitcoin Core's own rule that the rate has to rise.
#[tokio::test]
async fn a_signed_replacement_of_every_kind_meets_the_nodes_rules() {
    for (params, kind) in REPLACEABLE {
        let scale = scale_of(&params);
        let coin = FUNDING_SAT * scale;
        for has_change in [true, false] {
            let (harness, wallet) = synced(Setup::on(&params), kind, &[coin]).await;
            harness.serve(Method::EstimateFee, "0.00001");
            let rate = scaled(&params, LOWER).format_sat_per_vb();
            let to = wallet.theirs.address();
            let request = if has_change {
                harness.request(to, PAYMENT_SAT * scale, &rate)
            } else {
                drain(&params, to, FeeSelection::Rate { rate })
            };
            let sign = |unsigned: &UnsignedTx| {
                let signed = harness.adapter.sign_tx(unsigned, &[wallet.ours.material()]).unwrap();
                decode(signed.raw.as_bytes())
            };
            let original = sign(&harness.adapter.build_tx(&request).await.unwrap());
            let elsewhere = tx_paying(&[(wallet.theirs.script_pubkey(), coin + 5_000)]);
            let more = tx_spending(&elsewhere, 0, &[(wallet.ours.script_pubkey(), coin)]);
            Ledger::new()
                .known(&wallet.funding)
                .known(&elsewhere)
                .confirmed(&wallet.payment, MINED_AT)
                .mempool(&original)
                .confirmed(&more, MINED_LATER)
                .unspent(&more, 0, coin, MINED_LATER)
                .serve(&harness);
            harness.sync().await.unwrap();

            let bump = harness.adapter.fee_bump().expect("both chains replace");
            let txid = TxId::new(params.chain, original.compute_txid().to_string());
            let lowest = quoted_rate(&bump.quote_bump(&txid, &FeeSelection::NORMAL).await.unwrap());
            let (old_fee, old_vsize) = priced(&original, coin);
            for rate in [lowest, FeeRate::from_sat_per_kwu(lowest.sat_per_kwu() * 10)] {
                let unsigned = bump.build_bump(&txid, &at(rate)).await.unwrap();
                let replacement = sign(&unsigned);
                harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
                let inputs = u64::try_from(replacement.input.len()).unwrap();
                assert_eq!(inputs, if has_change { 1 } else { 2 }, "{kind:?}");
                let (fee, vsize) = priced(&replacement, coin * inputs);
                let step = params.incremental_relay_fee.sat_per_kwu() * 4;
                assert!(fee * 1000 >= old_fee * 1000 + vsize * step, "{kind:?}: {fee}");
                assert!(fee * old_vsize > old_fee * vsize, "{kind:?}: {fee} over {vsize}");
            }
        }
    }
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
    let (old_fee, _) = priced(&original, FUNDING_SAT);
    let paid = replacement.preview.fee;
    assert!(
        paid >= units(old_fee + 141),
        "a node that adds 1 sat/vB for each replacement wants {}, not {paid}",
        old_fee + 141
    );
}

#[tokio::test]
async fn bug_a_replacement_at_a_level_adds_what_nodes_before_core_29_1_ask_for() {
    let sent = sent(&BITCOIN).await;
    sent.harness.clock.advance(Duration::from_secs(60));
    sent.harness.serve(
        Method::MempoolInfo,
        r#"{"mempoolminfee":0.000001,"minrelaytxfee":0.000001,"incrementalrelayfee":0.000001}"#,
    );
    sent.harness.serve(Method::EstimateFee, "0.00001");
    let quote = sent.quote(&FeeSelection::NORMAL).await.unwrap();
    let old_fee = payload(&sent.unsigned).fee;
    let least = old_fee.checked_add(units(141)).unwrap();
    assert!(quote.fee >= least, "{} adds less than 1 sat/vB to {old_fee}", quote.fee);
    assert!(quote.levels.iter().all(|row| row.fee >= least), "{:?}", quote.levels);

    // This server's node takes less, so the user can still choose it.
    let least = FeeSelection::Rate { rate: "4.2".to_owned() };
    assert!(sent.quote(&least).await.unwrap().fee < quote.fee);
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
    let mut settled = without_signatures(&sent.original);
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
    let child = sent.wallet.spending(
        &sent.original,
        CHANGE_VOUT,
        &[(stranger.script_pubkey(), change - child_fee)],
    );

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
async fn bug_a_replacement_pays_for_a_payment_no_pass_has_seen() {
    let sent = sent(&BITCOIN).await;
    sent.listing(&sent.original).serve(&sent.harness);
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

#[tokio::test]
async fn bug_a_bump_also_pays_for_the_slower_transaction_it_waits_on() {
    let sent = sent(&BITCOIN).await;
    let ledger = sent.listing(&sent.original);
    ledger.serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let adapter = &sent.harness.adapter;
    let request = sent.harness.request(sent.wallet.theirs.address(), 50_000, "10");
    let later = adapter.build_tx(&request).await.unwrap();
    let signed = sent.sign(&later);
    let tx = decode(signed.raw.as_bytes());
    ledger.mempool(&tx).serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let bump = adapter.fee_bump().expect("the adapter can replace a transaction");
    let rate = FeeRate::from_sat_per_kwu(7_500);
    let serve = || {
        sent.harness.queue_transactions(from_ref(&tx));
        sent.harness.queue_transactions(from_ref(&sent.original));
    };
    serve();
    let quote = bump.quote_bump(&signed.txid, &at(rate)).await.unwrap();
    serve();
    let replacement = bump.build_bump(&signed.txid, &at(rate)).await.unwrap();
    let paid = replacement.preview.fee;
    assert_eq!(quote.fee, paid);
    let both = paid.checked_add(payload(&sent.unsigned).fee).unwrap();
    assert_eq!(both, units(30 * (141 + 141)), "both transactions together pay the rate");
    let lift = units(30 * 141 - 4 * 141);
    let note = format!(
        "This includes {} for an earlier unconfirmed transaction that it waits for, so that both \
         confirm at the rate you chose.",
        BITCOIN.chain.format_amount(lift)
    );
    let warnings = &replacement.preview.warnings;
    assert!(warnings.iter().any(|warning| warning.message == note), "{warnings:?}");
}

/// The wallet's later payment paid a large fee, and the bump has to outbid it. That says nothing about
/// what the earlier transaction should pay.
#[tokio::test]
async fn bug_a_dear_descendant_never_sets_the_rate_an_ancestor_is_lifted_to() {
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT]);
    let pay = |change| {
        [(wallet.theirs.script_pubkey(), PAYMENT_SAT), (wallet.ours.script_pubkey(), change)]
    };
    let ancestor = wallet.spending(&wallet.payment, 0, &pay(399_700));
    let send = wallet.spending(&ancestor, CHANGE_VOUT, &pay(299_100));
    let later = wallet.spending(&send, CHANGE_VOUT, &pay(169_100));
    let txid = TxId::new(BITCOIN.chain, send.compute_txid().to_string());
    let fee = FeeSelection::Level { level: FeeLevel::Normal };
    let mined = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    let waiting = || mined().mempool(&ancestor).mempool(&send);
    let mut lifts = Vec::new();
    for (ledger, evicted) in [
        (waiting().unconfirmed(&send, CHANGE_VOUT, 299_100), 600),
        (waiting().mempool(&later).unconfirmed(&later, CHANGE_VOUT, 169_100), 30_600),
    ] {
        let harness = Harness::new(Setup::on(&BITCOIN));
        harness.watch(&[wallet.address()]).await.unwrap();
        ledger.serve(&harness);
        harness.sync().await.unwrap();
        let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        let quoted = bump.quote_bump(&txid, &fee).await.unwrap().fee;
        let review = bump.build_bump(&txid, &fee).await.unwrap().preview;
        assert_eq!(review.fee, quoted);
        assert!(units(evicted) < quoted && quoted < units(evicted + 1_000), "{quoted}");
        let warnings = review.warnings.into_iter().map(|warning| warning.message);
        lifts.extend(warnings.filter(|message| message.contains("earlier unconfirmed")));
    }
    assert_eq!(lifts.len(), 2);
    assert_eq!(lifts[0], lifts[1]);
}

/// What a server can list on top of a send without the recipient's key.
fn made_up_descendants(sent: &Sent) -> Vec<(&'static str, Vec<Transaction>)> {
    let scale = scale_of(&sent.harness.params);
    let ours = sent.wallet.ours.script_pubkey();
    let attacker = sent.harness.key(kind_of(&sent.harness.params), 66);
    let on_the_send =
        |vout, value| vec![tx_spending(&sent.original, vout, &[(ours.clone(), value * scale)])];
    let first =
        tx_spending(&sent.original, 0, &[(attacker.script_pubkey(), PAYMENT_SAT * scale - 1)]);
    let second = signed_by(
        &sent.harness.params,
        &[&attacker],
        &[&first],
        tx_spending(&first, 0, &[(ours.clone(), 1_000 * scale)]),
    );
    vec![
        ("a large fee", on_the_send(0, 1_000)),
        ("outputs worth more than its input", on_the_send(0, 2 * PAYMENT_SAT)),
        ("an output the send doesn't have", on_the_send(7, 1_000)),
        ("a second one that its own key signed", vec![first, second]),
    ]
}

impl Sent {
    async fn sped_up_on(&self, harness: &Harness) -> Result<(Amount, UnsignedTx), ChainError> {
        let bump = harness.adapter.fee_bump().expect("the adapter can replace a transaction");
        let fee = at(scaled(&harness.params, HIGHER));
        let quote = bump.quote_bump(&self.signed.txid, &fee).await?;
        let unsigned = bump.build_bump(&self.signed.txid, &fee).await?;
        let tracker = harness.adapter.pending_tracker().expect("the adapter tracks pending sends");
        tracker.discard(&unsigned).await?;
        Ok((quote.fee, unsigned))
    }
}

#[tokio::test]
async fn bug_a_descendant_nobody_signed_never_raises_or_blocks_a_replacement() {
    for (params, kind) in [(BITCOIN, ScriptKind::P2wpkh), (DOGECOIN, ScriptKind::P2pkh)] {
        let sent = sent_from(&params, kind).await;
        sent.listing(&sent.original).serve(&sent.harness);
        sent.harness.sync().await.unwrap();
        let alone = sent.sped_up_on(&sent.harness).await.unwrap().1.preview;
        for (forgery, descendants) in made_up_descendants(&sent) {
            let ledger = descendants.iter().fold(sent.listing(&sent.original), Ledger::mempool);
            ledger.serve(&sent.harness);
            sent.harness.sync().await.unwrap();
            // Has only the cursor to go by.
            let restarted = Harness::over(Setup::on(&params), Arc::clone(&sent.harness.cursors));
            ledger.serve(&restarted);
            restarted.watch(&[sent.wallet.address()]).await.unwrap();
            for (moment, harness) in
                [("after a pass", &sent.harness), ("before the first pass", &restarted)]
            {
                let outcome = sent.sped_up_on(harness).await;
                let context = format!("{} {moment}, {forgery}", params.chain);
                let (quoted, unsigned) = outcome
                    .unwrap_or_else(|error| panic!("{context}: it blocks the bump: {error}"));
                assert_eq!(unsigned.preview.fee, alone.fee, "{context}: it raises the fee");
                assert_eq!(quoted, alone.fee, "{context}: it raises the quote");
                assert_eq!(unsigned.preview.warnings, alone.warnings, "{context}");
            }
        }
    }
}

/// The child claims a large fee. An older version stored it, and no server lists it any more.
#[tokio::test]
async fn bug_a_forged_descendant_an_older_version_stored_never_raises_a_replacement() {
    let sent = sent(&BITCOIN).await;
    let ours = sent.wallet.ours.script_pubkey();
    let forged = tx_spending(&sent.original, CHANGE_VOUT, &[(ours, 1_000)]);
    let mut reviews = Vec::new();
    for has_forged in [false, true] {
        let older = Harness::new(Setup::on(&UNCHECKED));
        older.watch(&[sent.wallet.address()]).await.unwrap();
        let listed = sent.listing(&sent.original);
        if has_forged { listed.mempool(&forged) } else { listed }.serve(&older);
        older.sync().await.unwrap();

        let upgraded = Harness::over(Setup::on(&BITCOIN), Arc::clone(&older.cursors));
        upgraded.watch(&[sent.wallet.address()]).await.unwrap();
        sent.listing(&sent.original).serve(&upgraded);
        for moment in ["before the first pass", "after it"] {
            let (quoted, unsigned) = sent.sped_up_on(&upgraded).await.expect(moment);
            reviews.push((quoted, unsigned.preview.fee, unsigned.preview.warnings));
            upgraded.sync().await.unwrap();
        }
    }
    let (without, with) = reviews.split_at(2);
    assert_eq!(with, without);
}

/// An older version stored three made-up spends of the first of two coins, which nobody lists now.
#[tokio::test]
async fn spends_the_wallet_gave_up_hold_no_coin_and_share_one_warning() {
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT, 300_000]);
    let older = Harness::new(Setup::on(&UNCHECKED));
    older.watch(&[wallet.address()]).await.unwrap();
    let made_up = [1_000, 2_000, 3_000]
        .map(|value| tx_spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), value)]));
    made_up.iter().fold(wallet.ledger(), Ledger::mempool).serve(&older);
    older.sync().await.unwrap();

    let upgraded = Harness::over(Setup::on(&BITCOIN), Arc::clone(&older.cursors));
    upgraded.watch(&[wallet.address()]).await.unwrap();
    wallet.ledger().serve(&upgraded);
    let tracker = upgraded.adapter.pending_tracker().expect("the adapter tracks sends");
    for passed in 0..=6 {
        upgraded.chain.tip(TIP + passed, BLOCK_UNIX_SECONDS);
        upgraded.sync().await.unwrap();
        let everything = drain(&BITCOIN, wallet.theirs.address(), at(LOWER));
        let review = upgraded.adapter.build_tx(&everything).await.unwrap();
        tracker.discard(&review).await.unwrap();
        let preview = review.preview;
        let spent = preview.amount.checked_add(preview.fee).unwrap();
        let [warning] = preview.warnings.as_slice() else { panic!("{:?}", preview.warnings) };
        if passed < 6 {
            assert_eq!(spent, units(300_000), "{passed}");
            assert!(warning.message.contains("This leaves out 0.005 BTC"), "{warning:?}");
        } else {
            assert_eq!(spent, units(FUNDING_SAT + 300_000), "{passed}");
            assert_eq!(warning.kind, TxWarningKind::Replacement);
            assert!(warning.message.contains("shows 3 earlier transactions"), "{warning:?}");
        }
    }
}

/// The fee of a payment being sped up has to come from another coin, which a payment that no server
/// has any more spends too.
#[tokio::test]
async fn a_speed_up_says_when_it_takes_the_coin_of_a_payment_the_wallet_gave_up() {
    for params in [BITCOIN, LITECOIN] {
        let wallet = Wallet::new(&params, ScriptKind::P2wpkh, &[FUNDING_SAT, 300_000]);
        let older = Harness::new(Setup::on(&UtxoParams { has_fork_id: true, ..params }));
        older.watch(&[wallet.address()]).await.unwrap();
        let dropped =
            wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 499_000)]);
        wallet.ledger().mempool(&dropped).serve(&older);
        older.sync().await.unwrap();

        let upgraded = Harness::over(Setup::on(&params), Arc::clone(&older.cursors));
        upgraded.watch(&[wallet.address()]).await.unwrap();
        let outputs =
            [(wallet.theirs.script_pubkey(), 290_000), (wallet.ours.script_pubkey(), 5_000)];
        let slow = wallet.spending(&wallet.payment, 1, &outputs);
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .unspent(&wallet.payment, 0, FUNDING_SAT, MINED_AT)
            .mempool(&slow)
            .unconfirmed(&slow, CHANGE_VOUT, 5_000)
            .serve(&upgraded);
        for passed in 0..=6 {
            upgraded.chain.tip(TIP + passed, BLOCK_UNIX_SECONDS);
            upgraded.sync().await.unwrap();
        }
        let bump = upgraded.adapter.fee_bump().expect("both chains have a way");
        let txid = TxId::new(params.chain, slow.compute_txid().to_string());
        let rate = at(FeeRate::from_sat_per_kwu(50_000));
        let review = bump.build_bump(&txid, &rate).await.unwrap();
        let spent = payload(&review).tx.input;
        let coin = OutPoint { txid: wallet.payment.compute_txid(), vout: 0 };
        assert!(spent.iter().any(|txin| txin.previous_output == coin), "{}", params.chain);
        let warnings = &review.preview.warnings;
        assert!(names(warnings, &dropped), "{}: {warnings:?}", params.chain);
    }
}

#[tokio::test]
async fn a_replacement_pays_for_what_the_recipient_really_spent() {
    for kind in [ScriptKind::P2tr, ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh, ScriptKind::P2pkh] {
        let recipient = test_key(&BITCOIN, kind, 9);
        let sent = sent_to(&BITCOIN, ScriptKind::P2wpkh, recipient.address()).await;
        let outputs = [
            (sent.wallet.ours.script_pubkey(), 60_000),
            (recipient.script_pubkey(), PAYMENT_SAT - 60_000 - 5_000),
        ];
        let unsigned = tx_spending(&sent.original, 0, &outputs);
        let returned = signed_by(&BITCOIN, &[&recipient], &[&sent.original], unsigned);
        let outputs = [(recipient.script_pubkey(), 56_000)];
        let later = sent.wallet.spending(&returned, 0, &outputs);
        sent.listing(&sent.original).mempool(&returned).mempool(&later).serve(&sent.harness);
        sent.harness.sync().await.unwrap();

        let (_, unsigned) = sent.sped_up_on(&sent.harness).await.unwrap();
        let evicted = units(5_000 + 4_000).checked_add(payload(&sent.unsigned).fee).unwrap();
        let paid = unsigned.preview.fee;
        assert!(paid > evicted, "{kind:?}: {paid} doesn't outbid the {evicted} it evicts");
        let warnings = &unsigned.preview.warnings;
        assert!(
            warnings.iter().any(|warning| warning.message.contains("also cancels 2 later")),
            "{kind:?}: {warnings:?}"
        );
    }
}

/// With a server that lists a coin nobody has, a recipient can sign a child that claims any fee.
/// At a custom rate only the fee ceiling limits it, so the review has to say what is wrong.
#[tokio::test]
async fn a_bump_that_the_recipient_made_dear_says_so() {
    let recipient = test_key(&BITCOIN, ScriptKind::P2wpkh, 9);
    let sent = sent_to(&BITCOIN, ScriptKind::P2wpkh, recipient.address()).await;
    let made_up = tx_paying(&[(recipient.script_pubkey(), 200_000)]);
    let spent = [&sent.original, &made_up].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
    let outputs = [(sent.wallet.ours.script_pubkey(), PAYMENT_SAT)];
    let child = signed_by(
        &BITCOIN,
        &[&recipient],
        &[&sent.original, &made_up],
        tx_spending_each(&spent, &outputs),
    );
    sent.listing(&sent.original).known(&made_up).mempool(&child).serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let (_, unsigned) = sent.sped_up_on(&sent.harness).await.unwrap();
    assert!(unsigned.preview.fee > units(200_000), "{}", unsigned.preview.fee);
    let warnings = &unsigned.preview.warnings;
    for part in ["far above the fast rate", "also cancels a later"] {
        assert!(warnings.iter().any(|warning| warning.message.contains(part)), "{warnings:?}");
    }
}

/// The same child, whose fee a level would otherwise pay without a question.
#[tokio::test]
async fn bug_a_fee_level_never_outbids_whatever_a_recipient_claims_to_have_paid() {
    // Some 1,430 sat/vB of the send's 141 vbytes and then 1,570, and on Dogecoin some 89,000 of its
    // 225 and then 111,000, where the normal rate is 1,000.
    for (params, claimed, is_refused) in [
        (&BITCOIN, 200_000, false),
        (&BITCOIN, 220_000, true),
        (&DOGECOIN, 20_000_000, false),
        (&DOGECOIN, 25_000_000, true),
    ] {
        let recipient = test_key(params, kind_of(params), 9);
        let sent = sent_to(params, kind_of(params), recipient.address()).await;
        let made_up = tx_paying(&[(recipient.script_pubkey(), claimed)]);
        let spent =
            [&sent.original, &made_up].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
        let outputs = [(sent.wallet.ours.script_pubkey(), PAYMENT_SAT * scale_of(params))];
        let child = signed_by(
            params,
            &[&recipient],
            &[&sent.original, &made_up],
            tx_spending_each(&spent, &outputs),
        );
        sent.listing(&sent.original).known(&made_up).mempool(&child).serve(&sent.harness);
        sent.harness.sync().await.unwrap();

        let bump = sent.harness.adapter.fee_bump().expect("the adapter can replace one");
        for &level in params.fee_levels() {
            let fee = FeeSelection::Level { level };
            let quoted = bump.quote_bump(&sent.signed.txid, &fee).await.map(|quote| quote.fee);
            let built = bump.build_bump(&sent.signed.txid, &fee).await;
            let built = built.map(|unsigned| unsigned.preview.fee);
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
        let (quoted, unsigned) = sent.sped_up_on(&sent.harness).await.unwrap();
        assert_eq!(quoted, unsigned.preview.fee);
        let custom = at(scaled(params, HIGHER));
        let quote = bump.quote_bump(&sent.signed.txid, &custom).await.unwrap();
        assert_eq!(quote.levels.is_empty(), is_refused, "{:?}", quote.levels);
    }
}

/// Jelly has no way to judge what a script like this accepts.
#[tokio::test]
async fn bug_a_recipient_with_another_kind_of_script_never_blocks_a_replacement() {
    let vault = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
    let address = BITCOIN.address_of(&vault).unwrap();
    let sent = sent_to(&BITCOIN, ScriptKind::P2wpkh, &address).await;
    sent.listing(&sent.original).serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let alone = sent.sped_up_on(&sent.harness).await.unwrap().1.preview.fee;
    let mut returned = tx_spending(&sent.original, 0, &[(sent.wallet.ours.script_pubkey(), 1_000)]);
    returned.input[0].witness.push([0x51]);
    sent.listing(&sent.original).mempool(&returned).serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let (_, unsigned) = sent.sped_up_on(&sent.harness).await.unwrap();
    assert_eq!(unsigned.preview.fee, alone);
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
    let added = OutPoint { txid: extra.compute_txid(), vout: 0 };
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
    let later = sent.wallet.spending(
        &sent.original,
        CHANGE_VOUT,
        &[(stranger.script_pubkey(), change - 5_000)],
    );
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
    let kept = change_of(&sent.original) - 1_000;
    let later =
        sent.wallet.spending(&sent.original, CHANGE_VOUT, &[(stranger.script_pubkey(), kept)]);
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
        .pending(&original, &[&ours, &change])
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
    assert_eq!(outputs[1], original.output[1], "the stranger is paid the same");
    let kept = units(outputs[0].value.to_sat());
    assert_eq!(outputs[0].script_pubkey, change.script_pubkey());
    assert_eq!(kept.checked_add(replacement.preview.fee), Some(units(490_000)));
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
        &[&sent.wallet.payment, &funding].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 }),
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

/// Another wallet on the same seed can pay several people at once, or send its change to an
/// address this one never derived.
#[tokio::test]
async fn bug_a_replacement_never_keeps_an_output_its_review_leaves_out() {
    let sent = sent(&BITCOIN).await;
    let theirs = sent.wallet.theirs.script_pubkey();
    let ours = sent.wallet.ours.script_pubkey();
    let unknown = sent.harness.key(ScriptKind::P2wpkh, 9).script_pubkey();
    let batch = [(theirs.clone(), 100_000), (unknown.clone(), 390_000), (ours, 9_000)];
    let unknown_change_first = [(unknown.clone(), 399_000), (theirs.clone(), 100_000)];
    let unknown_change_last = [(theirs, 100_000), (unknown, 399_000)];
    for outputs in [&batch[..], &unknown_change_first, &unknown_change_last] {
        let signed = sent.wallet.spending(&sent.wallet.payment, 0, outputs);
        sent.ledger().mempool(&signed).serve(&sent.harness);
        let outcome = sent.bump_of(&signed).await;
        assert!(
            matches!(outcome, Err(ChainError::InvalidInput { ref detail, .. })
                if detail.contains("has an output Jelly does not recognize")),
            "the replacement pays {outputs:?}, but the user is asked to approve only {:?}",
            outcome.map(|unsigned| (unsigned.preview.to, unsigned.preview.amount))
        );
    }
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

#[tokio::test]
async fn bug_a_replacement_is_final_for_a_server_one_block_behind_the_last_pass() {
    let sent = sent(&BITCOIN).await;
    sent.harness.chain.tip(TIP - 1, BLOCK_UNIX_SECONDS);
    let replacement = sent.bump(HIGHER).await.unwrap();
    assert_eq!(payload(&replacement).tx.lock_time.to_consensus_u32(), TIP - 1);
}
