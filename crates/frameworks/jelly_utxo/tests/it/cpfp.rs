use bitcoin::hashes::Hash as _;
use bitcoin::{OutPoint, ScriptBuf, Transaction, WScriptHash, Witness};
use jelly_core::{
    Amount, ChainAdapter as _, ChainError, FeeRate, FeeSelection, ScriptKind, SignedTx, TxId,
    TxWarningKind, UnsignedTx,
};
use jelly_utxo::test_util::{MINED_AT, signed_by, tx_paying, tx_spending, tx_spending_each, units};

use crate::common::{
    CHANGE_VOUT, Harness, LITECOIN, Ledger, Setup, Wallet, at, decode, drain, payload, quoted_rate,
    synced,
};

const FUNDING_SAT: u64 = 500_000;
const CHANGE_INDEX: usize = 1;
const PAYMENT_SAT: u64 = 100_000;
const RATE: &str = "4";
const HIGHER: FeeRate = FeeRate::from_sat_per_kwu(25_000);
const HIGHER_PER_VB: u64 = 100;

struct Sent {
    harness: Harness,
    wallet: Wallet,
    signed: SignedTx,
    tx: Transaction,
}

/// The fee and the virtual size.
fn priced(tx: &Transaction, spent: u64) -> (u64, u64) {
    let paid: u64 = tx.output.iter().map(|txout| txout.value.to_sat()).sum();
    (spent - paid, tx.weight().to_vbytes_ceil())
}

async fn unseen(amount: Option<u64>, rate: &str) -> Sent {
    unseen_from(ScriptKind::P2wpkh, amount, rate).await
}

async fn unseen_from(kind: ScriptKind, amount: Option<u64>, rate: &str) -> Sent {
    let (harness, wallet) = synced(Setup::on(&LITECOIN), kind, &[FUNDING_SAT]).await;
    let request = if let Some(amount) = amount {
        harness.request(wallet.theirs.address(), amount, rate)
    } else {
        let fee = FeeSelection::Rate { rate: rate.to_owned() };
        drain(&LITECOIN, wallet.theirs.address(), fee)
    };
    let unsigned = harness.adapter.build_tx(&request).await.expect("the send builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).expect("ours signs");
    let tx = decode(signed.raw.as_bytes());
    let mut ledger = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    ledger = ledger.mempool(&tx);
    if let Some(change) = tx.output.get(CHANGE_VOUT as usize) {
        ledger = ledger.unconfirmed(&tx, CHANGE_VOUT, change.value.to_sat());
    }
    ledger.serve(&harness);
    Sent { harness, wallet, signed, tx }
}

async fn sent(amount: Option<u64>, rate: &str) -> Sent {
    let sent = unseen(amount, rate).await;
    sent.harness.sync().await.expect("the pass after the send succeeds");
    sent
}

impl Sent {
    async fn bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        let bump = self.harness.adapter.fee_bump().expect("litecoin bumps");
        bump.build_bump(txid, fee).await
    }
}

/// Each of `members` is a fee and a virtual size.
fn package_fee(members: &[(u64, u64)], child_vsize: u64) -> Amount {
    let vsize = members.iter().map(|(_, vsize)| vsize).sum::<u64>() + child_vsize;
    let paid: u64 = members.iter().map(|(fee, _)| fee).sum();
    units(vsize * HIGHER_PER_VB - paid)
}

fn priced_vsize(child: &UnsignedTx) -> u64 {
    let row = child
        .preview
        .details
        .iter()
        .find(|row| row.label == "Virtual size")
        .expect("the preview states a virtual size");
    row.value.trim_end_matches(" vB").parse().expect("a virtual size is a number")
}

#[tokio::test]
async fn a_litecoin_send_is_sped_up_by_a_child_spending_its_change() {
    let sent = sent(Some(PAYMENT_SAT), RATE).await;
    let quote = sent
        .harness
        .adapter
        .fee_bump()
        .unwrap()
        .quote_bump(&sent.signed.txid, &at(HIGHER))
        .await
        .unwrap();
    let child = sent.bump(&sent.signed.txid, &at(HIGHER)).await.unwrap();
    let decoded = payload(&child);

    let change = OutPoint { txid: sent.tx.compute_txid(), vout: CHANGE_VOUT };
    assert_eq!(decoded.tx.input[0].previous_output, change);
    assert_eq!(decoded.tx.input.len(), 1, "the change pays for itself");
    assert_eq!(decoded.tx.output.len(), 1);
    assert_eq!(decoded.tx.output[0].script_pubkey, sent.wallet.ours.script_pubkey());
    assert_eq!(decoded.to, sent.wallet.ours.address(), "the child pays back the first source");
    assert_eq!(decoded.pays_for, Some(sent.tx.compute_txid()));

    let parent = priced(&sent.tx, FUNDING_SAT);
    let expected = package_fee(&[parent], priced_vsize(&child));
    assert_eq!(decoded.fee, expected, "the package of parent and child reaches the rate");
    assert_eq!(quote.fee, decoded.fee, "the quote prices the child that gets built");

    assert!(child.preview.amount.is_zero(), "nothing leaves the wallet but the fee");
    assert_eq!(child.preview.fee, decoded.fee);
    assert!(
        child.preview.warnings.iter().any(|warning| warning.kind == TxWarningKind::ChildPays
            && warning.message.contains("second transaction")),
        "{:?}",
        child.preview.warnings
    );
    assert!(
        child
            .preview
            .details
            .iter()
            .any(|row| row.label == "Pays for" && row.value == sent.tx.compute_txid().to_string())
    );
    sent.harness.adapter.sign_tx(&child, &[sent.wallet.ours.material()]).unwrap();
}

#[tokio::test]
async fn a_send_with_no_change_cannot_be_sped_up() {
    let sent = sent(None, RATE).await;
    assert_eq!(sent.tx.output.len(), 1, "a send-max pays out everything");
    let error = sent.bump(&sent.signed.txid, &at(HIGHER)).await.unwrap_err();
    assert!(
        matches!(&error, ChainError::InvalidInput { detail: text, .. } if text.contains("has no change output")),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_child_at_a_level_pays_at_least_just_above_the_package() {
    // Above every level, which Litecoin's wallet floor puts at 10.
    let sent = sent(Some(PAYMENT_SAT), "40").await;
    let quote = sent
        .harness
        .adapter
        .fee_bump()
        .unwrap()
        .quote_bump(&sent.signed.txid, &FeeSelection::NORMAL)
        .await
        .unwrap();
    let (fee, vsize) = priced(&sent.tx, FUNDING_SAT);
    let package_rate = fee * 1_000 / vsize / 4;
    assert_eq!(quoted_rate(&quote), FeeRate::from_sat_per_kwu(package_rate + 1));
    let refused =
        sent.bump(&sent.signed.txid, &at(FeeRate::from_sat_per_kwu(500))).await.unwrap_err();
    assert!(matches!(refused, ChainError::InvalidInput { .. }), "{refused:?}");
}

#[tokio::test]
async fn a_child_pays_for_every_unconfirmed_ancestor_the_wallet_sees() {
    let sent = sent(Some(PAYMENT_SAT), RATE).await;
    let first_change = sent.tx.output[CHANGE_INDEX].value.to_sat();
    let unsigned = sent
        .harness
        .adapter
        .build_tx(&sent.harness.request(sent.wallet.theirs.address(), PAYMENT_SAT, RATE))
        .await
        .unwrap();
    let second = sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
    let second_tx = decode(second.raw.as_bytes());
    assert_eq!(
        second_tx.input[0].previous_output.txid,
        sent.tx.compute_txid(),
        "the second send spends the first one's change"
    );
    let second_change = second_tx.output[CHANGE_INDEX].value.to_sat();
    Ledger::new()
        .known(&sent.wallet.funding)
        .confirmed(&sent.wallet.payment, MINED_AT)
        .mempool(&sent.tx)
        .mempool(&second_tx)
        .unconfirmed(&second_tx, CHANGE_VOUT, second_change)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();

    let child = sent.bump(&second.txid, &at(HIGHER)).await.unwrap();
    let decoded = payload(&child);
    assert_eq!(decoded.pays_for, Some(second_tx.compute_txid()));
    let child_vsize = priced_vsize(&child);
    let members = [priced(&second_tx, first_change), priced(&sent.tx, FUNDING_SAT)];
    assert_eq!(decoded.fee, package_fee(&members, child_vsize));
}

#[tokio::test]
async fn a_change_a_child_already_spends_names_the_transaction_to_speed_up_instead() {
    let sent = sent(Some(PAYMENT_SAT), RATE).await;
    let change = &sent.tx.output[CHANGE_INDEX];
    let child = tx_spending(
        &sent.tx,
        CHANGE_VOUT,
        &[(sent.wallet.ours.script_pubkey(), change.value.to_sat() - 5_000)],
    );
    Ledger::new()
        .known(&sent.wallet.funding)
        .confirmed(&sent.wallet.payment, MINED_AT)
        .mempool(&sent.tx)
        .mempool(&child)
        .unconfirmed(&child, 0, change.value.to_sat() - 5_000)
        .serve(&sent.harness);
    sent.harness.sync().await.unwrap();
    let error = sent.bump(&sent.signed.txid, &at(HIGHER)).await.unwrap_err();
    assert!(
        matches!(&error, ChainError::InvalidInput { detail: text, .. } if text.contains("already spent")),
        "{error:?}"
    );
}

#[tokio::test]
async fn bug_a_send_no_pass_has_seen_yet_can_be_sped_up() {
    let sent = unseen(Some(PAYMENT_SAT), RATE).await;
    let child = sent
        .bump(&sent.signed.txid, &at(HIGHER))
        .await
        .expect("nothing has spent the change of a send just made");
    let change = OutPoint { txid: sent.tx.compute_txid(), vout: CHANGE_VOUT };
    let spent = payload(&child).tx.input[0].previous_output;
    assert_eq!(spent, change, "the child should spend the change of the send it speeds up");
}

fn is_refused_as_unsigned(outcome: &Result<UnsignedTx, ChainError>, txid: &str) -> bool {
    matches!(*outcome, Err(ChainError::InvalidInput { ref detail, .. })
        if detail.contains("no valid signature from this wallet") && detail.contains(txid))
}

/// A txid doesn't commit to a witness, and a child pays for the whole size of its package.
#[tokio::test]
async fn bug_a_padded_witness_never_raises_what_a_child_pays() {
    for kind in [ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh, ScriptKind::P2pkh] {
        let sent = unseen_from(kind, Some(PAYMENT_SAT), RATE).await;
        sent.harness.sync().await.unwrap();
        let unsigned = sent
            .harness
            .adapter
            .build_tx(&sent.harness.request(sent.wallet.theirs.address(), PAYMENT_SAT, RATE))
            .await
            .unwrap();
        let second =
            sent.harness.adapter.sign_tx(&unsigned, &[sent.wallet.ours.material()]).unwrap();
        let second_tx = decode(second.raw.as_bytes());
        let second_change = second_tx.output[CHANGE_INDEX].value.to_sat();
        let padded = |tx: &Transaction| {
            let mut copy = tx.clone();
            copy.input[0].witness.push([0; 10_000]);
            assert_eq!(copy.compute_txid(), tx.compute_txid());
            copy
        };
        let serve = |first: &Transaction, second: &Transaction| {
            Ledger::new()
                .known(&sent.wallet.funding)
                .confirmed(&sent.wallet.payment, MINED_AT)
                .mempool(first)
                .mempool(second)
                .unconfirmed(second, CHANGE_VOUT, second_change)
                .serve(&sent.harness);
        };
        serve(&sent.tx, &second_tx);
        sent.harness.sync().await.unwrap();
        let child = sent.bump(&second.txid, &at(HIGHER)).await.unwrap();
        let honest = child.preview.fee;
        sent.harness.adapter.pending_tracker().unwrap().discard(&child).await.unwrap();

        for (first, second_copy, damaged) in [
            (sent.tx.clone(), padded(&second_tx), &second.txid),
            (padded(&sent.tx), second_tx.clone(), &sent.signed.txid),
        ] {
            serve(&first, &second_copy);
            let outcome = sent.bump(&second.txid, &at(HIGHER)).await;
            assert!(
                is_refused_as_unsigned(&outcome, damaged.value()),
                "{kind:?}: the package costs {honest}, but a server that pads {damaged:?} makes the child pay \
                 {:?}",
                outcome.map(|child| child.preview.fee)
            );
        }
    }
}

/// Another wallet on the same seed can spend a payment before it confirms, or share one with a
/// stranger. Jelly can't judge what the stranger signed.
#[tokio::test]
async fn a_child_pays_for_ancestors_a_stranger_funded() {
    let (harness, wallet) = synced(Setup::on(&LITECOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
    let [ours, theirs] = [&wallet.ours, &wallet.theirs];
    let stranger = harness.key(ScriptKind::P2wpkh, 9);
    let vault = ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]));
    let foreign = tx_paying(&[(vault, 61_000), (stranger.script_pubkey(), 50_000)]);
    let spending = |spent: [(&Transaction, u32); 2], outputs: &[(ScriptBuf, u64)]| {
        let spent = spent.map(|(tx, vout)| OutPoint { txid: tx.compute_txid(), vout });
        tx_spending_each(&spent, outputs)
    };

    let mut incoming = tx_spending(&foreign, 0, &[(ours.script_pubkey(), 60_000)]);
    incoming.input[0].witness.push([0x51]);
    let mut shared = signed_by(
        &LITECOIN,
        &[ours, &stranger],
        &[&wallet.payment, &foreign],
        spending(
            [(&wallet.payment, 0), (&foreign, 1)],
            &[(theirs.script_pubkey(), 100_000), (ours.script_pubkey(), 449_000)],
        ),
    );
    shared.input[1].witness = Witness::from_slice(&[[7; 72]]);
    let send = signed_by(
        &LITECOIN,
        &[ours],
        &[&incoming, &shared],
        spending(
            [(&incoming, 0), (&shared, 1)],
            &[(theirs.script_pubkey(), 50_000), (ours.script_pubkey(), 458_000)],
        ),
    );
    Ledger::new()
        .known(&wallet.funding)
        .known(&foreign)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&incoming)
        .mempool(&shared)
        .mempool(&send)
        .unconfirmed(&send, CHANGE_VOUT, 458_000)
        .serve(&harness);
    harness.sync().await.unwrap();

    let txid = TxId::new(LITECOIN.chain, send.compute_txid().to_string());
    let bump = harness.adapter.fee_bump().expect("litecoin bumps");
    let child = bump.build_bump(&txid, &at(HIGHER)).await.unwrap();
    assert_eq!(child.replaces, None, "a child leaves its parent pending");
    let members = [priced(&send, 509_000), priced(&incoming, 61_000), priced(&shared, 550_000)];
    assert_eq!(payload(&child).fee, package_fee(&members, priced_vsize(&child)));
}
