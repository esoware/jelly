use std::sync::Arc;

use bitcoin::{ScriptBuf, Transaction, transaction::Version};
use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainError, ChainId, FeeLevel, FeeRate,
    FeeSelection, HeldReason, ScriptKind, TxDirection, TxWarningKind, WalletEvent,
    test_util::{MemoryCursorStore, TxRequestBuilder, balance_updates, balances, records},
};
use jelly_electrum::Method;
use jelly_utxo::{
    UtxoParams,
    test_util::{
        BLOCK_UNIX_SECONDS, MINED_AT, TIP, TestKey, test_key, tx_paying, tx_spending, units,
        with_tokens,
    },
};

use crate::common::{
    BITCOIN, BITCOIN_CASH, CHANGE_VOUT, FakeFeeApi, Harness, Ledger, Setup, checkpoint_header,
    coinbase_paying, decode, drain, every_level_at, payload, synced, watched,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;
const TOKEN_DUST_SAT: u64 = 800;

fn amounts(events: &[WalletEvent]) -> Vec<Amount> {
    balances(events).into_iter().map(|(_, _, balance)| balance).collect()
}

struct Holding {
    harness: Harness,
    ours: TestKey,
    theirs: TestKey,
    payment: Transaction,
}

async fn holding(params: &UtxoParams, cursors: Arc<MemoryCursorStore>) -> Holding {
    let harness = Harness::over(Setup::on(params), cursors);
    let ours = harness.key(ScriptKind::P2pkh, 1);
    let theirs = harness.key(ScriptKind::P2pkh, 2);
    let funding = tx_paying(&[(theirs.script_pubkey(), FUNDING_SAT + TOKEN_DUST_SAT + 1_000)]);
    let payment = tx_spending(
        &funding,
        0,
        &[
            (ours.script_pubkey(), FUNDING_SAT),
            (with_tokens(&ours.script_pubkey()), TOKEN_DUST_SAT),
        ],
    );
    Ledger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT)
        .unspent(&payment, 0, FUNDING_SAT, MINED_AT)
        .unspent(&payment, 1, TOKEN_DUST_SAT, MINED_AT)
        .serve(&harness);
    harness.watch(&[watched(params, 7, ours.address())]).await.expect("ours is watchable");
    Holding { harness, ours, theirs, payment }
}

#[tokio::test]
async fn a_coin_that_carries_tokens_counts_toward_the_balance_and_is_never_spent() {
    let Holding { harness, theirs, payment, .. } =
        holding(&BITCOIN_CASH, Arc::new(MemoryCursorStore::new())).await;
    harness.sync().await.unwrap();
    let emitted = harness.drain();
    assert_eq!(amounts(&emitted), [units(FUNDING_SAT + TOKEN_DUST_SAT)]);
    let record = records(&emitted).into_iter().next().expect("the payment is recorded");
    assert_eq!(record.txid.value(), payment.compute_txid().to_string());
    assert_eq!(record.direction, TxDirection::Incoming);
    assert_eq!(
        record.amount,
        units(FUNDING_SAT + TOKEN_DUST_SAT),
        "the history adds up to the balance"
    );

    let unsigned = harness
        .adapter
        .build_tx(&drain(
            &BITCOIN_CASH,
            theirs.address(),
            FeeSelection::Rate { rate: "1".to_owned() },
        ))
        .await
        .unwrap();
    let decoded = payload(&unsigned);
    assert_eq!(decoded.tx.input.len(), 1);
    assert_eq!(decoded.tx.input[0].previous_output.vout, 0, "only the plain coin leaves");
    assert_eq!(unsigned.preview.amount.checked_add(unsigned.preview.fee), Some(units(FUNDING_SAT)));
    assert_eq!(unsigned.preview.warnings, [], "nearly every holder has a little on token coins");
    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();

    let error = harness
        .adapter
        .build_tx(&harness.request(theirs.address(), FUNDING_SAT, "1"))
        .await
        .expect_err("the plain coin cannot cover it and the token coin is held");
    assert_eq!(
        error.to_string(),
        format!(
            "{} of the balance is on coins that also hold tokens. Jelly never spends them, since \
             that would destroy the tokens.",
            ChainId::BitcoinCash.format_amount(units(TOKEN_DUST_SAT))
        )
    );
    let more = harness.request(theirs.address(), FUNDING_SAT * 2, "1");
    let error = harness.adapter.build_tx(&more).await.expect_err("not even both cover it");
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
}

#[tokio::test]
async fn a_later_session_keeps_a_coin_with_tokens_out_of_a_build() {
    let cursors = Arc::new(MemoryCursorStore::new());
    let first = holding(&BITCOIN_CASH, Arc::clone(&cursors)).await;
    first.harness.sync().await.unwrap();

    let later = Harness::over(Setup::on(&BITCOIN_CASH), cursors);
    later.watch(&[watched(&BITCOIN_CASH, 7, first.ours.address())]).await.unwrap();
    later.chain.tip(TIP, BLOCK_UNIX_SECONDS);
    let unsigned = later
        .adapter
        .build_tx(&drain(
            &BITCOIN_CASH,
            first.theirs.address(),
            FeeSelection::Rate { rate: "1".to_owned() },
        ))
        .await
        .unwrap();
    let decoded = payload(&unsigned);
    assert_eq!(
        decoded.tx.input.iter().map(|txin| txin.previous_output.vout).collect::<Vec<_>>(),
        [0]
    );
}

#[tokio::test]
async fn a_token_prefix_means_nothing_on_a_chain_without_tokens() {
    let Holding { harness, .. } = holding(&BITCOIN, Arc::new(MemoryCursorStore::new())).await;
    harness.sync().await.unwrap();
    assert_eq!(amounts(&harness.drain()), [units(FUNDING_SAT)]);
}

/// A well-formed message writes `quantity` in eight bytes.
fn slp_send(quantity: &[u8]) -> ScriptBuf {
    let mut bytes = vec![0x6a, 0x04];
    bytes.extend_from_slice(b"SLP\x00");
    bytes.extend_from_slice(&[0x01, 0x01, 0x04]);
    bytes.extend_from_slice(b"SEND");
    bytes.push(0x20);
    bytes.extend_from_slice(&[0xbb; 32]);
    bytes.push(u8::try_from(quantity.len()).expect("a quantity fits in one push"));
    bytes.extend_from_slice(quantity);
    ScriptBuf::from(bytes)
}

async fn slp_holding(params: &UtxoParams, message: ScriptBuf) -> Holding {
    let harness = Harness::new(Setup::on(params));
    let ours = harness.key(ScriptKind::P2pkh, 1);
    let theirs = harness.key(ScriptKind::P2pkh, 2);
    let funding = tx_paying(&[(theirs.script_pubkey(), FUNDING_SAT + TOKEN_DUST_SAT + 1_000)]);
    let payment = tx_spending(
        &funding,
        0,
        &[
            (message, 0),
            (ours.script_pubkey(), TOKEN_DUST_SAT),
            (ours.script_pubkey(), FUNDING_SAT),
        ],
    );
    Ledger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT)
        .unspent(&payment, 1, TOKEN_DUST_SAT, MINED_AT)
        .unspent(&payment, 2, FUNDING_SAT, MINED_AT)
        .serve(&harness);
    harness.watch(&[watched(params, 7, ours.address())]).await.expect("ours is watchable");
    Holding { harness, ours, theirs, payment }
}

async fn drained_vouts(holding: &Holding, params: &UtxoParams) -> Vec<u32> {
    let request =
        drain(params, holding.theirs.address(), FeeSelection::Rate { rate: "1".to_owned() });
    let unsigned = holding.harness.adapter.build_tx(&request).await.expect("the send-max builds");
    let mut vouts: Vec<u32> =
        payload(&unsigned).tx.input.iter().map(|txin| txin.previous_output.vout).collect();
    vouts.sort_unstable();
    vouts
}

#[tokio::test]
async fn a_coin_an_slp_message_names_counts_toward_the_balance_and_is_never_spent() {
    let holding = slp_holding(&BITCOIN_CASH, slp_send(&100u64.to_be_bytes())).await;
    holding.harness.sync().await.unwrap();
    let emitted = holding.harness.drain();
    assert_eq!(amounts(&emitted), [units(FUNDING_SAT + TOKEN_DUST_SAT)]);
    let record = records(&emitted).into_iter().next().expect("the payment is recorded");
    assert_eq!(record.txid.value(), holding.payment.compute_txid().to_string());
    assert_eq!(
        record.amount,
        units(FUNDING_SAT + TOKEN_DUST_SAT),
        "the history adds up to the balance"
    );
    assert_eq!(drained_vouts(&holding, &BITCOIN_CASH).await, [2], "only the plain coin leaves");

    let error = holding
        .harness
        .adapter
        .build_tx(&holding.harness.request(holding.theirs.address(), FUNDING_SAT, "1"))
        .await
        .expect_err("the plain coin cannot cover it and the token coin is held");
    assert!(error.to_string().contains("coins that also hold tokens"), "{error}");
}

#[tokio::test]
async fn a_malformed_slp_message_or_a_chain_without_slp_holds_nothing() {
    let malformed = slp_holding(&BITCOIN_CASH, slp_send(&[0, 0, 0, 0, 0, 0, 100])).await;
    malformed.harness.sync().await.unwrap();
    assert_eq!(drained_vouts(&malformed, &BITCOIN_CASH).await, [1, 2]);

    let bitcoin = slp_holding(&BITCOIN, slp_send(&100u64.to_be_bytes())).await;
    bitcoin.harness.sync().await.unwrap();
    assert_eq!(drained_vouts(&bitcoin, &BITCOIN).await, [1, 2]);
}

#[tokio::test]
async fn a_legacy_recipient_is_paid_with_a_warning_and_cashaddr_without_one() {
    let stranger = test_key(&BITCOIN, ScriptKind::P2pkh, 9);
    let legacy = stranger.address().to_owned();
    assert!(legacy.starts_with('1'), "{legacy}");
    let script = BITCOIN_CASH.script_pubkey(&legacy).unwrap();
    let cashaddr = BITCOIN_CASH.address_of(script.as_script()).expect("a cashaddr");
    let token_aware = "bitcoincash:zp63uahgrxged4z5jswyt5dn5v3lzsem6crlrlr74y";

    for (recipient, is_warned) in
        [(legacy.as_str(), true), (cashaddr.as_str(), false), (token_aware, false)]
    {
        let (harness, _wallet) =
            synced(Setup::on(&BITCOIN_CASH), ScriptKind::P2pkh, &[FUNDING_SAT]).await;
        let unsigned =
            harness.adapter.build_tx(&harness.request(recipient, PAYMENT_SAT, "1")).await.unwrap();
        assert_eq!(
            unsigned
                .preview
                .warnings
                .iter()
                .any(|warning| warning.kind == TxWarningKind::AmbiguousAddress),
            is_warned,
            "{recipient}: {:?}",
            unsigned.preview.warnings
        );
        assert!(
            unsigned.preview.details.iter().any(|detail| detail.label == "Output 0"
                && detail.value == format!("0.001 BCH to {recipient}")),
            "one recipient spelled two ways: {:?}",
            unsigned.preview.details
        );
        let expected = BITCOIN_CASH.script_pubkey(recipient).unwrap();
        let payload = payload(&unsigned);
        assert!(payload.tx.output.iter().any(|txout| txout.script_pubkey == expected));
    }
}

#[tokio::test]
async fn bitcoins_and_bitcoin_cashs_servers_are_told_apart_at_the_checkpoint() {
    for (params, other) in [(BITCOIN, BITCOIN_CASH), (BITCOIN_CASH, BITCOIN)] {
        let setup = Setup { checkpoint_hex: checkpoint_header(&other), ..Setup::on(&params) };
        assert_eq!(setup.genesis_hex, Setup::on(&other).genesis_hex, "block zero agrees");
        let harness = Harness::new(setup);
        let key = harness.key(ScriptKind::P2pkh, 1);
        Ledger::new().serve(&harness);
        harness.watch(&[watched(&params, 7, key.address())]).await.unwrap();
        let error = harness.sync().await.expect_err("a server on the other chain");
        assert!(matches!(error, ChainError::EndpointsDown { .. }), "{}: {error}", params.chain);
        assert_eq!(harness.calls(Method::GetHistory), 0, "nothing was asked of it");
    }
}

#[tokio::test]
async fn a_bitcoin_cash_payment_is_replay_protected_and_final_to_replacement() {
    let (harness, wallet) =
        synced(Setup::on(&BITCOIN_CASH), ScriptKind::P2pkh, &[FUNDING_SAT]).await;
    assert!(harness.adapter.fee_bump().is_none());
    let unsigned = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "1"))
        .await
        .unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let tx = decode(signed.raw.as_bytes());
    assert_eq!(tx.compute_txid().to_string(), signed.txid.value());
    for txin in &tx.input {
        assert!(!txin.sequence.is_rbf());
        assert!(txin.witness.is_empty());
        let signature = txin
            .script_sig
            .instructions()
            .next()
            .and_then(Result::ok)
            .and_then(|instruction| instruction.push_bytes().map(|bytes| bytes.as_bytes().to_vec()))
            .expect("a signature push");
        assert_eq!(signature.last(), Some(&0x41), "SIGHASH_ALL with SIGHASH_FORKID");
    }
}

#[tokio::test]
async fn the_normal_level_pays_the_floor_without_asking_for_a_price() {
    let api =
        Arc::new(FakeFeeApi::answering(every_level_at(FeeRate::from_sat_per_kwu(25_000), None)));
    let (harness, wallet) = synced(
        Setup::with_fees(&BITCOIN_CASH, Arc::clone(&api)),
        ScriptKind::P2pkh,
        &[FUNDING_SAT],
    )
    .await;
    harness.serve(Method::EstimateFee, "0.001");
    harness.forget_calls();
    let quote = harness
        .adapter
        .quote_fee(
            &TxRequestBuilder::new(
                7,
                wallet.theirs.address(),
                AssetId::Native(BITCOIN_CASH.chain),
                units(PAYMENT_SAT),
            )
            .fee(FeeSelection::NORMAL)
            .build(),
        )
        .await
        .unwrap();
    assert_eq!(quote.custom, Some(FeeSelection::Rate { rate: "1".to_owned() }));
    let levels: Vec<FeeLevel> = quote.levels.iter().map(|row| row.level).collect();
    assert_eq!(levels, [FeeLevel::Normal], "a flat market offers only the normal level");
    for method in [Method::EstimateFee, Method::FeeHistogram] {
        assert_eq!(harness.calls(method), 0, "{method}");
    }
    assert_eq!(api.calls(), 0);

    let error = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "0.5"))
        .await
        .expect_err("half the relay floor");
    assert!(error.to_string().contains("sat/B"), "{error}");
}

/// Electron Cash signs this way by default. A Schnorr signature is always 64 bytes.
#[tokio::test]
async fn a_send_another_wallet_signed_with_schnorr_is_recorded_and_its_change_spent() {
    let (harness, wallet) =
        synced(Setup::on(&BITCOIN_CASH), ScriptKind::P2pkh, &[FUNDING_SAT]).await;
    let outputs =
        [(wallet.theirs.script_pubkey(), PAYMENT_SAT), (wallet.ours.script_pubkey(), 399_000)];
    let mut send = tx_spending(&wallet.payment, 0, &outputs);
    let mut signature = [7; 65];
    signature[64] = 0x41;
    send.input[0].script_sig =
        ScriptBuf::builder().push_slice(signature).push_slice(wallet.ours.pubkey()).into_script();
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&send)
        .unconfirmed(&send, CHANGE_VOUT, 399_000)
        .serve(&harness);
    harness.sync().await.unwrap();

    let emitted = harness.drain();
    let recorded: Vec<(String, Amount)> = records(&emitted)
        .into_iter()
        .map(|record| (record.txid.value().to_owned(), record.amount))
        .collect();
    assert_eq!(recorded, [(send.compute_txid().to_string(), units(PAYMENT_SAT))]);
    assert_eq!(amounts(&emitted), [units(399_000)]);
    let next = harness.request(wallet.theirs.address(), PAYMENT_SAT, "1");
    harness.adapter.build_tx(&next).await.expect("the change is the wallet's own");
}

#[tokio::test]
async fn what_cannot_be_spent_is_told_apart_by_its_reason() {
    let Holding { harness, ours, theirs, payment } =
        holding(&BITCOIN_CASH, Arc::new(MemoryCursorStore::new())).await;
    let coinbase = coinbase_paying(ours.script_pubkey(), 3_000, Version::TWO);
    let source = tx_paying(&[(theirs.script_pubkey(), 9_000)]);
    let waiting = tx_spending(&source, 0, &[(ours.script_pubkey(), 7_000)]);
    let ledger = Ledger::new()
        .known(&source)
        .confirmed(&payment, MINED_AT)
        .unspent(&payment, 0, FUNDING_SAT, MINED_AT)
        .unspent(&payment, 1, TOKEN_DUST_SAT, MINED_AT);
    let mined = TIP - 98;
    ledger
        .confirmed(&coinbase, mined)
        .unspent(&coinbase, 0, 3_000, mined)
        .mempool(&waiting)
        .unconfirmed(&waiting, 0, 7_000)
        .serve(&harness);
    harness.chain.tip(TIP, BLOCK_UNIX_SECONDS);
    harness.sync().await.unwrap();
    let asset = AssetId::Native(ChainId::BitcoinCash);
    let expected = BalanceUpdate::new(7, asset, units(FUNDING_SAT + TOKEN_DUST_SAT + 10_000))
        .holding(HeldReason::WithTokens, units(TOKEN_DUST_SAT))
        .holding(HeldReason::Maturing, units(3_000))
        .holding(HeldReason::Confirming, units(7_000));
    assert_eq!(balance_updates(&harness.drain()), [expected]);
}
