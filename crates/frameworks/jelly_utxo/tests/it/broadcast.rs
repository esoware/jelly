use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::{OutPoint, Transaction};
use jelly_core::{
    ChainAdapter as _, ChainError, FailureKind, RawTx, RejectionKind, RetryPolicy, ScriptKind,
    SignedTx, TxId, UnsignedTx,
};
use jelly_electrum::{ElectrumClient, Method, test_util::Answer};
use jelly_net::{Connect, Endpoint, Identity, NetError};
use jelly_utxo::{
    UtxoParams,
    test_util::{MINED_AT, claimed},
};

use crate::common::{
    AUCTIONED, BITCOIN, BITCOIN_CASH, CHAINS, CHANGE_VOUT, Harness, LITECOIN, Ledger, Setup,
    Wallet, decode, is_kept, kind_of, payload, quoted, synced,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;

async fn pay(harness: &Harness, wallet: &Wallet) -> (UnsignedTx, SignedTx) {
    let unsigned = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "2"))
        .await
        .expect("the payment builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).expect("ours signs");
    (unsigned, signed)
}

async fn signed(params: &UtxoParams) -> (Harness, Wallet, SignedTx) {
    let (harness, wallet) = synced(Setup::on(params), kind_of(params), &[FUNDING_SAT]).await;
    let (_, signed) = pay(&harness, &wallet).await;
    (harness, wallet, signed)
}

fn refuse(harness: &Harness, message: &str) {
    harness
        .chain
        .server
        .always(Method::Broadcast, Answer::Error { code: 1, message: message.to_owned() });
}

#[tokio::test]
async fn a_transaction_the_server_accepts_was_offered_once() {
    for params in CHAINS {
        let (harness, _wallet, tx) = signed(&params).await;
        harness.serve(Method::Broadcast, &quoted(tx.txid.value()));

        harness.adapter.broadcast(&tx).await.unwrap();
        assert_eq!(harness.calls(Method::Broadcast), 1);
    }
}

#[tokio::test]
async fn a_transaction_the_network_already_has_is_a_send_that_landed() {
    for params in CHAINS {
        for message in ["txn-already-known", "Transaction already in block chain"] {
            let (harness, _wallet, tx) = signed(&params).await;
            refuse(&harness, message);

            let sent = harness.adapter.broadcast(&tx).await;
            assert!(sent.is_ok(), "{}: {message}: {sent:?}", params.chain);
            assert_eq!(harness.calls(Method::Broadcast), 1, "a broadcast never walks the rotation");
        }
    }
}

#[tokio::test]
async fn cores_reject_strings_are_classified_with_what_may_be_done_next() {
    let cases = [
        ("min relay fee not met, 100 < 141", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
        (
            "insufficient fee, rejecting replacement, new feerate is too low",
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::DidNotLand,
        ),
        ("bad-txns-inputs-missingorspent", RejectionKind::MissingOrSpent, RetryPolicy::DidNotLand),
        ("dust", RejectionKind::Dust, RetryPolicy::FinalEverywhere),
    ];
    for params in CHAINS {
        for (message, kind, retry) in cases {
            let (harness, _wallet, tx) = signed(&params).await;
            refuse(&harness, message);

            let error = harness.adapter.broadcast(&tx).await.expect_err("the send is refused");
            let ChainError::Rejected(rejection) = error else {
                panic!("{message}: {error} is not a classified refusal");
            };
            assert_eq!(rejection.kind, kind, "{}: {message}", params.chain);
            assert_eq!(rejection.retry, retry, "{}: {message}", params.chain);
            assert_eq!(harness.calls(Method::Broadcast), 1, "{message}");
        }
    }
}

#[tokio::test]
async fn an_unrecognized_refusal_is_not_guessed_at() {
    for params in CHAINS {
        let (harness, _wallet, tx) = signed(&params).await;
        refuse(&harness, "the server is having a bad day");

        let error = harness.adapter.broadcast(&tx).await.expect_err("the transaction is refused");
        let ChainError::Unresolved(source) = error else {
            panic!("{error} is not unresolved");
        };
        let ChainError::Rejected(rejection) = *source else {
            panic!("{source} is not a refusal");
        };
        assert_eq!(rejection.kind, RejectionKind::Unclassified);
        assert_eq!(rejection.retry, RetryPolicy::TryAnotherEndpoint);
    }
}

/// A locktime at the tip is final only for a node that has that block.
#[tokio::test]
async fn bug_a_server_a_block_behind_leaves_the_send_to_the_next() {
    for behind in [1, 2, 5] {
        let setup = Setup { other_servers: 4, ..Setup::on(&BITCOIN) };
        let (harness, wallet) = synced(setup, kind_of(&BITCOIN), &[FUNDING_SAT]).await;
        let (_, tx) = pay(&harness, &wallet).await;
        for (index, chain) in harness.servers().enumerate() {
            let message = "the transaction was rejected by network rules.\n\nnon-final".to_owned();
            let answer = if index < behind {
                Answer::Error { code: 1, message }
            } else {
                Answer::Result(quoted(tx.txid.value()))
            };
            chain.server.always(Method::Broadcast, answer);
        }

        let sent = harness.adapter.broadcast(&tx).await;
        let calls = harness.servers().map(|chain| chain.server.calls_to(Method::Broadcast).len());
        if behind < 3 {
            sent.expect("the next server is current");
            assert_eq!(calls.sum::<usize>(), behind + 1);
            continue;
        }
        let Err(ChainError::Rejected(rejection)) = sent else { panic!("{sent:?}") };
        let verdict = (rejection.kind, rejection.retry);
        assert_eq!(verdict, (RejectionKind::NotYetFinal, RetryPolicy::DidNotLand));
        assert_eq!(calls.sum::<usize>(), 3, "three servers are enough to ask");
    }
}

fn taken(tx: &SignedTx) -> Answer {
    Answer::Result(quoted(tx.txid.value()))
}

fn refusal(message: &str) -> Answer {
    Answer::Error { code: 1, message: message.to_owned() }
}

/// How a broadcast ends that each server in turn answers with one of `answers`, and how many were
/// asked.
async fn offered(
    params: &UtxoParams,
    answers: impl Fn(&SignedTx) -> Vec<Answer>,
) -> (Result<(), ChainError>, usize, Harness) {
    let setup = |other_servers| Setup { other_servers, ..Setup::on(params) };
    let (harness, wallet) = synced(setup(4), kind_of(params), &[FUNDING_SAT]).await;
    let (_, tx) = pay(&harness, &wallet).await;
    for (index, chain) in harness.servers().enumerate() {
        let answers = answers(&tx);
        let last = answers.last().expect("an answer").clone();
        let answer = answers.into_iter().nth(index).unwrap_or(last);
        chain.server.always(Method::Broadcast, answer);
    }
    let sent = harness.adapter.broadcast(&tx).await;
    let calls = harness.servers().map(|chain| chain.server.calls_to(Method::Broadcast).len());
    let asked = calls.sum();
    (sent, asked, harness)
}

/// The first server takes the bytes and says nothing, or closes the connection.
#[tokio::test(start_paused = true)]
async fn bug_a_payment_one_server_never_answered_is_settled_by_the_next() {
    for params in CHAINS {
        for unclear in [Answer::Silence, Answer::HangUp, refusal("a bad day")] {
            let context = format!("{}: {unclear:?}", params.chain);
            for known in ["txn-already-in-mempool", "txn-already-known"] {
                let (sent, asked, _) =
                    offered(&params, |_| vec![unclear.clone(), refusal(known)]).await;
                sent.unwrap_or_else(|error| panic!("{context}: the second has it: {error}"));
                assert_eq!(asked, 2, "{context}");
            }
            let (sent, asked, _) = offered(&params, |tx| vec![unclear.clone(), taken(tx)]).await;
            sent.unwrap_or_else(|error| panic!("{context}: the second takes it: {error}"));
            assert_eq!(asked, 2, "{context}");
        }
    }
}

/// The first server may have the payment, whatever the others say.
#[tokio::test(start_paused = true)]
async fn a_refusal_after_a_server_that_never_answered_settles_nothing() {
    for params in CHAINS {
        for message in ["min relay fee not met, 100 < 141", "bad-txns-inputs-missingorspent"] {
            let answers = vec![Answer::Silence, refusal(message)];
            let (sent, asked, harness) = offered(&params, |_| answers.clone()).await;
            let Err(ChainError::Unresolved(ref source)) = sent else { panic!("{sent:?}") };
            assert!(matches!(**source, ChainError::Rejected(_)), "{}: {source}", params.chain);
            assert_eq!(asked, 2, "{}", params.chain);
            assert!(is_kept(&harness, 7).await, "{}: it is followed", params.chain);
            assert_eq!(claimed(&harness.adapter).len(), 1, "{}: its coin is held", params.chain);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_payment_no_server_answers_is_offered_to_three() {
    for params in CHAINS {
        let (sent, asked, harness) = offered(&params, |_| vec![Answer::Silence]).await;
        assert!(matches!(sent, Err(ChainError::Unresolved(_))), "{}: {sent:?}", params.chain);
        assert_eq!(asked, 3, "{}", params.chain);
        assert!(is_kept(&harness, 7).await, "{}", params.chain);
    }
}

/// None of the others was offered the payment, which says nothing about the first.
#[tokio::test(start_paused = true)]
async fn a_payment_stays_unresolved_when_no_other_server_can_be_reached() {
    for other_servers in [0, 2] {
        let setup = Setup { other_servers, ..Setup::on(&BITCOIN) };
        let (harness, wallet) = synced(setup, kind_of(&BITCOIN), &[FUNDING_SAT]).await;
        let (_, tx) = pay(&harness, &wallet).await;
        harness.chain.server.always(Method::Broadcast, Answer::Silence);
        for other in &harness.others {
            other.server.always(Method::ServerVersion, Answer::HangUp);
        }
        let error = harness.adapter.broadcast(&tx).await.unwrap_err();
        let ChainError::Unresolved(ref source) = error else { panic!("{error}") };
        let ChainError::EndpointsDown { ref attempts, .. } = **source else { panic!("{source}") };
        let kinds: Vec<FailureKind> = attempts.iter().map(|attempt| attempt.kind).collect();
        assert_eq!(kinds, [FailureKind::Timeout], "it names the server that never answered");
        assert!(is_kept(&harness, 7).await);
    }
}

/// The second server may have taken it, so the first one's refusal settles nothing.
#[tokio::test(start_paused = true)]
async fn a_send_a_second_server_never_answered_stays_unresolved() {
    let setup = Setup { other_servers: 1, ..Setup::on(&BITCOIN) };
    let (harness, wallet) = synced(setup, kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let (_, tx) = pay(&harness, &wallet).await;
    refuse(&harness, "non-final");
    harness.others[0].server.always(Method::Broadcast, Answer::Silence);
    let error = harness.adapter.broadcast(&tx).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
}

#[tokio::test]
async fn a_server_that_answers_with_a_different_transaction_id_leaves_the_send_unresolved() {
    for params in CHAINS {
        let (harness, _wallet, tx) = signed(&params).await;
        harness.serve(Method::Broadcast, &quoted(&"ab".repeat(32)));
        let error =
            harness.adapter.broadcast(&tx).await.expect_err("the answer names another transaction");
        assert!(
            matches!(error, ChainError::Unresolved(ref source)
                if matches!(**source, ChainError::EndpointsDown { .. })),
            "{}: {error}",
            params.chain
        );
    }
}

#[tokio::test]
async fn a_refusal_of_a_send_another_server_took_leaves_it_unresolved() {
    let (harness, wallet, tx) = signed(&BITCOIN).await;
    let sent = decode(tx.raw.as_bytes());
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&sent)
        .serve(&harness);
    harness.sync().await.unwrap();
    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();

    let (_, again) = pay(&harness, &wallet).await;
    assert_eq!(again.txid, tx.txid, "the same coin, payment, and fee");
    refuse(&harness, "min relay fee not met, 100 < 141");
    let error = harness.adapter.broadcast(&again).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error}");
}

/// Each of `sent` spends the change of the one before it.
async fn sees(harness: &Harness, wallet: &Wallet, sent: &[Transaction]) {
    let newest = sent.last().expect("a payment was sent");
    let change = newest.output[CHANGE_VOUT as usize].value.to_sat();
    let confirmed = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    sent.iter()
        .fold(confirmed, Ledger::mempool)
        .unconfirmed(newest, CHANGE_VOUT, change)
        .serve(harness);
    harness.sync().await.expect("the pass sees what was sent");
}

#[tokio::test]
async fn bug_a_payment_built_again_after_a_server_lost_it_keeps_its_change_spendable() {
    for (params, kind) in [
        (BITCOIN_CASH, ScriptKind::P2pkh),
        (BITCOIN, ScriptKind::P2pkh),
        (BITCOIN, ScriptKind::P2wpkh),
    ] {
        for count in [1, 2] {
            let (harness, wallet) = synced(Setup::on(&params), kind, &[FUNDING_SAT]).await;
            let mut sent: Vec<Transaction> = Vec::new();
            for _ in 0..count {
                let (_, signed) = pay(&harness, &wallet).await;
                sent.push(decode(signed.raw.as_bytes()));
                sees(&harness, &wallet, &sent).await;
            }
            wallet.ledger().serve(&harness);
            harness.sync().await.unwrap();

            let (_, again) = pay(&harness, &wallet).await;
            assert_eq!(decode(again.raw.as_bytes()), sent[0], "the same coin, payment, and fee");
            harness.serve(Method::Broadcast, &quoted(again.txid.value()));
            harness.adapter.broadcast(&again).await.unwrap();
            sees(&harness, &wallet, &sent).await;

            let request = harness.request(wallet.theirs.address(), PAYMENT_SAT, "2");
            let next = harness.adapter.build_tx(&request).await.unwrap_or_else(|error| {
                panic!(
                    "{} {kind:?}: the balance holds the change of {count} payments, but the next \
                     one fails: {error}",
                    params.chain
                )
            });
            let change = OutPoint { txid: sent[count - 1].compute_txid(), vout: CHANGE_VOUT };
            assert_eq!(payload(&next).tx.input[0].previous_output, change);
        }
    }
}

fn unconfirmed_named(unsigned: &UnsignedTx) -> Vec<&str> {
    unsigned
        .preview
        .warnings
        .iter()
        .map(|warning| warning.message.as_str())
        .filter(|message| message.contains("is not confirmed yet"))
        .collect()
}

#[tokio::test]
async fn bug_a_payment_built_again_never_claims_to_be_a_second_transaction() {
    for params in CHAINS {
        let (harness, wallet, first) = signed(&params).await;
        sees(&harness, &wallet, &[decode(first.raw.as_bytes())]).await;
        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();

        let (unsigned, again) = pay(&harness, &wallet).await;
        assert_eq!(again.txid, first.txid, "the same coin, payment, and fee");
        let expected = format!(
            "Transaction {} is not confirmed yet and needs a coin this payment spends. Only one \
             payment can go through.",
            first.txid.value()
        );
        assert_eq!(unconfirmed_named(&unsigned), [expected.as_str()], "{}", params.chain);
    }
}

/// A legacy transaction has no known id before it is signed, so those chains name both.
#[tokio::test]
async fn a_payment_built_again_does_not_name_the_later_one_it_leaves_valid() {
    for params in AUCTIONED {
        let (harness, wallet, first) = signed(&params).await;
        let mut sent = vec![decode(first.raw.as_bytes())];
        sees(&harness, &wallet, &sent).await;
        let (_, later) = pay(&harness, &wallet).await;
        sent.push(decode(later.raw.as_bytes()));
        sees(&harness, &wallet, &sent).await;
        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();

        let (unsigned, again) = pay(&harness, &wallet).await;
        assert_eq!(again.txid, first.txid, "the same coin, payment, and fee");
        let named = unconfirmed_named(&unsigned);
        assert_eq!(named.len(), 1, "{}: {named:?}", params.chain);
        assert!(named[0].contains(first.txid.value()), "{named:?}");
    }
}

const CONNECT_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct DeadConnector {
    failure: fn(&Endpoint) -> NetError,
}

#[async_trait]
impl Connect<ElectrumClient> for DeadConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<ElectrumClient>, NetError> {
        Err((self.failure)(endpoint))
    }

    async fn identify(
        &self,
        _endpoint: &Endpoint,
        _connection: &ElectrumClient,
    ) -> Result<Identity, NetError> {
        unreachable!("no connection opens")
    }
}

#[tokio::test]
async fn a_send_that_reached_no_server_is_not_unresolved() {
    let refused = |endpoint: &Endpoint| {
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        NetError::endpoint(endpoint.label(), FailureKind::Connect, refused)
    };
    let timed_out = |endpoint: &Endpoint| NetError::timed_out(endpoint.label(), CONNECT_WAIT);
    for params in CHAINS {
        for failure in [refused as fn(&Endpoint) -> NetError, timed_out] {
            let (harness, wallet) =
                synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
            let (unsigned, _) = pay(&harness, &wallet).await;
            let unreachable = Harness::new(Setup {
                connector: Some(Arc::new(DeadConnector { failure })),
                ..Setup::on(&params)
            });
            unreachable.watch(&[wallet.address()]).await.unwrap();
            let tx = unreachable.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
            let error =
                unreachable.adapter.broadcast(&tx).await.expect_err("no server was reached");
            assert!(matches!(error, ChainError::EndpointsDown { .. }), "{}: {error}", params.chain);
        }
    }
}

#[tokio::test]
async fn a_signed_transaction_from_another_chain_never_reaches_the_network() {
    for (params, other) in [(BITCOIN, LITECOIN), (LITECOIN, BITCOIN)] {
        let (harness, _wallet, tx) = signed(&params).await;
        let foreign = SignedTx { txid: TxId::new(other.chain, tx.txid.value()), raw: tx.raw };
        harness.adapter.broadcast(&foreign).await.unwrap_err();
        assert_eq!(harness.calls(Method::Broadcast), 0);
    }
}

#[tokio::test]
async fn bytes_the_wallet_did_not_sign_never_reach_the_network() {
    for params in CHAINS {
        let (harness, _wallet, tx) = signed(&params).await;
        let broken =
            SignedTx { txid: tx.txid, raw: RawTx::from_bytes(b"not a transaction".to_vec()) };
        let error = harness.adapter.broadcast(&broken).await.expect_err("undecodable bytes");
        assert!(matches!(error, ChainError::Expired), "{error}");
        assert_eq!(harness.calls(Method::Broadcast), 0);
    }
}
