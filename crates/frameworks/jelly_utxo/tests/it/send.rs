use std::slice::from_ref;
use std::sync::Arc;

use bitcoin::absolute::LockTime;
use bitcoin::consensus::serialize;
use bitcoin::transaction::Version;
use bitcoin::{OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, FeeSelection, ScriptKind, SendAmount,
    TxDirection, TxRequest, TxWarningKind, WalletEvent,
    test_util::{TxRequestBuilder, records},
};
use jelly_electrum::{Method, test_util::Answer};
use jelly_utxo::{
    UtxoParams,
    test_util::{
        BLOCK_UNIX_SECONDS, MINED_AT, TIP, TestKey, signed_by, test_key, tx_paying, tx_spending,
        units,
    },
};

use crate::common::{
    BITCOIN, BITCOIN_CASH, CHAINS, CHANGE_VOUT, DOGECOIN, Harness, LITECOIN, Ledger,
    RECIPIENT_VOUT, ScriptLedger, Setup, Wallet, coinbase_paying, decode, drain, kind_of, payload,
    quoted, synced, watched,
};

const FUNDING_SAT: u64 = 500_000;
const PAYMENT_SAT: u64 = 100_000;

#[tokio::test]
async fn every_spendable_script_kind_builds_a_transaction_with_change() {
    for params in CHAINS {
        for &kind in params.script_kinds {
            let (harness, wallet) = synced(Setup::on(&params), kind, &[FUNDING_SAT]).await;
            let unsigned = harness
                .adapter
                .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "2"))
                .await
                .unwrap();

            assert_eq!(unsigned.chain(), params.chain);
            assert_eq!(unsigned.preview.amount, units(PAYMENT_SAT));
            assert_eq!(unsigned.preview.from, [wallet.ours.address()]);
            assert_eq!(unsigned.preview.to, wallet.theirs.address());

            let payload = payload(&unsigned);
            assert_eq!(payload.input_kinds[0], kind);

            let tx = &payload.tx;
            let lock_time = if params.has_height_locktime { TIP } else { 0 };
            assert_eq!(tx.lock_time.to_consensus_u32(), lock_time, "the tip a pass saw, or none");
            for txin in &tx.input {
                assert_eq!(
                    txin.sequence,
                    params.input_sequence(),
                    "{kind:?} takes the chain's sequence"
                );
            }
            let recipient = params.script_pubkey(wallet.theirs.address()).unwrap();
            let own = params.script_pubkey(wallet.ours.address()).unwrap();
            let outputs = &tx.output;
            assert_eq!(outputs[RECIPIENT_VOUT as usize].script_pubkey, recipient);
            assert_eq!(
                outputs[CHANGE_VOUT as usize].script_pubkey, own,
                "{}: {kind:?} pays its change back to the sending address",
                params.chain
            );
        }
    }
}

#[tokio::test]
async fn a_send_max_drains_the_address_and_leaves_no_change() {
    for params in CHAINS {
        let (harness, wallet) =
            synced(Setup::on(&params), kind_of(&params), &[150_000, 90_000]).await;
        let everything =
            drain(&params, wallet.theirs.address(), FeeSelection::Rate { rate: "2".to_owned() });

        let unsigned = harness.adapter.build_tx(&everything).await.unwrap();
        let payload = payload(&unsigned);
        assert_eq!(payload.tx.output.len(), 1, "a drain has nothing to pay back");
        assert_eq!(payload.input_kinds.len(), 2, "everything spendable leaves the address");
        assert!(payload.donated.is_zero(), "a drain donates nothing");
        assert_eq!(
            unsigned.preview.amount.checked_add(unsigned.preview.fee),
            Some(units(wallet.total()))
        );
    }
}

#[tokio::test]
async fn change_below_the_chains_own_dust_threshold_goes_to_the_miner() {
    let p2wpkh = test_key(&BITCOIN, ScriptKind::P2wpkh, 1).script_pubkey();
    assert!(BITCOIN.dust_threshold(&p2wpkh) < units(1_000));
    assert!(LITECOIN.dust_threshold(&p2wpkh) > units(1_000));
    for (params, leftover) in [(BITCOIN, 100), (LITECOIN, 1_000)] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[200_000]).await;
        let dust = params.dust_threshold(&wallet.ours.script_pubkey());
        assert!(units(leftover) < dust, "{}", params.chain);

        let probe = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "2"))
            .await
            .unwrap();
        let change = payload(&probe).tx.output[CHANGE_VOUT as usize].value.to_sat();
        assert!(units(change) > dust);
        harness
            .adapter
            .pending_tracker()
            .expect("the adapter tracks pending sends")
            .discard(&probe)
            .await
            .unwrap();

        let target = PAYMENT_SAT + change - leftover;
        let unsigned = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), target, "2"))
            .await
            .unwrap();
        let payload = payload(&unsigned);
        assert_eq!(payload.tx.output.len(), 1, "no change output survives");
        assert!(!payload.donated.is_zero(), "the leftover went to the miner");
        assert!(
            unsigned
                .preview
                .warnings
                .iter()
                .any(|warning| warning.kind == TxWarningKind::DroppedChange),
            "{:?}",
            unsigned.preview.warnings
        );
    }
}

#[tokio::test]
async fn an_output_below_the_chains_own_dust_threshold_is_refused() {
    for (params, expected, copy) in [
        (
            BITCOIN,
            294,
            "The output of 0.000001 BTC is below the network minimum of 0.00000294 BTC.",
        ),
        (
            LITECOIN,
            2_940,
            "The output of 0.000001 LTC is below the network minimum of 0.0000294 LTC.",
        ),
    ] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let dust = params.dust_threshold(&wallet.theirs.script_pubkey());
        assert_eq!(dust, units(expected), "{}", params.chain);
        for value in [100, expected - 1] {
            let error = harness
                .adapter
                .build_tx(&harness.request(wallet.theirs.address(), value, "2"))
                .await
                .err()
                .ok_or_else(|| format!("{value} is dust on {}", params.chain))
                .unwrap();
            assert!(
                error.to_string().contains("output")
                    && error.to_string().contains("network minimum"),
                "{error}"
            );
            if value == 100 {
                assert_eq!(error.to_string(), copy);
            }
        }
        harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), expected, "2"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_rate_below_the_relay_floor_is_refused_in_the_chains_own_unit() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        // The fixture server reports a floor of one base unit per virtual byte, so
        // half of one can't relay anywhere.
        let error = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "0.5"))
            .await
            .expect_err("a rate below the floor is refused");
        assert_eq!(
            error.to_string(),
            format!(
                "The fee rate of 0.5 {unit} is below the network minimum of 1 {unit}.",
                unit = params.fee_rate_unit
            )
        );
    }
}

#[tokio::test]
async fn a_fee_rate_that_does_not_parse_is_refused_in_the_chains_own_unit() {
    for (params, copy) in [
        (BITCOIN, "Enter a fee rate in sat/vB."),
        (LITECOIN, "Enter a fee rate in lit/vB."),
        (BITCOIN_CASH, "Enter a fee rate in sat/B."),
        (DOGECOIN, "Enter a fee rate in koinu/B."),
    ] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let error = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "fast"))
            .await
            .expect_err("a rate that is not a number is refused");
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{error}");
        assert_eq!(error.to_string(), copy);
    }
}

#[tokio::test]
async fn a_payment_the_address_cannot_cover_is_refused_with_the_shortfall() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[50_000]).await;
        let error = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 500_000, "2"))
            .await
            .expect_err("the balance cannot cover it");
        let ChainError::InsufficientFunds { needed, available, .. } = error else {
            panic!("{error} is not a shortfall");
        };
        assert_eq!(available, units(50_000), "{}", params.chain);
        assert!(needed > units(500_000), "{needed} covers the payment and a fee");
    }
}

#[tokio::test]
async fn an_absurd_fee_is_refused_by_the_ceiling_unless_the_table_raises_it() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[20_000_000]).await;
        let error = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "100000"))
            .await
            .expect_err("the ceiling refuses it");
        let ceiling = if params.chain == BITCOIN_CASH.chain { "0.02" } else { "0.1" };
        let limit = format!("exceeds Jelly's limit of {ceiling} {}.", params.chain.coin().symbol());
        assert!(error.to_string().contains(&limit), "{error}");
        assert!(!error.to_string().contains("base units"), "{error}");

        let raised = UtxoParams { fee_ceiling: Amount::MAX, ..params };
        let (harness, wallet) = synced(Setup::on(&raised), kind_of(&params), &[20_000_000]).await;
        harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "100000"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn bug_many_coins_can_be_combined_at_a_busy_rate() {
    for (params, rate) in [(BITCOIN, "50"), (LITECOIN, "50")] {
        let coins = [10_000; 700];
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &coins).await;
        let request = TxRequest {
            amount: SendAmount::Max,
            ..harness.request(wallet.ours.address(), 1, rate)
        };
        let built = harness.adapter.build_tx(&request).await.expect("a fee Core would pay");
        // 700 inputs of 67.75 vB each, besides an output and the overhead.
        assert!(built.preview.fee > units(47_425 * 50), "{}", built.preview.fee);
    }
}

#[tokio::test]
async fn only_the_wallets_own_unconfirmed_change_is_spent_before_it_confirms() {
    for params in [BITCOIN, LITECOIN] {
        let wallet = Wallet::new(&params, kind_of(&params), &[200_000]);
        let incoming = Ledger::new().known(&wallet.funding).mempool(&wallet.payment).unconfirmed(
            &wallet.payment,
            0,
            200_000,
        );
        let change = 150_000;
        let own = wallet.spending(
            &wallet.payment,
            0,
            &[(wallet.theirs.script_pubkey(), 40_000), (wallet.ours.script_pubkey(), change)],
        );
        let sent = Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&own)
            .unconfirmed(&own, 1, change);
        for (ledger, is_spent) in [(incoming, false), (sent, true)] {
            let harness = Harness::new(Setup::on(&params));
            ledger.serve(&harness);
            harness.watch(&[wallet.address()]).await.unwrap();
            harness.sync().await.unwrap();
            let built = harness
                .adapter
                .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "2"))
                .await;
            assert_eq!(built.is_ok(), is_spent, "{}: {built:?}", params.chain);
            if let Ok(unsigned) = built {
                assert_eq!(payload(&unsigned).input_kinds.len(), 1);
            }
        }
    }
}

#[tokio::test]
async fn bug_a_payment_on_top_of_a_slower_one_says_when_it_will_confirm() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
    let to = wallet.theirs.address();
    let slow = harness.adapter.build_tx(&harness.request(to, PAYMENT_SAT, "1")).await.unwrap();
    let signed = harness.adapter.sign_tx(&slow, &[wallet.ours.material()]).unwrap();
    let slow = decode(signed.raw.as_bytes());
    let change = slow.output[CHANGE_VOUT as usize].value.to_sat();
    let ledger = Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&slow)
        .unconfirmed(&slow, CHANGE_VOUT, change);
    ledger.serve(&harness);
    harness.sync().await.unwrap();

    let waits = async |harness: &Harness, rate: &str| {
        let request = harness.request(to, PAYMENT_SAT, rate);
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
        let warnings = unsigned.preview.warnings.into_iter().map(|warning| warning.message);
        warnings.filter(|message| message.contains("waits for")).collect::<Vec<String>>()
    };
    assert_eq!(
        waits(&harness, "20").await,
        ["This waits for an earlier unconfirmed transaction that pays a lower fee. Together they \
          pay 10.5 sat/vB, so it confirms later than 20 sat/vB would. Speed up the earlier one \
          first."]
    );
    assert!(waits(&harness, "1").await.is_empty(), "both pay the same");

    // The cursor doesn't say what the earlier one weighs.
    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
    restarted.chain.tip(TIP, BLOCK_UNIX_SECONDS);
    restarted.watch(&[wallet.address()]).await.unwrap();
    assert_eq!(
        waits(&restarted, "20").await,
        ["This waits for an earlier unconfirmed transaction, so it can take longer if that one \
          pays a lower fee."]
    );
}

/// Another wallet on the same seed can spend a stranger's payment before it confirms.
#[tokio::test]
async fn bug_change_on_top_of_a_strangers_unconfirmed_payment_waits_for_it() {
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[200_000]);
    let change = 150_000;
    let outputs = [(wallet.theirs.script_pubkey(), 40_000), (wallet.ours.script_pubkey(), change)];
    let sent = wallet.spending(&wallet.payment, 0, &outputs);
    let waiting = Ledger::new().known(&wallet.funding).mempool(&wallet.payment);
    let settled = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    let harness = Harness::new(Setup::on(&BITCOIN));
    harness.watch(&[wallet.address()]).await.unwrap();
    for (ledger, is_spent) in [(waiting, false), (settled, true)] {
        let ledger = ledger.mempool(&sent).unconfirmed(&sent, CHANGE_VOUT, change);
        ledger.serve(&harness);
        harness.sync().await.unwrap();
        // Has only the cursor to go by.
        let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
        ledger.serve(&restarted);
        restarted.watch(&[wallet.address()]).await.unwrap();
        for harness in [&harness, &restarted] {
            let request = harness.request(wallet.theirs.address(), PAYMENT_SAT, "2");
            match harness.adapter.build_tx(&request).await {
                Ok(unsigned) => {
                    assert!(is_spent, "the stranger can still take the payment back");
                    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
                }
                Err(error) => {
                    assert!(!is_spent, "{error}");
                    assert_eq!(
                        error.to_string(),
                        "0.0015 BTC of the balance comes from payments that are not confirmed yet. \
                         Send it once they confirm."
                    );
                }
            }
        }
    }
}

/// Every send between two addresses of the wallet is an incoming one at the second.
#[tokio::test]
async fn what_the_wallet_moves_between_its_addresses_can_be_spent_at_once() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [first, second, theirs] = [1, 3, 2].map(|seed| harness.key(ScriptKind::P2wpkh, seed));
    let funding = tx_paying(&[(theirs.script_pubkey(), 210_000)]);
    let payment = tx_spending(&funding, 0, &[(first.script_pubkey(), 200_000)]);
    let spend = |parent: &Transaction, vout, by: &TestKey, outputs: &[(ScriptBuf, u64)]| {
        signed_by(&BITCOIN, &[by], &[parent], tx_spending(parent, vout, outputs))
    };
    let moved = spend(&payment, 0, &first, &[(second.script_pubkey(), 190_000)]);
    let outputs = [(theirs.script_pubkey(), 30_000), (second.script_pubkey(), 150_000)];
    let sent = spend(&moved, 0, &second, &outputs);
    ScriptLedger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT, &[&first])
        .pending(&moved, &[&first, &second])
        .pending(&sent, &[&second])
        .unspent(&sent, 1, 0)
        .serve(&harness, &[&first, &second]);
    // The address the transfer only paid comes first.
    harness
        .watch(&[(7, &second), (8, &first)].map(|(id, key)| watched(&BITCOIN, id, key.address())))
        .await
        .unwrap();
    harness.sync().await.unwrap();
    let request = harness.request(theirs.address(), PAYMENT_SAT, "2");
    harness.adapter.build_tx(&request).await.expect("only the wallet can replace either");
}

#[tokio::test]
async fn an_immature_coinbase_output_is_never_selected() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let ours = harness.key(kind_of(&params), 1);
        let theirs = harness.key(kind_of(&params), 2);
        let coinbase = coinbase_paying(ours.script_pubkey(), FUNDING_SAT, Version::TWO);
        assert!(coinbase.is_coinbase());
        let mined = TIP - 10;
        Ledger::new()
            .confirmed(&coinbase, mined)
            .unspent(&coinbase, 0, FUNDING_SAT, mined)
            .serve(&harness);
        harness.watch(&[watched(&params, 7, ours.address())]).await.unwrap();
        harness.sync().await.unwrap();
        assert!(
            harness.drain().iter().any(|event| matches!(
                *event,
                WalletEvent::BalanceChanged(ref update)
                    if update.address_id == 7 && update.balance == units(FUNDING_SAT)
            )),
            "{}: the sync counted the immature coinbase",
            params.chain
        );

        let error = harness
            .adapter
            .build_tx(&harness.request(theirs.address(), PAYMENT_SAT, "2"))
            .await
            .expect_err("the only coin is immature");
        assert_eq!(
            error.to_string(),
            format!(
                "The network locks {} of the balance for {} more blocks.",
                params.chain.format_amount(units(FUNDING_SAT)),
                params.coinbase_maturity - 11
            )
        );
        let quote = harness
            .adapter
            .quote_fee(&harness.request(theirs.address(), PAYMENT_SAT, "2"))
            .await
            .expect("a fee to show beside the refusal");
        assert!(!quote.fee.is_zero());
    }
}

#[tokio::test]
async fn bug_a_send_names_the_coins_the_network_still_locks() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let ours = harness.key(ScriptKind::P2wpkh, 1);
    let theirs = harness.key(ScriptKind::P2wpkh, 2);
    let old = coinbase_paying(ours.script_pubkey(), 900_000, Version::TWO);
    let new = coinbase_paying(ours.script_pubkey(), 800_000, Version::TWO);
    let funding = tx_paying(&[(theirs.script_pubkey(), 60_000)]);
    let payment = tx_spending(&funding, 0, &[(ours.script_pubkey(), 50_000)]);
    Ledger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT)
        .unspent(&payment, 0, 50_000, MINED_AT)
        .confirmed(&old, TIP - 90)
        .unspent(&old, 0, 900_000, TIP - 90)
        .confirmed(&new, TIP - 98)
        .unspent(&new, 0, 800_000, TIP - 98)
        .serve(&harness);
    harness.watch(&[watched(&BITCOIN, 7, ours.address())]).await.unwrap();
    harness.sync().await.unwrap();

    let refused = async |amount: u64| {
        let request = harness.request(theirs.address(), amount, "2");
        harness.adapter.build_tx(&request).await.expect_err("50,000 can be spent")
    };
    let locked = "The network locks 0.017 BTC of the balance for 9 more blocks.";
    assert_eq!(refused(1_000_000).await.to_string(), locked);
    assert!(matches!(refused(9_000_000).await, ChainError::InsufficientFunds { .. }));

    let request = drain(&BITCOIN, theirs.address(), FeeSelection::NORMAL);
    let everything = harness.adapter.build_tx(&request).await.unwrap();
    let warnings: Vec<&str> =
        everything.preview.warnings.iter().map(|warning| warning.message.as_str()).collect();
    assert_eq!(warnings, ["This leaves out 0.017 BTC that the network locks for 9 more blocks."]);
}

#[tokio::test]
async fn bug_a_send_max_says_that_it_leaves_dust_behind() {
    let coins = [1_000_000, 600, 600, 600, 600, 600];
    let (harness, wallet) = synced(Setup::on(&BITCOIN), ScriptKind::P2wpkh, &coins).await;
    let to = wallet.theirs.address();
    let rate = || FeeSelection::Rate { rate: "10".to_owned() };
    let everything = harness.adapter.build_tx(&drain(&BITCOIN, to, rate())).await.unwrap();
    assert_eq!(everything.preview.amount, units(998_900));
    let warnings: Vec<&str> =
        everything.preview.warnings.iter().map(|warning| warning.message.as_str()).collect();
    assert_eq!(
        warnings,
        ["This leaves out 0.00003 BTC in coins worth less than the fee to spend them."]
    );
    harness.adapter.pending_tracker().unwrap().discard(&everything).await.unwrap();

    let exact = harness.adapter.build_tx(&harness.request(to, 998_500, "10")).await.unwrap();
    assert_eq!(exact.preview.fee, units(1_500));
    harness.adapter.pending_tracker().unwrap().discard(&exact).await.unwrap();

    let refused = harness.adapter.build_tx(&harness.request(to, 999_500, "10")).await;
    assert_eq!(
        refused.expect_err("the dust costs more than it adds").to_string(),
        "0.00003 BTC of the balance is in coins worth less than the fee to spend them."
    );
}

#[tokio::test]
async fn an_immature_litecoin_pegout_output_is_never_selected() {
    let [ours, theirs] = [1, 2].map(|seed| test_key(&LITECOIN, ScriptKind::P2wpkh, seed));
    let mut hog_bytes = vec![0x58, 0x20];
    hog_bytes.extend_from_slice(&[0x11; 32]);
    let hog_address = ScriptBuf::from(hog_bytes);
    let previous = tx_paying(&[(hog_address.clone(), 1_000_000_000)]);
    let hogex = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint { txid: previous.compute_txid(), vout: 0 },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![
            TxOut {
                value: bitcoin::Amount::from_sat(1_000_000_000 - FUNDING_SAT),
                script_pubkey: hog_address,
            },
            TxOut {
                value: bitcoin::Amount::from_sat(FUNDING_SAT),
                script_pubkey: ours.script_pubkey(),
            },
        ],
    };
    let plain = serialize(&hogex);
    let (head, tail) = plain.split_at(4);
    let (body, lock_time) = tail.split_at(tail.len() - 4);
    let with_flag = [head, &[0x00, 0x08], body, &[0x00], lock_time].concat();

    let mined = TIP - 2;
    // A node with `-rpcserialversion=1` leaves out the MWEB flag and the empty MWEB body.
    for served in [with_flag, plain] {
        let harness = Harness::new(Setup::on(&LITECOIN));
        harness.chain.tip(TIP, BLOCK_UNIX_SECONDS);
        harness.chain.header(BLOCK_UNIX_SECONDS);
        harness.chain.history(&[(hogex.compute_txid(), i32::try_from(mined).unwrap())]);
        harness.chain.unspent(&[(hogex.compute_txid(), 1, FUNDING_SAT, mined)]);
        harness
            .chain
            .server
            .on(Method::GetTransaction, Answer::Each(vec![quoted(&hex::encode(&served))]));
        harness.queue_transactions(from_ref(&previous));
        harness.watch(&[watched(&LITECOIN, 7, ours.address())]).await.unwrap();
        harness.sync().await.unwrap();
        let emitted = harness.drain();
        assert!(
            emitted.iter().any(|event| matches!(
                *event,
                WalletEvent::BalanceChanged(ref update)
                    if update.address_id == 7 && update.balance == units(FUNDING_SAT)
            )),
            "the sync counted the immature pegout"
        );
        let recorded = records(&emitted);
        let [record] = recorded.as_slice() else { panic!("{recorded:?}") };
        assert_eq!((record.direction, record.amount), (TxDirection::Incoming, units(FUNDING_SAT)));
        assert_eq!(record.counterparty, None, "nobody holds a key to what a HogEx spends");

        let error = harness
            .adapter
            .build_tx(&harness.request(theirs.address(), PAYMENT_SAT, "2"))
            .await
            .expect_err("the only coin is immature");
        assert_eq!(
            error.to_string(),
            "The network locks 0.005 LTC of the balance for 3 more blocks."
        );
    }
}

#[tokio::test]
async fn the_preview_describes_the_payload_in_the_chains_own_unit() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let unsigned = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_SAT, "2"))
            .await
            .unwrap();
        let payload = payload(&unsigned);

        assert_eq!(unsigned.preview.asset, AssetId::Native(params.chain));
        let detail = |label: &str| {
            unsigned
                .preview
                .details
                .iter()
                .find(|row| row.label == label)
                .map(|row| row.value.clone())
        };
        assert_eq!(
            detail("Fee"),
            Some(format!(
                "{} {}",
                payload.fee.format(params.chain.native_decimals()),
                params.chain.coin().symbol()
            ))
        );
        assert!(
            detail("Fee rate")
                .is_some_and(|rate| rate.ends_with(&format!(" {}", params.fee_rate_unit))),
            "{:?}",
            detail("Fee rate")
        );
    }
}

#[tokio::test]
async fn bug_a_payment_is_final_for_a_server_one_block_behind_the_last_pass() {
    for params in [BITCOIN, LITECOIN, BITCOIN_CASH] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let request = harness.request(wallet.theirs.address(), PAYMENT_SAT, "2");
        for (reported, expected) in
            [(Some(TIP - 1), TIP - 1), (Some(TIP + 3), TIP), (Some(TIP), TIP), (None, TIP)]
        {
            match reported {
                Some(height) => harness.chain.tip(height, BLOCK_UNIX_SECONDS),
                None => harness.serve(Method::HeadersSubscribe, "null"),
            }
            let unsigned = harness.adapter.build_tx(&request).await.unwrap();
            let lock_time = payload(&unsigned).tx.lock_time.to_consensus_u32();
            let expected = if params.has_height_locktime { expected } else { 0 };
            assert_eq!(lock_time, expected, "{} {reported:?}", params.chain);
            harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
        }
    }
}

#[tokio::test]
async fn an_ordinary_payment_has_no_warnings() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[50_000_000]).await;
        let to = wallet.theirs.address();
        let request =
            TxRequestBuilder::new(7, to, AssetId::Native(params.chain), units(10_000_000)).build();
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        assert_eq!(unsigned.preview.warnings, [], "{}", params.chain);
    }
}
