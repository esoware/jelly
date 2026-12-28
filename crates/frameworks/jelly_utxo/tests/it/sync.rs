use std::collections::BTreeMap;
use std::future::pending;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::block::{Header, Version};
use bitcoin::consensus::serialize;
use bitcoin::hashes::Hash as _;
use bitcoin::script::PushBytesBuf;
use bitcoin::secp256k1::{SecretKey, ecdsa::Signature};
use bitcoin::{
    CompactTarget, OutPoint, ScriptBuf, Transaction, TxMerkleNode, Witness, transaction,
};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, Clock as _, CursorBytes, CursorScope,
    CursorStore as _, Deadline, EventSink, FeeSelection, ScriptKind, TxDetection, TxDirection,
    TxId, TxOutcome, TxRecord, TxSource, TxWarningKind, UnsignedTx, WalletEvent, confirmations,
    test_util::{ControlledCursorStore, FakeEventSink, MemoryCursorStore, balances, records},
};
use jelly_electrum::{
    Method,
    test_util::{Answer, script_hash},
};
use jelly_utxo::{
    UtxoParams,
    test_util::{
        BLOCK_UNIX_SECONDS, MINED_AT, TIP, TestKey, UNKNOWN_TX, claimed, cursor_summary, signed_by,
        test_key, tx_paying, tx_spending, tx_spending_each, units,
    },
};
use serde_json::Value;
use tokio::time::timeout;

use crate::common::{
    BITCOIN, BITCOIN_CASH, CHAINS, DOGECOIN, Harness, LITECOIN, Ledger, MINED_LATER,
    REFUSED_HISTORY, ScriptLedger, Setup, Wallet, checkpoint_header, coinbase_paying, decode,
    drain, genesis_header, kind_of, payload, quoted, serve_transactions, synced, watched,
};

const FUNDING_SAT: u64 = 190_000;

#[tokio::test]
async fn a_replacement_a_discarded_pass_reported_is_reported_again_by_the_next_pass() {
    replays_a_discarded_replacement(false).await;
}

#[tokio::test]
async fn a_replacement_a_discarded_pass_reported_is_reported_again_once_it_confirms() {
    replays_a_discarded_replacement(true).await;
}

async fn replays_a_discarded_replacement(should_confirm: bool) {
    let cursors = Arc::new(ControlledCursorStore::default());
    let harness = Harness::with_store(
        Setup::on(&BITCOIN),
        Arc::new(MemoryCursorStore::new()),
        Arc::<ControlledCursorStore>::clone(&cursors),
    );
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let [original, replacement] = [170_000, 160_000].map(|value| {
        wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), value)])
    });
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&original)
        .serve(&harness);
    harness.watch(&[wallet.address()]).await.expect("the address is watchable");
    harness.sync().await.expect("the first pass succeeds");
    assert!(
        harness
            .events
            .records()
            .iter()
            .any(|row| row.txid.value() == original.compute_txid().to_string()),
        "initial pending row is reported"
    );
    cursors.commit().await;
    let baseline = cursors
        .load_scan(CursorScope::Address(7), BITCOIN.scan_stream)
        .await
        .expect("the store reads");

    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&replacement)
        .serve(&harness);
    harness.sync().await.expect("the replacing pass succeeds");
    let lost = harness.drain();
    assert!(
        records(&lost).iter().any(|row| row.txid.value() == replacement.compute_txid().to_string()),
        "replacement is reported"
    );
    assert!(
        records(&lost).iter().any(|row| row.txid.value() == original.compute_txid().to_string()
            && row.outcome == TxOutcome::Replaced),
        "original is settled in the lost window"
    );
    cursors.discard();
    assert_eq!(
        cursors
            .load_scan(CursorScope::Address(7), BITCOIN.scan_stream)
            .await
            .expect("the store reads"),
        baseline,
        "discard leaves coverage unchanged"
    );
    if should_confirm {
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(&replacement, MINED_LATER)
            .serve(&harness);
    }

    harness.sync().await.expect("the replaying pass succeeds");
    let replay = harness.drain();
    let rows = records(&replay);
    assert!(
        rows.iter().any(|row| row.txid.value() == replacement.compute_txid().to_string()
            && row.height.value() == should_confirm.then_some(u64::from(MINED_LATER))
            && row.amount == units(160_000)
            && row.fee == Some(units(30_000))),
        "uncommitted replacement must replay even without wallet change: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.txid.value() == original.compute_txid().to_string()
            && row.outcome == TxOutcome::Replaced),
        "lost conflict settlement must replay: {rows:?}"
    );
    cursors.commit().await;
    harness.sync().await.expect("the committed pass succeeds");
    assert!(harness.events.records().is_empty(), "committed confirmation stays quiet");
}

#[tokio::test]
async fn a_watch_set_reads_the_cursors_of_only_the_addresses_it_admits() {
    let cursors = Arc::new(ControlledCursorStore::default());
    let harness = Harness::with_store(
        Setup::on(&BITCOIN),
        Arc::new(MemoryCursorStore::new()),
        Arc::<ControlledCursorStore>::clone(&cursors),
    );
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    wallet.ledger().serve(&harness);
    let addresses = [wallet.address()];
    harness.watch(&addresses).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 1, "initial admission validates coverage");
    harness.watch(&addresses).await.unwrap();
    let (first, second) = tokio::join!(harness.watch(&addresses), harness.watch(&addresses));
    first.unwrap();
    second.unwrap();
    assert_eq!(
        cursors.scan_read_count(),
        1,
        "unchanged concurrent refreshes must not reload admitted cursors"
    );
    harness.sync().await.unwrap();
    assert_eq!(cursors.scan_read_count(), 2, "sync reloads committed coverage");
    cursors.commit().await;
    harness.watch(&[]).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 2);
    harness.watch(&addresses).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 3, "re-admission validates again");
    harness.sync().await.unwrap();
    assert_eq!(cursors.scan_read_count(), 4);
}

#[tokio::test]
async fn a_failed_cursor_read_admits_nothing() {
    let cursors = Arc::new(ControlledCursorStore::default());
    let harness = Harness::with_store(
        Setup::on(&BITCOIN),
        Arc::new(MemoryCursorStore::new()),
        Arc::<ControlledCursorStore>::clone(&cursors),
    );
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    cursors.scan_failure().store(true, Ordering::SeqCst);
    harness.watch(&[wallet.address()]).await.unwrap_err();
    cursors.scan_failure().store(false, Ordering::SeqCst);
    harness.watch(&[wallet.address()]).await.unwrap();
    assert_eq!(cursors.scan_read_count(), 2, "failed admission did not publish the watch");
}

#[tokio::test]
async fn one_pass_reports_the_balance_the_history_and_the_cursor() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        wallet.ledger().serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();

        let progress = harness.sync().await.unwrap();
        assert_eq!(progress.chain, params.chain);
        assert_eq!(progress.tip_height, Some(u64::from(TIP)));
        assert!(progress.is_history_complete);

        let emitted = harness.drain();
        let records = records(&emitted);
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.txid.value(), wallet.payment.compute_txid().to_string());
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.asset, AssetId::Native(params.chain));
        assert_eq!(record.amount, units(FUNDING_SAT));
        assert_eq!(record.fee, None, "the sender paid the fee");
        assert_eq!(record.detection, TxDetection::Full);
        assert_eq!(record.counterparty.as_deref(), Some(wallet.theirs.address()));
        assert_eq!(record.confirmations, confirmations(Some(u64::from(MINED_AT)), u64::from(TIP)));
        assert_eq!(record.height.value(), Some(u64::from(MINED_AT)));
        assert_eq!(record.timestamp, Some(i64::from(BLOCK_UNIX_SECONDS)));

        assert!(emitted.iter().any(|event| matches!(
            *event,
            WalletEvent::BalanceChanged(ref update)
                if update.address_id == 7 && update.balance == units(FUNDING_SAT)
        )));
        assert!(
            !emitted.iter().any(|event| {
                matches!(*event, WalletEvent::TxConfirmed(_) | WalletEvent::TxDropped(_))
            }),
            "a record a hundred blocks down is not one anything is waiting on"
        );

        let stored = harness
            .cursors
            .load_scan(CursorScope::Address(7), params.scan_stream)
            .await
            .unwrap()
            .expect("a cursor was written for the address");
        let (balance, coins) = stored.with_bytes(cursor_summary).expect("the cursor decodes");
        assert_eq!(balance, units(FUNDING_SAT));
        assert_eq!(coins, 1);
    }
}

#[tokio::test]
async fn a_confirmation_is_announced_only_while_the_record_is_still_shallow() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        let shallow = TIP - 2;
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, shallow)
            .unspent(&wallet.payment, 0, FUNDING_SAT, shallow)
            .serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();
        harness.sync().await.unwrap();

        let emitted = harness.drain();
        let confirmed: Vec<TxId> = emitted
            .iter()
            .filter_map(|event| match *event {
                WalletEvent::TxConfirmed(ref txid) => Some(txid.clone()),
                WalletEvent::BalanceChanged(_)
                | WalletEvent::TxUpdated(_)
                | WalletEvent::TxDetected(_)
                | WalletEvent::TxDropped(_)
                | WalletEvent::TxRetracted(_)
                | WalletEvent::SyncProgress(_)
                | WalletEvent::ControlChanged(_) => None,
            })
            .collect();
        let announced = TxId::new(params.chain, wallet.payment.compute_txid().to_string());
        assert_eq!(confirmed, [announced], "the tip is two blocks above the record");
    }
}

#[tokio::test]
async fn an_unchanged_history_restores_the_unspent_set_without_refetching() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        harness.forget_calls();

        harness.sync().await.unwrap();
        assert_eq!(harness.calls(Method::GetTransaction), 0, "nothing was refetched");
        assert_eq!(harness.calls(Method::ListUnspent), 0);
        assert!(
            harness.events.records().is_empty(),
            "nothing was refetched, so nothing was reclassified"
        );

        let unsigned = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .unwrap();
        assert_eq!(unsigned.chain(), params.chain);
    }
}

fn downloaded(harness: &Harness) -> Vec<String> {
    harness
        .chain
        .server
        .calls_to(Method::GetTransaction)
        .iter()
        .map(|call| {
            let params: Value = serde_json::from_str(&call.params).expect("a request's params");
            params[0].as_str().expect("the requested txid").to_owned()
        })
        .collect()
}

#[tokio::test]
async fn a_moved_history_downloads_and_reports_only_what_is_new() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let spend = wallet.spending(
            &wallet.payment,
            0,
            &[(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 130_000)],
        );
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(&spend, MINED_LATER)
            .unspent(&spend, 1, 130_000, MINED_LATER)
            .serve(&harness);
        harness.forget_calls();
        harness.sync().await.unwrap();

        assert_eq!(
            downloaded(&harness),
            vec![spend.compute_txid().to_string(), wallet.payment.compute_txid().to_string()],
            "{}: the new transaction, then the one parent that prices it",
            params.chain
        );
        let emitted = harness.drain();
        let records = records(&emitted);
        assert_eq!(records.len(), 1, "{}: {records:?}", params.chain);
        let record = &records[0];
        assert_eq!(record.txid.value(), spend.compute_txid().to_string());
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(record.amount, units(50_000));
        assert_eq!(record.fee, Some(units(FUNDING_SAT - 50_000 - 130_000)));
    }
}

#[tokio::test]
async fn a_send_this_session_decoded_confirms_without_a_download() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let spend = wallet.spending(
            &wallet.payment,
            0,
            &[(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 130_000)],
        );
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&spend)
            .unconfirmed(&spend, 1, 130_000)
            .serve(&harness);
        harness.sync().await.unwrap();
        harness.drain();

        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(&spend, MINED_LATER)
            .unspent(&spend, 1, 130_000, MINED_LATER)
            .serve(&harness);
        harness.forget_calls();
        harness.sync().await.unwrap();

        assert!(downloaded(&harness).is_empty(), "{}: {:?}", params.chain, downloaded(&harness));
        let emitted = harness.drain();
        let records = records(&emitted);
        assert_eq!(records.len(), 1, "{}: {records:?}", params.chain);
        let record = &records[0];
        assert_eq!(record.txid.value(), spend.compute_txid().to_string());
        assert_eq!(record.height.value(), Some(u64::from(MINED_LATER)));
        assert_eq!(record.timestamp, Some(i64::from(BLOCK_UNIX_SECONDS)));
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(record.amount, units(50_000));
        assert_eq!(record.fee, Some(units(FUNDING_SAT - 50_000 - 130_000)));
        assert!(record.source == TxSource::Whole, "{}", params.chain);
        assert!(emitted.iter().any(|event| matches!(
            *event,
            WalletEvent::BalanceChanged(ref update) if update.balance == units(130_000)
        )));
    }
}

#[tokio::test]
async fn an_address_with_no_history_syncs_to_an_empty_set() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        Ledger::new().serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();
        harness.sync().await.unwrap();

        assert!(harness.drain().iter().any(|event| matches!(
            *event,
            WalletEvent::BalanceChanged(ref update) if update.balance == Amount::ZERO
        )));
        let error = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .expect_err("there is nothing to spend");
        assert!(
            matches!(error, ChainError::InsufficientFunds { available, .. } if available == Amount::ZERO),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_short_transaction_batch_fails_the_pass_and_persists_nothing() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        Ledger::new()
            .unfetchable(&wallet.payment, MINED_AT)
            .unspent(&wallet.payment, 0, FUNDING_SAT, MINED_AT)
            .serve(&harness);
        harness.chain.server.always(Method::GetTransaction, Answer::Each(Vec::new()));
        harness.watch(&[wallet.address()]).await.unwrap();

        let outcome = harness.sync().await;
        assert!(
            matches!(outcome, Err(ChainError::EndpointsDown { .. })),
            "{}: a short answer must not become an empty history: {outcome:?}",
            params.chain
        );
        assert!(
            harness
                .cursors
                .load_scan(CursorScope::Address(7), params.scan_stream)
                .await
                .unwrap()
                .is_none(),
            "no cursor may advance past data that never arrived"
        );
        assert!(harness.cursors.is_empty());
    }
}

#[tokio::test]
async fn a_server_on_the_other_chain_is_refused_before_it_is_asked_anything_else() {
    for (params, other) in [(BITCOIN, LITECOIN), (LITECOIN, BITCOIN)] {
        let setup = Setup { genesis_hex: genesis_header(&other), ..Setup::on(&params) };
        let harness = Harness::new(setup);
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        wallet.ledger().serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();

        let error = harness
            .sync()
            .await
            .expect_err("a server on the other chain is not a server on this one");
        assert!(matches!(error, ChainError::EndpointsDown { .. }), "{}: {error}", params.chain);
        assert_eq!(harness.calls(Method::GetHistory), 0, "nothing was asked of it");
    }
}

#[tokio::test]
async fn a_server_on_a_chain_that_shares_litecoins_block_zero_is_refused_at_the_checkpoint() {
    let elsewhere = Header {
        version: Version::ONE,
        prev_blockhash: LITECOIN.electrum_chain().genesis,
        merkle_root: TxMerkleNode::from_byte_array([0x46; 32]),
        time: 1_366_156_800,
        bits: CompactTarget::from_consensus(0x1e0f_fff0),
        nonce: 0,
    };
    let setup =
        Setup { checkpoint_hex: Some(hex::encode(serialize(&elsewhere))), ..Setup::on(&LITECOIN) };
    assert_eq!(setup.genesis_hex, genesis_header(&LITECOIN), "block zero agrees");
    let harness = Harness::new(setup);
    let wallet = Wallet::new(&LITECOIN, kind_of(&LITECOIN), &[FUNDING_SAT]);
    Ledger::new().serve(&harness);
    harness.watch(&[wallet.address()]).await.unwrap();

    let outcome = harness.sync().await;
    assert!(
        matches!(outcome, Err(ChainError::EndpointsDown { .. })),
        "a server whose chain parts from Litecoin's after block zero should be refused, but the \
         pass ran against it and returned {outcome:?}"
    );
    assert_eq!(
        harness.calls(Method::GetHistory),
        0,
        "the other chain's server was asked for the wallet's history"
    );
}

#[tokio::test]
async fn a_pass_releases_the_claims_whose_coins_have_been_spent() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .unwrap();
        assert_eq!(claimed(&harness.adapter).len(), 1);

        let spend =
            wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 100_000)]);
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(&spend, MINED_LATER)
            .serve(&harness);

        harness.sync().await.unwrap();
        assert!(claimed(&harness.adapter).is_empty(), "the coin is gone, so the claim is too");
    }
}

#[tokio::test]
async fn a_built_transaction_keeps_its_claim_across_a_watch_set_replacement() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let send = harness.request(wallet.theirs.address(), 50_000, "2");
        harness.adapter.build_tx(&send).await.unwrap();
        assert_eq!(claimed(&harness.adapter).len(), 1);

        harness.watch(&[wallet.address()]).await.unwrap();
        assert_eq!(claimed(&harness.adapter).len(), 1, "the same watch set, the same claim");
        let error = harness
            .adapter
            .build_tx(&send)
            .await
            .expect_err("a coin committed to a pending transaction is not spendable twice");
        assert!(
            matches!(error, ChainError::InsufficientFunds { available, .. } if available == Amount::ZERO),
            "{error}"
        );
    }
}

#[tokio::test]
async fn an_address_the_watch_set_lost_can_no_longer_send() {
    for params in CHAINS {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .unwrap();

        harness.watch(&[]).await.unwrap();
        let error = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .expect_err("the address is no longer watched");
        assert!(
            matches!(error, ChainError::InvalidInput { detail: ref message, .. }
                if message == "This address is no longer available in this wallet."),
            "{}: {error}",
            params.chain
        );
    }
}

#[tokio::test]
async fn an_asset_from_another_chain_is_refused() {
    for (params, other) in [(BITCOIN, LITECOIN), (LITECOIN, BITCOIN)] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let mut foreign = harness.request(wallet.theirs.address(), 50_000, "2");
        foreign.asset = AssetId::Native(other.chain);
        let error = harness.adapter.quote_fee(&foreign).await.expect_err("another chain's coin");
        assert!(matches!(error, ChainError::Unsupported(_)), "{error}");
        assert!(error.to_string().contains(params.chain.display_name()), "{error}");
    }
}

#[derive(Debug)]
struct StallingSink {
    stalled_address_id: i64,
    inner: FakeEventSink,
}

#[async_trait]
impl EventSink for StallingSink {
    async fn emit(&self, event: WalletEvent) {
        if matches!(event, WalletEvent::TxDetected(ref record) if record.address_id == self.stalled_address_id)
        {
            pending::<()>().await;
        }
        self.inner.emit(event).await;
    }

    fn try_emit(&self, event: WalletEvent) {
        self.inner.try_emit(event);
    }
}

#[tokio::test(start_paused = true)]
async fn a_pass_cut_after_one_cursor_advanced_never_leaves_a_build_on_spent_coins() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        let other = harness.key(kind_of(&params), 3);
        let addresses = [wallet.address(), watched(&params, 8, other.address())];
        wallet.ledger().serve(&harness);
        harness.watch(&addresses).await.unwrap();
        harness.sync().await.unwrap();

        let spend = wallet.spending(
            &wallet.payment,
            0,
            &[(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 130_000)],
        );
        let moved = Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(&spend, MINED_LATER)
            .unspent(&spend, 1, 130_000, MINED_LATER);
        moved.serve(&harness);
        let stalling = StallingSink { stalled_address_id: 8, inner: FakeEventSink::new() };
        let deadline = harness.clock.deadline_in(Duration::from_millis(300));
        let pass = harness.adapter.sync(deadline, &stalling);
        let cut = timeout(Duration::from_secs(1), pass).await;
        assert!(cut.is_err(), "{}: the pass was cut at the second address", params.chain);
        let stored = harness
            .cursors
            .load_scan(CursorScope::Address(7), params.scan_stream)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.with_bytes(cursor_summary).map(|(balance, _)| balance),
            Some(units(130_000)),
            "the first address's cursor already holds the change"
        );

        moved.serve(&harness);
        harness.sync().await.unwrap();
        let unsigned = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), 50_000, "2"))
            .await
            .unwrap();
        let spent: Vec<OutPoint> =
            payload(&unsigned).tx.input.iter().map(|txin| txin.previous_output).collect();
        assert_eq!(
            spent,
            vec![OutPoint { txid: spend.compute_txid(), vout: 1 }],
            "{}: the build spends a coin the chain has already spent",
            params.chain
        );
    }
}

#[tokio::test]
async fn a_pass_out_of_time_before_it_fetched_anything_fails_unless_nothing_needed_fetching() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        wallet.ledger().serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();

        let late = harness.adapter.sync(Deadline::EXPIRED, &harness.events).await;
        assert!(
            matches!(late, Err(ChainError::EndpointsDown { .. })),
            "{}: a pass that got nowhere must wait out a backoff: {late:?}",
            params.chain
        );
        assert_eq!(harness.calls(Method::GetTransaction), 0);

        harness.sync().await.unwrap();
        let quiet = harness.adapter.sync(Deadline::EXPIRED, &harness.events).await.unwrap();
        assert!(quiet.is_history_complete, "{}", params.chain);
    }
}

#[tokio::test]
async fn a_quiet_pass_keeps_the_depths_the_previous_one_established() {
    // Bitcoin stands in for every table that replaces.
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let known = TxId::new(BITCOIN.chain, wallet.payment.compute_txid().to_string());
    let bump = harness.adapter.fee_bump().expect("the adapter plans replacements");
    let error = bump.quote_bump(&known, &FeeSelection::NORMAL).await.expect_err("it is in a block");
    assert!(error.to_string().contains("already confirmed"), "{error}");

    harness.sync().await.unwrap();
    let error = bump
        .quote_bump(&known, &FeeSelection::NORMAL)
        .await
        .expect_err("a quiet pass does not forget that");
    assert!(error.to_string().contains("already confirmed"), "{error}");
}

#[derive(Debug, Default)]
struct FullSink {
    is_full: AtomicBool,
    inner: FakeEventSink,
}

#[async_trait]
impl EventSink for FullSink {
    async fn emit(&self, event: WalletEvent) {
        self.inner.emit(event).await;
    }

    fn try_emit(&self, event: WalletEvent) {
        if !self.is_full.load(Ordering::SeqCst) {
            self.inner.try_emit(event);
        }
    }
}

#[tokio::test]
async fn a_balance_update_a_full_queue_dropped_is_sent_again_by_a_later_pass() {
    for params in CHAINS {
        let harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
        wallet.ledger().serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();

        let sink = FullSink { is_full: AtomicBool::new(true), inner: FakeEventSink::new() };
        harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        sink.is_full.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            harness.adapter.sync(harness.deadline(), &sink).await.unwrap();
        }

        let balances: Vec<Amount> = balances(&sink.inner.drain())
            .into_iter()
            .filter(|(address_id, _, _)| *address_id == 7)
            .map(|(_, _, balance)| balance)
            .collect();
        assert!(
            balances.contains(&units(FUNDING_SAT)),
            "{}: the address holds {FUNDING_SAT}, but after the first pass's balance update was \
             dropped no later pass reported it again, so the engine keeps a stale balance: \
             {balances:?}",
            params.chain
        );
    }
}

/// A stranger pays two addresses at once, and they pay one back together.
struct Pooled {
    keys: [TestKey; 2],
    ledger: ScriptLedger,
}

impl Pooled {
    fn new(params: &UtxoParams, has_first_paid_first: bool) -> Self {
        let kind = kind_of(params);
        let [first, second, theirs] = [1, 3, 2].map(|seed| test_key(params, kind, seed));
        let root = tx_paying(&[(theirs.script_pubkey(), 200_000)]);
        let deposit = tx_spending(
            &root,
            0,
            &[(first.script_pubkey(), 60_000), (second.script_pubkey(), 70_000)],
        );
        let mut spent = [0, 1].map(|vout| OutPoint { txid: deposit.compute_txid(), vout });
        if !has_first_paid_first {
            spent.reverse();
        }
        let outputs = [(theirs.script_pubkey(), 120_000), (first.script_pubkey(), 9_000)];
        let unsigned = tx_spending_each(&spent, &outputs);
        let payment = signed_by(params, &[&first, &second], &[&deposit], unsigned);
        let ledger = ScriptLedger::new()
            .known(&root)
            .confirmed(&deposit, MINED_AT, &[&first, &second])
            .confirmed(&payment, MINED_LATER, &[&first, &second])
            .unspent(&payment, 1, MINED_LATER);
        Self { keys: [first, second], ledger }
    }

    /// The rows the engine's store ends up with after a pass over `ids`.
    async fn sync(&self, harness: &Harness, ids: &[i64]) -> BTreeMap<(i64, String), TxRecord> {
        self.ledger.serve(harness, &self.keys.each_ref());
        let addresses: Vec<_> = [7, 8]
            .into_iter()
            .zip(&self.keys)
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, key)| watched(&harness.params, id, key.address()))
            .collect();
        harness.watch(&addresses).await.expect("the addresses are watched");
        let progress = harness.sync().await.expect("a pass");
        assert!(progress.is_history_complete, "one pass reads it all");
        let records = harness.records();
        assert!(
            records.iter().all(|record| record.source == TxSource::Whole),
            "a stored fee would stay"
        );
        records
            .into_iter()
            .map(|record| ((record.address_id, record.txid.value().to_owned()), record))
            .collect()
    }
}

#[tokio::test]
async fn a_change_of_addresses_leaves_the_records_a_first_sync_would_make() {
    let changes: [(&[i64], &[i64]); 4] =
        [(&[7], &[7, 8]), (&[8], &[7, 8]), (&[7, 8], &[7]), (&[7, 8], &[8])];
    for params in CHAINS {
        for (before, after) in changes {
            for has_first_paid_first in [true, false] {
                let wallet = Pooled::new(&params, has_first_paid_first);
                let expected = wallet.sync(&Harness::new(Setup::on(&params)), after).await;

                let harness = Harness::new(Setup::on(&params));
                let mut rows = wallet.sync(&harness, before).await;
                rows.extend(wallet.sync(&harness, after).await);
                rows.retain(|(address_id, _), _| after.contains(address_id));
                assert_eq!(rows, expected, "{} {before:?} {after:?}", params.chain);

                harness.forget_calls();
                assert!(wallet.sync(&harness, after).await.is_empty());
                assert_eq!(harness.calls(Method::GetTransaction), 0, "they are read again once");
            }
        }
    }
}

/// Version 6, before a cursor said which transactions the wallet's addresses share.
const UNSHARED_VERSION: u32 = 6;

#[tokio::test]
async fn an_upgrade_corrects_the_records_of_addresses_first_synced_apart() {
    for params in CHAINS {
        let wallet = Pooled::new(&params, false);
        let expected = wallet.sync(&Harness::new(Setup::on(&params)), &[7, 8]).await;

        let cursors = Arc::new(MemoryCursorStore::new());
        let mut rows = BTreeMap::new();
        for id in [7, 8] {
            let apart = Harness::new(Setup::on(&params));
            rows.extend(wallet.sync(&apart, &[id]).await);
            let scope = CursorScope::Address(id);
            let cursor = apart.cursors.load_scan(scope, params.scan_stream).await.unwrap().unwrap();
            let mut bytes = cursor.with_bytes(<[u8]>::to_vec);
            bytes.truncate(bytes.len() - 8);
            bytes[..4].copy_from_slice(&UNSHARED_VERSION.to_le_bytes());
            cursors.advance(scope, params.scan_stream, CursorBytes::new(bytes)).await.unwrap();
        }
        assert_ne!(rows, expected);
        let upgraded = Harness::over(Setup::on(&params), cursors);
        rows.extend(wallet.sync(&upgraded, &[7, 8]).await);
        assert_eq!(rows, expected, "{}", params.chain);
    }
}

#[tokio::test]
async fn bug_a_mined_send_a_reorg_replaced_with_another_is_no_longer_reported_as_mined() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let [orphaned, mined] = [170_000, 160_000].map(|value| {
        wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), value)])
    });
    for tx in [&orphaned, &mined] {
        harness.drain();
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(tx, MINED_LATER)
            .serve(&harness);
        harness.sync().await.unwrap();
    }

    let emitted = harness.drain();
    let orphaned = orphaned.compute_txid().to_string();
    let is_taken_back = emitted.iter().any(
        |event| matches!(*event, WalletEvent::TxDropped(ref txid) if txid.value() == orphaned),
    ) || records(&emitted)
        .iter()
        .any(|record| record.txid.value() == orphaned && record.outcome == TxOutcome::Replaced);
    assert!(
        is_taken_back,
        "both sends spend one coin and only the second is still in the chain, so the first should \
         stop showing as confirmed, but the pass reported only {emitted:?}"
    );
}

#[tokio::test]
async fn bug_a_coin_one_server_misstated_counts_again_once_a_server_states_it_right() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2pkh, &[FUNDING_SAT]);
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .unspent(&wallet.payment, 0, FUNDING_SAT + 1, MINED_AT)
        .serve(&harness);
    harness.watch(&[wallet.address()]).await.unwrap();
    harness.sync().await.unwrap();
    let dropped = balances(&harness.drain()).last().map(|(_, _, balance)| *balance);
    assert_eq!(dropped, Some(Amount::ZERO), "an inflated coin is dropped rather than spent");

    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();
    let reported = balances(&harness.drain()).last().map(|(_, _, balance)| *balance);
    assert_eq!(
        reported,
        Some(units(FUNDING_SAT)),
        "the pass that dropped the misstated coin should leave it for the next one to read again"
    );
}

#[tokio::test]
async fn bug_a_send_never_silently_spends_the_coin_of_another_still_pending() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let send = harness.request(wallet.theirs.address(), 50_000, "2");
    let unsigned = harness.adapter.build_tx(&send).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let first = decode(signed.raw.as_bytes());
    let spent = first.input[0].previous_output;
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&first)
        .unconfirmed(&first, 1, first.output[1].value.to_sat())
        .serve(&harness);
    harness.sync().await.unwrap();

    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();
    let is_silent = harness.adapter.build_tx(&send).await.is_ok_and(|unsigned| {
        payload(&unsigned).tx.input.iter().any(|txin| txin.previous_output == spent)
            && !unsigned
                .preview
                .warnings
                .iter()
                .any(|warning| warning.kind == TxWarningKind::Replacement)
    });
    assert!(
        !is_silent,
        "a server that never took the first send doesn't end it, so a second one that spends its \
         coin {spent} should be refused or say that it replaces the first"
    );
}

/// `ElectrumX` refuses a script with more than about `MAX_SEND / 99` transactions, 10,100 by
/// default, and Blockstream's electrs one with more than 500.
#[tokio::test]
async fn bug_an_address_whose_history_is_refused_does_not_hide_the_next_ones_balance() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let busy = harness.key(kind_of(&BITCOIN), 3);
    ScriptLedger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT, &[&wallet.ours])
        .unspent(&wallet.payment, 0, MINED_AT)
        .serve(&harness, &[&busy, &wallet.ours]);
    let listed =
        format!(r#"[{{"tx_hash":"{}","height":{MINED_AT}}}]"#, wallet.payment.compute_txid());
    harness.chain.server.always(
        Method::GetHistory,
        Answer::Keyed(BTreeMap::from([
            (script_hash(&busy.script_pubkey()), REFUSED_HISTORY.to_owned()),
            (script_hash(&wallet.ours.script_pubkey()), listed),
        ])),
    );
    let addresses =
        [watched(&BITCOIN, 7, busy.address()), watched(&BITCOIN, 8, wallet.ours.address())];
    harness.watch(&addresses).await.unwrap();

    let outcome = harness.sync().await;
    let reported = balances(&harness.drain());
    assert!(
        reported.contains(&(8, AssetId::Native(BITCOIN.chain), units(FUNDING_SAT))),
        "the server refuses only address 7's history, so address 8 should still report its \
         balance, but the pass reported {reported:?} and ended with {outcome:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn bug_what_a_slow_server_answered_in_time_is_kept_for_the_next_pass() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, theirs] = [1, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&vec![(theirs.script_pubkey(), 2_000); 41]);
    let payments: Vec<Transaction> =
        (0..41).map(|vout| tx_spending(&funding, vout, &[(ours.script_pubkey(), 1_000)])).collect();
    payments
        .iter()
        .fold(Ledger::new(), |ledger, payment| ledger.confirmed(payment, MINED_AT))
        .serve(&harness);
    // A timeout drops the connection, and each new one asks for these again.
    let proof = [genesis_header(&BITCOIN), checkpoint_header(&BITCOIN).unwrap()];
    let proof = proof.map(|header| quoted(&header)).to_vec();
    harness.chain.server.always(Method::BlockHeader, Answer::Each(proof));
    harness.watch(&[watched(&BITCOIN, 7, ours.address())]).await.unwrap();

    let batch = Answer::Keyed(
        payments
            .iter()
            .chain([&funding])
            .map(|tx| (tx.compute_txid().to_string(), quoted(&hex::encode(serialize(tx)))))
            .collect(),
    );
    harness.chain.server.always(Method::GetTransaction, Answer::Silence);
    let mut outcomes = Vec::new();
    for _ in 0..5 {
        for _ in 0..2 {
            harness.chain.server.on(Method::GetTransaction, batch.clone());
        }
        harness.clock.advance(Duration::from_secs(60));
        outcomes.push(harness.sync().await);
    }
    assert!(
        outcomes.iter().flatten().any(|progress| progress.is_history_complete),
        "the server answers two batches of twenty before a pass gives up on it, so two passes are \
         enough for 42 transactions, but after five the history is still unread: {:?}",
        outcomes.last()
    );
}

#[tokio::test]
async fn an_address_the_server_refuses_keeps_what_the_last_pass_read() {
    for refusing in [Method::GetHistory, Method::ListUnspent] {
        let harness = Harness::new(Setup::on(&BITCOIN));
        let [busy, ours, theirs] = [3, 1, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
        let funding = tx_paying(&vec![(theirs.script_pubkey(), 10_000); 3]);
        let pay = |vout, key: &TestKey| {
            tx_spending(&funding, vout, &[(key.script_pubkey(), 9_000 - u64::from(vout))])
        };
        let (first, second, third) = (pay(0, &busy), pay(1, &busy), pay(2, &ours));
        let ledger = ScriptLedger::new()
            .known(&funding)
            .confirmed(&first, MINED_AT, &[&busy])
            .unspent(&first, 0, MINED_AT);
        let keys = [&busy, &ours];
        ledger.serve(&harness, &keys);
        let addresses =
            [watched(&BITCOIN, 7, busy.address()), watched(&BITCOIN, 8, ours.address())];
        harness.watch(&addresses).await.unwrap();
        harness.sync().await.unwrap();
        harness.drain();

        let moved = ledger
            .confirmed(&second, MINED_LATER, &[&busy])
            .unspent(&second, 0, MINED_LATER)
            .confirmed(&third, MINED_LATER, &[&ours])
            .unspent(&third, 0, MINED_LATER);
        moved.serve(&harness, &keys);
        let txid = third.compute_txid();
        let answer = if refusing == Method::GetHistory {
            format!(r#"[{{"tx_hash":"{txid}","height":{MINED_LATER}}}]"#)
        } else {
            format!(r#"[{{"tx_hash":"{txid}","tx_pos":0,"value":8998,"height":{MINED_LATER}}}]"#)
        };
        harness.chain.server.always(
            refusing,
            Answer::Keyed(BTreeMap::from([
                (script_hash(&busy.script_pubkey()), REFUSED_HISTORY.to_owned()),
                (script_hash(&ours.script_pubkey()), answer),
            ])),
        );
        let progress = harness.sync().await.unwrap();
        assert!(!progress.is_history_complete, "{refusing}: address 7 has more to read");
        let bitcoin = AssetId::Native(BITCOIN.chain);
        let reported = balances(&harness.drain());
        assert_eq!(
            reported,
            [(7, bitcoin, units(9_000)), (8, bitcoin, units(8_998))],
            "{refusing}"
        );

        moved.serve(&harness, &keys);
        assert!(harness.sync().await.unwrap().is_history_complete);
        let reported = balances(&harness.drain());
        assert_eq!(reported, [(7, bitcoin, units(17_999)), (8, bitcoin, units(8_998))]);
    }
}

#[tokio::test]
async fn bug_a_refused_address_keeps_the_coins_of_a_transaction_it_shared_with_a_deleted_one() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [busy, sibling, ours, theirs] =
        [3, 4, 1, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&[(theirs.script_pubkey(), 20_000)]);
    let outputs = [(busy.script_pubkey(), 9_000), (sibling.script_pubkey(), 8_000)];
    let shared = tx_spending(&funding, 0, &outputs);
    let ledger = ScriptLedger::new()
        .known(&funding)
        .confirmed(&shared, MINED_AT, &[&busy, &sibling])
        .unspent(&shared, 0, MINED_AT)
        .unspent(&shared, 1, MINED_AT);
    let keys = [&busy, &sibling, &ours];
    ledger.serve(&harness, &keys);
    let [busy_row, sibling_row, ours_row] = [(7, &busy), (8, &sibling), (9, &ours)]
        .map(|(id, key)| watched(&BITCOIN, id, key.address()));
    harness.watch(&[busy_row.clone(), sibling_row, ours_row.clone()]).await.unwrap();
    harness.sync().await.unwrap();
    harness.drain();

    harness.watch(&[busy_row, ours_row]).await.unwrap();
    harness.chain.server.always(
        Method::GetHistory,
        Answer::Keyed(BTreeMap::from([
            (script_hash(&busy.script_pubkey()), REFUSED_HISTORY.to_owned()),
            (script_hash(&ours.script_pubkey()), "[]".to_owned()),
        ])),
    );
    let bitcoin = AssetId::Native(BITCOIN.chain);
    let expected = [(7, bitcoin, units(9_000)), (9, bitcoin, units(0))];
    for pass in ["the pass after the deletion", "the next one, from the stored cursor"] {
        let progress = harness.sync().await.unwrap();
        assert!(!progress.is_history_complete, "{pass}: address 7 is still refused");
        assert_eq!(balances(&harness.drain()), expected, "{pass}");
    }

    ledger.serve(&harness, &keys);
    assert!(harness.sync().await.unwrap().is_history_complete);
    assert_eq!(balances(&harness.drain()), expected);
}

/// The harness's clock is frozen, so a server that failed would never leave its cooldown.
#[tokio::test(start_paused = true)]
async fn bug_a_server_a_few_blocks_behind_is_passed_over_and_not_failed() {
    let (harness, _) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    harness.chain.tip(TIP - 3, BLOCK_UNIX_SECONDS);
    harness.sync().await.expect_err("it lacks blocks the last pass saw");
    harness.chain.tip(TIP, BLOCK_UNIX_SECONDS);
    harness.sync().await.expect("it has caught up");
}

/// A fork's server can put the wallet's history at a height this chain is hours from.
#[tokio::test]
async fn a_height_no_block_has_yet_never_turns_a_current_server_away() {
    let ahead = TIP + 20;
    for (is_current, unix_seconds) in [
        (true, u64::from(BLOCK_UNIX_SECONDS) + 600),
        (false, u64::from(BLOCK_UNIX_SECONDS) + 7_200),
    ] {
        let harness = Harness::new(Setup::on(&BITCOIN));
        harness.clock.set_unix_millis(unix_seconds * 1_000);
        let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
        Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, ahead).serve(&harness);
        harness.chain.tip(ahead, BLOCK_UNIX_SECONDS);
        harness.watch(&[wallet.address()]).await.unwrap();
        harness.sync().await.unwrap();
        harness.drain();

        wallet.ledger().serve(&harness);
        let outcome = harness.sync().await;
        assert_eq!(outcome.is_ok(), is_current, "{outcome:?}");
        if is_current {
            let heights: Vec<Option<u64>> =
                harness.records().into_iter().map(|record| record.height.value()).collect();
            assert_eq!(heights, [Some(u64::from(MINED_AT))]);
        }
    }
}

#[tokio::test]
async fn bug_a_tip_a_few_blocks_too_high_does_not_shut_out_the_servers_that_state_it_right() {
    let (harness, _) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    harness.clock.set_unix_millis((u64::from(BLOCK_UNIX_SECONDS) + 300) * 1_000);
    harness.chain.tip(TIP + 8, BLOCK_UNIX_SECONDS);
    harness.sync().await.unwrap();
    harness.chain.tip(TIP, BLOCK_UNIX_SECONDS);
    let progress = harness.sync().await;
    assert!(
        progress.as_ref().is_ok_and(|progress| progress.tip_height == Some(u64::from(TIP))),
        "a server whose newest block is five minutes old can't be seven blocks behind, got \
         {progress:?}"
    );
}

fn is_named(unsigned: &UnsignedTx, txid: &str) -> bool {
    unsigned
        .preview
        .warnings
        .iter()
        .any(|warning| warning.kind == TxWarningKind::Replacement && warning.message.contains(txid))
}

#[tokio::test]
async fn a_coin_a_pending_send_spends_pays_only_what_no_other_coin_can() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT, 60_000]);
    let send = wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 180_000)]);
    let contested = send.input[0].previous_output;
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .unspent(&wallet.payment, 1, 60_000, MINED_AT)
        .mempool(&send)
        .serve(&harness);
    harness.watch(&[wallet.address()]).await.unwrap();
    harness.sync().await.unwrap();

    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
    wallet.ledger().serve(&restarted);
    restarted.watch(&[wallet.address()]).await.unwrap();
    restarted.sync().await.unwrap();
    let txid = send.compute_txid().to_string();
    for (amount, should_take_it) in [(50_000, false), (150_000, true)] {
        let request = restarted.request(wallet.theirs.address(), amount, "2");
        let unsigned = restarted.adapter.build_tx(&request).await.unwrap();
        let has_taken_it =
            payload(&unsigned).tx.input.iter().any(|txin| txin.previous_output == contested);
        assert_eq!(has_taken_it, should_take_it, "{amount}");
        assert_eq!(is_named(&unsigned, &txid), should_take_it, "{:?}", unsigned.preview.warnings);
        restarted.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    }
    let everything =
        drain(&BITCOIN, wallet.theirs.address(), FeeSelection::Rate { rate: "2".to_owned() });
    let unsigned = restarted.adapter.build_tx(&everything).await.unwrap();
    assert_eq!(payload(&unsigned).tx.input.len(), 1, "the maximum leaves it to the pending send");
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.message.contains("0.0019 BTC")),
        "{:?}",
        unsigned.preview.warnings
    );
}

#[tokio::test]
async fn a_send_a_reorg_dropped_keeps_its_coin_from_being_spent_unsaid() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let send = wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 180_000)]);
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .confirmed(&send, TIP)
        .serve(&harness);
    harness.sync().await.unwrap();
    wallet.ledger().serve(&harness);
    harness.sync().await.unwrap();

    let request = harness.request(wallet.theirs.address(), 50_000, "2");
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    assert!(
        is_named(&unsigned, &send.compute_txid().to_string()),
        "a block could still take the send, but the preview says only {:?}",
        unsigned.preview.warnings
    );
}

#[tokio::test]
async fn a_speed_up_names_the_other_transaction_that_spends_the_same_coin() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let [dearer, cheaper] = [170_000, 180_000].map(|value| {
        wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), value)])
    });
    for tx in [&dearer, &cheaper] {
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(tx)
            .serve(&harness);
        harness.sync().await.unwrap();
    }
    let bump = harness.adapter.fee_bump().unwrap();
    let txid = TxId::new(BITCOIN.chain, cheaper.compute_txid().to_string());
    let fee = FeeSelection::Rate { rate: "400".to_owned() };
    let unsigned = bump.build_bump(&txid, &fee).await.unwrap();
    assert!(
        is_named(&unsigned, &dearer.compute_txid().to_string()),
        "{:?}",
        unsigned.preview.warnings
    );
}

/// Jelly can't judge the stranger's side, and a taproot signature of its own commits to it.
#[tokio::test]
async fn a_send_a_stranger_also_funds_is_recorded_whatever_the_stranger_signed() {
    for (params, kind) in [
        (BITCOIN, ScriptKind::P2tr),
        (BITCOIN, ScriptKind::P2wpkh),
        (BITCOIN, ScriptKind::P2shP2wpkh),
        (BITCOIN, ScriptKind::P2pkh),
        (LITECOIN, ScriptKind::P2wpkh),
    ] {
        let (harness, wallet) = synced(Setup::on(&params), kind, &[FUNDING_SAT]).await;
        let stranger = harness.key(ScriptKind::P2wpkh, 9);
        let foreign = tx_paying(&[(stranger.script_pubkey(), 50_000)]);
        let spent =
            [&foreign, &wallet.payment].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
        let outputs =
            [(wallet.theirs.script_pubkey(), 100_000), (wallet.ours.script_pubkey(), 139_000)];
        let mut shared = signed_by(
            &params,
            &[&stranger, &wallet.ours],
            &[&foreign, &wallet.payment],
            tx_spending_each(&spent, &outputs),
        );
        shared.input[0].witness = Witness::from_slice(&[[7; 40]]);
        Ledger::new()
            .known(&wallet.funding)
            .known(&foreign)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&shared)
            .unconfirmed(&shared, 1, 139_000)
            .serve(&harness);
        harness.sync().await.unwrap();

        let emitted = harness.drain();
        let recorded: Vec<(String, TxDirection, Amount)> = records(&emitted)
            .into_iter()
            .map(|record| (record.txid.value().to_owned(), record.direction, record.amount))
            .collect();
        let txid = shared.compute_txid().to_string();
        assert_eq!(recorded, [(txid, TxDirection::Outgoing, units(51_000))], "{kind:?}");
        let balance = balances(&emitted).last().map(|(_, _, balance)| *balance);
        assert_eq!(balance, Some(units(139_000)), "{} {kind:?}", params.chain);
    }
}

/// Wallets wrote these before 2014 or so, and `secp256k1` verifies only a low S.
fn high_s(with_type: &[u8]) -> Vec<u8> {
    let (sighash_type, der) = with_type.split_last().expect("a sighash type");
    let mut compact = Signature::from_der(der).expect("a DER signature").serialize_compact();
    let negated = SecretKey::from_slice(&compact[32..]).expect("S is a scalar").negate();
    compact[32..].copy_from_slice(&negated.secret_bytes());
    let high = Signature::from_compact(&compact).expect("a high S still parses");
    let mut signature = high.serialize_der().to_vec();
    signature.push(*sighash_type);
    signature
}

fn with_high_s_in_the_witness(tx: &Transaction) -> Transaction {
    let mut raised = tx.clone();
    let parts = raised.input[0].witness.to_vec();
    let [signature, key] = parts.as_slice() else { panic!("{parts:?}") };
    raised.input[0].witness = Witness::from_slice(&[high_s(signature), key.clone()]);
    raised
}

fn with_high_s(tx: &Transaction) -> Transaction {
    let mut raised = tx.clone();
    let pushes: Vec<Vec<u8>> = tx.input[0]
        .script_sig
        .instructions()
        .map(|instruction| {
            let instruction = instruction.expect("a signed input's script parses");
            instruction.push_bytes().expect("it only pushes").as_bytes().to_vec()
        })
        .collect();
    let [with_type, key] = pushes.as_slice() else { panic!("{pushes:?}") };
    let signature = high_s(with_type);
    let push = |bytes: Vec<u8>| PushBytesBuf::try_from(bytes).expect("short enough to push");
    raised.input[0].script_sig = ScriptBuf::builder()
        .push_slice(push(signature))
        .push_slice(push(key.clone()))
        .into_script();
    raised
}

#[tokio::test]
async fn an_old_mined_send_that_fails_the_check_keeps_its_record_and_its_change() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), ScriptKind::P2pkh, &[FUNDING_SAT]).await;
    let outputs = [(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 130_000)];
    let old = with_high_s(&wallet.spending(&wallet.payment, 0, &outputs));
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .confirmed(&old, MINED_LATER)
        .unspent(&old, 1, 130_000, MINED_LATER)
        .serve(&harness);
    harness.sync().await.unwrap();

    let emitted = harness.drain();
    let recorded: Vec<(String, Amount, Option<u64>)> = records(&emitted)
        .into_iter()
        .map(|record| (record.txid.value().to_owned(), record.amount, record.height.value()))
        .collect();
    let mined = Some(u64::from(MINED_LATER));
    assert_eq!(recorded, [(old.compute_txid().to_string(), units(50_000), mined)]);
    let balance = balances(&emitted).last().map(|(_, _, balance)| *balance);
    assert_eq!(balance, Some(units(130_000)));

    harness.forget_calls();
    harness.sync().await.unwrap();
    assert_eq!(harness.calls(Method::GetTransaction), 0, "it is read once");
    let next = harness.request(wallet.theirs.address(), 50_000, "2");
    harness.adapter.build_tx(&next).await.expect("its change is confirmed");
}

/// Another server could have had a better witness, but this one never passes.
#[tokio::test]
async fn an_old_mined_send_with_an_odd_witness_is_read_again_only_a_few_times() {
    for params in [BITCOIN, LITECOIN] {
        let mut harness = Harness::new(Setup::on(&params));
        let wallet = Wallet::new(&params, ScriptKind::P2wpkh, &[FUNDING_SAT]);
        let outputs =
            [(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 130_000)];
        let odd = with_high_s_in_the_witness(&wallet.spending(&wallet.payment, 0, &outputs));
        let ledger = Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .confirmed(&odd, MINED_LATER)
            .unspent(&odd, 1, 130_000, MINED_LATER);
        let mut downloads = Vec::new();
        let mut seen = 0;
        for _ in 0..6 {
            ledger.serve(&harness);
            harness.watch(&[wallet.address()]).await.unwrap();
            harness.forget_calls();
            assert!(harness.sync().await.unwrap().is_history_complete);
            downloads.push(harness.calls(Method::GetTransaction) > 0);
            let emitted = harness.drain();
            seen += sightings(&emitted, &odd).0.len();
            let balance = balances(&emitted).last().map(|(_, _, balance)| *balance);
            assert_eq!(balance, Some(units(130_000)), "{}", params.chain);
            harness = Harness::over(Setup::on(&params), Arc::clone(&harness.cursors));
        }
        assert_eq!(downloads, [true, true, true, false, false, false], "{}", params.chain);
        assert_eq!(seen, 1, "{}: its record never changes", params.chain);
    }
}

/// Everything the next pass reported about `tx`.
fn sightings(emitted: &[WalletEvent], tx: &Transaction) -> (Vec<TxRecord>, usize) {
    let txid = tx.compute_txid().to_string();
    let dropped = emitted.iter().filter(
        |event| matches!(**event, WalletEvent::TxDropped(ref dropped) if dropped.value() == txid),
    );
    let count = dropped.count();
    let seen = records(emitted).into_iter().filter(|record| record.txid.value() == txid).collect();
    (seen, count)
}

#[tokio::test]
async fn a_mined_payment_a_reorg_took_back_is_pending_until_another_block_has_it() {
    for params in CHAINS {
        for is_restarted in [false, true] {
            let mut harness = Harness::new(Setup::on(&params));
            let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
            for height in [Some(TIP), None, Some(TIP - 2)] {
                if is_restarted {
                    harness = Harness::over(Setup::on(&params), Arc::clone(&harness.cursors));
                }
                let listed = height.unwrap_or(0);
                Ledger::new()
                    .known(&wallet.funding)
                    .confirmed(&wallet.payment, listed)
                    .unspent(&wallet.payment, 0, FUNDING_SAT, listed)
                    .serve(&harness);
                harness.watch(&[wallet.address()]).await.unwrap();
                harness.sync().await.unwrap();

                let (seen, dropped) = sightings(&harness.drain(), &wallet.payment);
                let [record] = seen.as_slice() else { panic!("{}: {seen:?}", params.chain) };
                assert_eq!(record.height.value(), height.map(u64::from), "{}", params.chain);
                assert!(
                    record.source == TxSource::Whole,
                    "a store keeps the height of any other record"
                );
                assert_eq!((record.amount, dropped), (units(FUNDING_SAT), 0));
                let send = harness.request(wallet.theirs.address(), 50_000, "2");
                let built = harness.adapter.build_tx(&send).await;
                assert_eq!(built.is_ok(), height.is_some(), "a stranger's payment has to confirm");
                if let Ok(unsigned) = built {
                    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
                }
            }
        }
    }
}

#[tokio::test]
async fn a_replaced_send_whose_rival_a_reorg_took_back_is_pending_again() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let [original, rival] = [170_000, 160_000].map(|value| {
        wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), value)])
    });
    let ledger = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    ledger().mempool(&original).serve(&harness);
    harness.sync().await.unwrap();
    ledger().confirmed(&rival, TIP).serve(&harness);
    harness.sync().await.unwrap();
    let (seen, _) = sightings(&harness.drain(), &original);
    assert_eq!(seen.last().map(|record| record.outcome), Some(TxOutcome::Replaced));

    ledger().mempool(&original).serve(&harness);
    harness.sync().await.unwrap();
    let emitted = harness.drain();
    let (seen, _) = sightings(&emitted, &original);
    let [record] = seen.as_slice() else { panic!("{seen:?}") };
    assert_eq!((record.outcome, record.height.value()), (TxOutcome::Success, None));
    assert_eq!((record.amount, record.fee), (units(170_000), Some(units(20_000))));
    let (_, dropped) = sightings(&emitted, &rival);
    assert_eq!(dropped, 1, "the rival is in no block any more");
}

#[tokio::test]
async fn bug_a_payment_listed_both_mined_and_pending_keeps_its_height() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    Ledger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT)
        .mempool(&wallet.payment)
        .unspent(&wallet.payment, 0, FUNDING_SAT, MINED_AT)
        .serve(&harness);
    harness.sync().await.unwrap();
    let (seen, _) = sightings(&harness.drain(), &wallet.payment);
    assert!(seen.iter().all(|record| record.height.value().is_some()), "{seen:?}");
    let txid = TxId::new(BITCOIN.chain, wallet.payment.compute_txid().to_string());
    let bump = harness.adapter.fee_bump().unwrap();
    let error = bump.quote_bump(&txid, &FeeSelection::NORMAL).await.expect_err("it is mined");
    assert!(error.to_string().contains("already confirmed"), "{error}");
}

/// As Litecoin Core serves a peg-in that waits in the mempool.
fn with_mweb_body(tx: &Transaction) -> String {
    let mut bytes = serialize(tx);
    let lock_time = bytes.split_off(bytes.len() - 4);
    bytes[5] |= 0x08;
    bytes.push(0x01);
    bytes.extend_from_slice(&[0xab; 300]);
    bytes.extend(lock_time);
    quoted(&hex::encode(bytes))
}

/// The peg-in output is an ordinary one to a signature, whose digest leaves the MWEB body out.
#[tokio::test]
async fn bug_an_unconfirmed_mweb_peg_in_never_stops_a_litecoin_sync() {
    let mut peg_in_script = vec![0x59, 0x20];
    peg_in_script.extend_from_slice(&[0x22; 32]);
    let peg_in_script = ScriptBuf::from(peg_in_script);
    for is_own in [true, false] {
        let harness = Harness::new(Setup::on(&LITECOIN));
        let wallet = Wallet::new(&LITECOIN, ScriptKind::P2wpkh, &[FUNDING_SAT]);
        let [other, stranger] = [3, 9].map(|seed| harness.key(ScriptKind::P2wpkh, seed));
        let foreign = tx_paying(&[(stranger.script_pubkey(), 200_000)]);
        let spend = |payer: &TestKey, funding: &Transaction, change: &TestKey| {
            let outputs = [(peg_in_script.clone(), 100_000), (change.script_pubkey(), 80_000)];
            let unsigned = tx_spending(funding, 0, &outputs);
            signed_by(&LITECOIN, &[payer], &[funding], unsigned)
        };
        let peg_in = if is_own {
            spend(&wallet.ours, &wallet.payment, &wallet.ours)
        } else {
            spend(&stranger, &foreign, &other)
        };
        let keys = [&wallet.ours, &other];
        let ledger = ScriptLedger::new().confirmed(&wallet.payment, MINED_AT, &[&wallet.ours]);
        let ledger = if is_own {
            ledger.pending(&peg_in, &[&wallet.ours])
        } else {
            ledger.unspent(&wallet.payment, 0, MINED_AT).pending(&peg_in, &[&other])
        };
        ledger.unspent(&peg_in, 1, 0).serve(&harness, &keys);
        let known = [&wallet.funding, &wallet.payment, &foreign];
        serve_transactions(&harness.chain, &known, &[(&peg_in, &with_mweb_body(&peg_in))]);
        let addresses =
            [watched(&LITECOIN, 7, wallet.ours.address()), watched(&LITECOIN, 8, other.address())];
        harness.watch(&addresses).await.unwrap();
        assert!(harness.sync().await.unwrap().is_history_complete, "{is_own}");

        let emitted = harness.drain();
        let litecoin = AssetId::Native(LITECOIN.chain);
        let expected = if is_own { [80_000, 0] } else { [FUNDING_SAT, 80_000] };
        assert_eq!(
            balances(&emitted),
            [(7, litecoin, units(expected[0])), (8, litecoin, units(expected[1]))]
        );
        let (seen, _) = sightings(&emitted, &peg_in);
        let [record] = seen.as_slice() else { panic!("{is_own}: {seen:?}") };
        let (direction, amount) =
            if is_own { (TxDirection::Outgoing, 100_000) } else { (TxDirection::Incoming, 80_000) };
        assert_eq!((record.direction, record.amount), (direction, units(amount)));
        if is_own {
            let send = harness.request(wallet.theirs.address(), 50_000, "2");
            harness.adapter.build_tx(&send).await.expect("its change is the wallet's own");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_transaction_no_server_returns_holds_up_only_the_address_that_lists_it() {
    let undecodable = quoted("0100");
    for (answer, is_parent) in
        [(UNKNOWN_TX, false), (undecodable.as_str(), false), (UNKNOWN_TX, true)]
    {
        let harness = Harness::new(Setup::on(&BITCOIN));
        harness.serve(Method::ScripthashSubscribe, "null");
        let [ours, other, theirs] = [1, 3, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
        let funding = tx_paying(&vec![(theirs.script_pubkey(), 10_000); 3]);
        let gone = tx_paying(&vec![(theirs.script_pubkey(), 10_000); 2]);
        let pay = |funding, vout, key: &TestKey, value| {
            tx_spending(funding, vout, &[(key.script_pubkey(), value)])
        };
        let [first, second] =
            [(0, 9_000), (1, 8_000)].map(|(vout, sat)| pay(&funding, vout, &ours, sat));
        let kept = pay(&funding, 2, &other, 7_000);
        let lost = pay(&gone, 0, &other, 6_000);
        let ledger = ScriptLedger::new()
            .known(&funding)
            .confirmed(&first, MINED_AT, &[&ours])
            .unspent(&first, 0, MINED_AT)
            .confirmed(&kept, MINED_AT, &[&other])
            .unspent(&kept, 0, MINED_AT);
        let keys = [&ours, &other];
        ledger.serve(&harness, &keys);
        let addresses =
            [watched(&BITCOIN, 7, ours.address()), watched(&BITCOIN, 8, other.address())];
        harness.watch(&addresses).await.unwrap();
        harness.sync().await.unwrap();
        harness.drain();

        let moved = ledger
            .known(&gone)
            .confirmed(&second, MINED_LATER, &[&ours])
            .unspent(&second, 0, MINED_LATER)
            .pending(&lost, &[&other])
            .unspent(&lost, 0, 0);
        moved.serve(&harness, &keys);
        let known = [&funding, &first, &second, &kept, &lost, &gone];
        let missing = if is_parent { &gone } else { &lost };
        serve_transactions(&harness.chain, &known, &[(missing, answer)]);
        harness.forget_calls();
        let progress = harness.sync().await.expect("the other address can still be read");
        assert!(!progress.is_history_complete, "address 8 has more to read");
        assert!(harness.calls(Method::GetTransaction) <= 5, "nothing is asked for again");
        let emitted = harness.drain();
        let bitcoin = AssetId::Native(BITCOIN.chain);
        assert_eq!(balances(&emitted), [(7, bitcoin, units(17_000)), (8, bitcoin, units(7_000))]);
        assert_eq!(sightings(&emitted, &second).0.len(), 1);
        assert!(sightings(&emitted, &lost).0.is_empty());
        // The first listen only registers.
        harness.adapter.wait_activity().await;
        timeout(Duration::from_secs(5), harness.adapter.wait_activity())
            .await
            .expect_err("the next pass waits for a poll");

        moved.serve(&harness, &keys);
        assert!(harness.sync().await.unwrap().is_history_complete);
        let emitted = harness.drain();
        assert_eq!(balances(&emitted), [(7, bitcoin, units(17_000)), (8, bitcoin, units(13_000))]);
        assert_eq!(sightings(&emitted, &lost).0.len(), 1);
    }
}

#[tokio::test]
async fn an_address_a_missing_transaction_holds_up_keeps_what_it_shared_with_a_deleted_one() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, sibling, theirs] = [1, 3, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&vec![(theirs.script_pubkey(), 20_000); 2]);
    let outputs = [(ours.script_pubkey(), 9_000), (sibling.script_pubkey(), 8_000)];
    let shared = tx_spending(&funding, 0, &outputs);
    let lost = tx_spending(&funding, 1, &[(ours.script_pubkey(), 7_000)]);
    let ledger = ScriptLedger::new()
        .known(&funding)
        .confirmed(&shared, MINED_AT, &[&ours, &sibling])
        .unspent(&shared, 0, MINED_AT)
        .unspent(&shared, 1, MINED_AT);
    let keys = [&ours, &sibling];
    ledger.serve(&harness, &keys);
    let [ours_row, sibling_row] =
        [(7, &ours), (8, &sibling)].map(|(id, key)| watched(&BITCOIN, id, key.address()));
    harness.watch(&[ours_row.clone(), sibling_row]).await.unwrap();
    harness.sync().await.unwrap();
    harness.drain();

    harness.watch(&[ours_row]).await.unwrap();
    let ledger = ledger.pending(&lost, &[&ours]).unspent(&lost, 0, 0);
    ledger.serve(&harness, &keys);
    serve_transactions(&harness.chain, &[&funding, &shared], &[(&lost, UNKNOWN_TX)]);
    let bitcoin = AssetId::Native(BITCOIN.chain);
    for pass in ["the pass after the deletion", "the next one, from the stored cursor"] {
        assert!(!harness.sync().await.unwrap().is_history_complete, "{pass}");
        assert_eq!(balances(&harness.drain()), [(7, bitcoin, units(9_000))], "{pass}");
    }

    ledger.serve(&harness, &keys);
    assert!(harness.sync().await.unwrap().is_history_complete);
    assert_eq!(balances(&harness.drain()), [(7, bitcoin, units(16_000))]);
}

/// Without the coin a transaction spends, nothing can say that the wallet never signed it.
#[tokio::test]
async fn a_conflict_whose_parent_is_withheld_never_settles_a_send() {
    let (harness, wallet) = synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
    let ledger = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    let send = wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 170_000)]);
    ledger().mempool(&send).serve(&harness);
    harness.sync().await.unwrap();
    harness.drain();

    let forged = tx_spending(&wallet.payment, 0, &[(wallet.ours.script_pubkey(), 180_000)]);
    ledger()
        .confirmed(&forged, MINED_LATER)
        .unspent(&forged, 0, 180_000, MINED_LATER)
        .serve(&harness);
    let known = [&wallet.funding, &forged];
    serve_transactions(&harness.chain, &known, &[(&wallet.payment, UNKNOWN_TX)]);
    let progress = harness.sync().await.expect("the server answered");
    assert!(!progress.is_history_complete);
    let emitted = harness.drain();
    assert!(records(&emitted).is_empty(), "{:?}", records(&emitted));
    assert_eq!(balances(&emitted).last().map(|(_, _, balance)| *balance), Some(Amount::ZERO));
}

#[tokio::test]
async fn bug_only_the_server_that_listed_a_transaction_nobody_has_loses_its_place() {
    for is_known_elsewhere in [false, true] {
        let setup = Setup { other_servers: 1, ..Setup::on(&BITCOIN) };
        let harness = Harness::new(setup);
        let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
        let [first, second] = [&harness.chain, &harness.others[0]];
        let listed = tx_spending(&wallet.funding, 0, &[(wallet.ours.script_pubkey(), 1_000)]);
        wallet.ledger().mempool(&listed).unconfirmed(&listed, 0, 1_000).serve_on(first);
        wallet.ledger().serve_on(second);
        let known = [&wallet.funding, &wallet.payment];
        serve_transactions(first, &known, &[(&listed, UNKNOWN_TX)]);
        let bytes = quoted(&hex::encode(serialize(&listed)));
        let answer = if is_known_elsewhere { bytes.as_str() } else { UNKNOWN_TX };
        serve_transactions(second, &known, &[(&listed, answer)]);
        harness.watch(&[wallet.address()]).await.unwrap();
        let progress = harness.sync().await.expect("both servers answered");
        assert_eq!(progress.is_history_complete, is_known_elsewhere);

        for chain in [first, second] {
            chain.server.forget_calls();
        }
        assert!(harness.sync().await.unwrap().is_history_complete);
        let asked = [first, second].map(|chain| chain.server.has_been_called(Method::GetHistory));
        assert_eq!(asked, [is_known_elsewhere, !is_known_elsewhere]);
    }
}

/// Runs a pass and says which server's histories it read, and the wallet's balance.
async fn led_by(harness: &Harness) -> (Vec<usize>, Amount) {
    forget_calls_everywhere(harness);
    harness.sync().await.expect("a server answers");
    let (_, _, balance) = *balances(&harness.drain()).last().expect("every pass reports one");
    (servers_asked(harness, Method::GetHistory), balance)
}

#[tokio::test]
async fn bug_a_server_with_a_bad_copy_is_left_for_one_without_it() {
    let pay = |wallet: &Wallet| {
        [(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 130_000)]
    };
    let real = |wallet: &Wallet| wallet.spending(&wallet.payment, 0, &pay(wallet));
    let forged = |wallet: &Wallet| tx_spending(&wallet.payment, 0, &pay(wallet));
    for (what, params, kind, height, is_real) in [
        ("a real send without its witness", BITCOIN, ScriptKind::P2wpkh, 0, true),
        ("a mined one without its witness", LITECOIN, ScriptKind::P2shP2wpkh, MINED_LATER, true),
        ("a spend it made up", BITCOIN, ScriptKind::P2wpkh, 0, false),
        ("one it calls mined", DOGECOIN, ScriptKind::P2pkh, MINED_LATER, false),
    ] {
        let harness = Harness::new(Setup { other_servers: 2, ..Setup::on(&params) });
        let wallet = Wallet::new(&params, kind, &[FUNDING_SAT]);
        let listing = |tx: &Transaction| {
            Ledger::new()
                .known(&wallet.funding)
                .confirmed(&wallet.payment, MINED_AT)
                .confirmed(tx, height)
                .unspent(tx, 1, 130_000, height)
        };
        let bad = if is_real { without_witness(&real(&wallet)) } else { forged(&wallet) };
        listing(&bad).serve_on(&harness.chain);
        for chain in &harness.others {
            if is_real { listing(&real(&wallet)) } else { wallet.ledger() }.serve_on(chain);
        }
        harness.watch(&[wallet.address()]).await.unwrap();
        assert_eq!(led_by(&harness).await.0, [0], "{what}");
        let expected = units(if is_real { 130_000 } else { FUNDING_SAT });
        for _ in 0..3 {
            assert_eq!(led_by(&harness).await, (vec![1], expected), "{what}");
        }
    }
}

/// Every server has them alike, so none of them did anything wrong.
#[tokio::test]
async fn odd_signatures_of_mined_sends_never_push_back_one_server_after_the_other() {
    for (params, kind) in [(DOGECOIN, ScriptKind::P2pkh), (LITECOIN, ScriptKind::P2wpkh)] {
        let harness = Harness::new(Setup { other_servers: 2, ..Setup::on(&params) });
        let wallet = Wallet::new(&params, kind, &[60_000, 70_000, 80_000]);
        let odd = [0, 1, 2].map(|vout| {
            let outputs = [(wallet.theirs.script_pubkey(), 50_000)];
            let signed = wallet.spending(&wallet.payment, vout, &outputs);
            if kind == ScriptKind::P2pkh {
                with_high_s(&signed)
            } else {
                with_high_s_in_the_witness(&signed)
            }
        });
        harness.watch(&[wallet.address()]).await.unwrap();
        let mut ledger = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
        let mut led = Vec::new();
        for (height, tx) in (MINED_LATER..).zip(&odd) {
            ledger = ledger.confirmed(tx, height);
            harness.servers().for_each(|chain| ledger.serve_on(chain));
            for _ in 0..2 {
                led.extend(led_by(&harness).await.0);
            }
        }
        assert_eq!(led, [0, 1, 1, 1, 1, 1], "{}", params.chain);
    }
}

/// The first server lists an old odd send as unconfirmed, and leaves it to the next to serve it.
#[tokio::test]
async fn a_server_that_has_another_serve_a_bad_copy_loses_its_place_too() {
    let harness = Harness::new(Setup { other_servers: 2, ..Setup::on(&BITCOIN) });
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2pkh, &[FUNDING_SAT]);
    let outputs = [(wallet.theirs.script_pubkey(), 50_000)];
    let odd = with_high_s(&wallet.spending(&wallet.payment, 0, &outputs));
    let mined = Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    let mined = mined.confirmed(&odd, MINED_LATER);
    harness.others.iter().for_each(|chain| mined.serve_on(chain));
    wallet.ledger().mempool(&odd).serve_on(&harness.chain);
    let known = [&wallet.funding, &wallet.payment];
    serve_transactions(&harness.chain, &known, &[(&odd, UNKNOWN_TX)]);
    harness.watch(&[wallet.address()]).await.unwrap();
    assert_eq!(led_by(&harness).await.0, [0]);
    assert_eq!(led_by(&harness).await, (vec![2], Amount::ZERO));
}

/// Serves `ledger` from each server, whose tip is as many hours old as `ages` says and whose height
/// falls with that age.
async fn watching_with_tips(wallet: &Wallet, ages_hours: &[u32]) -> Harness {
    let harness =
        Harness::new(Setup { other_servers: ages_hours.len() - 1, ..Setup::on(&BITCOIN) });
    let now_unix_seconds = BLOCK_UNIX_SECONDS + 100 * 3_600;
    harness.clock.set_unix_millis(u64::from(now_unix_seconds) * 1_000);
    for (chain, age_hours) in harness.servers().zip(ages_hours) {
        wallet.ledger().serve_on(chain);
        chain.tip(TIP - age_hours, now_unix_seconds - 3_600 * age_hours);
        chain.server.always(Method::ScripthashSubscribe, Answer::Result("null".to_owned()));
    }
    harness.watch(&[wallet.address()]).await.expect("the address is watchable");
    harness
}

fn servers_asked(harness: &Harness, method: Method) -> Vec<usize> {
    let servers = harness.servers().enumerate();
    let asked = servers.filter(|(_, chain)| chain.server.has_been_called(method));
    asked.map(|(index, _)| index).collect()
}

fn forget_calls_everywhere(harness: &Harness) {
    for chain in harness.servers() {
        chain.server.forget_calls();
    }
}

#[tokio::test]
async fn bug_a_server_stuck_at_an_old_block_is_left_for_a_current_one() {
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    // Each case ends with the server the pass should use.
    let cases: [(&[u32], usize); 6] =
        [(&[72, 0], 1), (&[24, 1], 1), (&[72, 24], 1), (&[24, 72], 0), (&[24], 0), (&[7, 0], 0)];
    for (ages_hours, used) in cases {
        let harness = watching_with_tips(&wallet, ages_hours).await;
        let progress = harness.sync().await.expect("a chain that stalled still syncs");
        let tip = u64::from(TIP - ages_hours[used]);
        assert_eq!(progress.tip_height, Some(tip), "{ages_hours:?}");
        assert!(progress.is_history_complete);
        let balance = balances(&harness.drain()).last().map(|(_, _, balance)| *balance);
        assert_eq!(balance, Some(units(FUNDING_SAT)), "{ages_hours:?}");

        forget_calls_everywhere(&harness);
        harness.sync().await.unwrap();
        harness.adapter.wait_activity().await;
        for method in [Method::GetHistory, Method::ScripthashSubscribe] {
            let asked = servers_asked(&harness, method);
            assert_eq!(asked.first(), Some(&used), "{ages_hours:?}: {method} went to {asked:?}");
        }
    }
}

#[tokio::test]
async fn a_clock_hours_ahead_never_takes_a_pass_through_every_server() {
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let harness = watching_with_tips(&wallet, &[10; 6]).await;
    for pass in 0..3 {
        forget_calls_everywhere(&harness);
        assert!(harness.sync().await.unwrap().is_history_complete);
        assert_eq!(servers_asked(&harness, Method::GetHistory), [0, 1, 2], "{pass}");
    }
}

#[tokio::test]
async fn a_server_that_was_stuck_is_asked_first_again_after_a_while() {
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let harness = watching_with_tips(&wallet, &[0, 0]).await;
    harness.sync().await.unwrap();
    harness.clock.advance(Duration::from_hours(9));
    let now_unix_seconds = BLOCK_UNIX_SECONDS + 109 * 3_600;
    harness.others[0].tip(TIP + 54, now_unix_seconds);
    harness.sync().await.unwrap();
    harness.chain.tip(TIP + 54, now_unix_seconds);
    for (waited_minutes, asked) in [(0, 1), (15, 0)] {
        harness.clock.advance(Duration::from_mins(waited_minutes));
        forget_calls_everywhere(&harness);
        harness.sync().await.unwrap();
        assert_eq!(servers_asked(&harness, Method::GetHistory), [asked], "{waited_minutes}");
    }
}

/// Every later server confirms the history, and none is asked about the coins.
#[tokio::test]
async fn bug_a_coin_one_server_left_out_counts_again_after_a_restart() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, other, theirs] = [1, 3, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&vec![(theirs.script_pubkey(), 10_000); 2]);
    let [payment, kept] = [(0, &ours, 9_000), (1, &other, 8_000)]
        .map(|(vout, key, sat)| tx_spending(&funding, vout, &[(key.script_pubkey(), sat)]));
    let short = ScriptLedger::new()
        .known(&funding)
        .confirmed(&payment, MINED_AT, &[&ours])
        .confirmed(&kept, MINED_AT, &[&other])
        .unspent(&kept, 0, MINED_AT);
    let whole = short.clone().unspent(&payment, 0, MINED_AT);
    let keys = [&ours, &other];
    let addresses = [watched(&BITCOIN, 7, ours.address()), watched(&BITCOIN, 8, other.address())];
    let balance_after = async |harness: &Harness| {
        harness.sync().await.unwrap();
        balances(&harness.drain()).first().map(|(_, _, balance)| *balance)
    };
    short.serve(&harness, &keys);
    harness.watch(&addresses).await.unwrap();
    assert_eq!(balance_after(&harness).await, Some(Amount::ZERO));

    let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
    whole.serve(&restarted, &keys);
    let answers = [(&ours, REFUSED_HISTORY), (&other, "[]")]
        .map(|(key, json)| (script_hash(&key.script_pubkey()), json.to_owned()));
    restarted.chain.server.on(Method::ListUnspent, Answer::Keyed(answers.into()));
    restarted.watch(&addresses).await.unwrap();
    assert_eq!(balance_after(&restarted).await, Some(Amount::ZERO), "its coins went unlisted");
    assert_eq!(balance_after(&restarted).await, Some(units(9_000)));

    restarted.forget_calls();
    restarted.sync().await.unwrap();
    assert_eq!(restarted.calls(Method::ListUnspent), 0, "once a session is enough");
    assert_eq!(restarted.calls(Method::GetTransaction), 0);
}

/// What a server that lost part of its index, or lies, says about a payment a hundred blocks deep.
fn taken_back(wallet: &Wallet) -> [Ledger; 2] {
    let funded = || Ledger::new().known(&wallet.funding);
    [funded(), funded().mempool(&wallet.payment).unconfirmed(&wallet.payment, 0, FUNDING_SAT)]
}

#[tokio::test]
async fn bug_one_server_never_takes_back_a_payment_that_was_long_settled() {
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    for lie in taken_back(&wallet) {
        let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
        for chain in harness.servers() {
            wallet.ledger().serve_on(chain);
        }
        harness.watch(&[wallet.address()]).await.unwrap();
        harness.sync().await.unwrap();
        harness.drain();

        lie.serve_on(&harness.chain);
        for asked_first in [0, 1] {
            forget_calls_everywhere(&harness);
            assert!(harness.sync().await.unwrap().is_history_complete);
            assert_eq!(servers_asked(&harness, Method::GetHistory).first(), Some(&asked_first));
            let emitted = harness.drain();
            assert_eq!(sightings(&emitted, &wallet.payment), (Vec::new(), 0));
            let balance = balances(&emitted).last().map(|(_, _, balance)| *balance);
            assert_eq!(balance, Some(units(FUNDING_SAT)));
        }
        let restarted = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
        wallet.ledger().serve(&restarted);
        restarted.watch(&[wallet.address()]).await.unwrap();
        restarted.sync().await.unwrap();
        assert!(restarted.records().is_empty(), "the stored height is still the right one");
    }
}

#[tokio::test]
async fn a_deep_reorg_counts_once_every_server_asked_agrees_on_it() {
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    for lie in taken_back(&wallet) {
        // The last is a pool whose other server never answers.
        for (other_servers, is_reachable) in [(0, true), (1, true), (5, true), (1, false)] {
            let harness = Harness::new(Setup { other_servers, ..Setup::on(&BITCOIN) });
            for chain in harness.servers() {
                wallet.ledger().serve_on(chain);
            }
            harness.watch(&[wallet.address()]).await.unwrap();
            harness.sync().await.unwrap();
            harness.drain();

            for chain in harness.servers() {
                lie.serve_on(chain);
            }
            if !is_reachable {
                harness.others[0].server.always(Method::ServerVersion, Answer::HangUp);
            }
            let progress = harness.sync().await.unwrap();
            assert_eq!(progress.is_history_complete, is_reachable, "{other_servers}");
            assert!(servers_asked(&harness, Method::GetHistory).len() <= 3);
            let emitted = harness.drain();
            let (seen, dropped) = sightings(&emitted, &wallet.payment);
            let is_pending = seen
                .iter()
                .any(|record| record.source == TxSource::Whole && record.height.value().is_none());
            assert_eq!(dropped == 1 || is_pending, is_reachable, "{other_servers}: {seen:?}");
        }
    }
}

#[tokio::test]
async fn a_reorg_of_the_last_blocks_needs_no_second_server() {
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    for lie in taken_back(&wallet) {
        let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
        let mined = TIP - 4;
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, mined)
            .unspent(&wallet.payment, 0, FUNDING_SAT, mined)
            .serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();
        harness.sync().await.unwrap();
        lie.serve(&harness);
        assert!(harness.sync().await.unwrap().is_history_complete);
        assert_eq!(servers_asked(&harness, Method::GetHistory), [0]);
    }
}

/// Address 7's history is too long for the first server, and the second lost address 8's.
#[tokio::test]
async fn an_address_only_one_server_takes_back_waits_beside_one_another_refuses() {
    let harness = Harness::new(Setup { other_servers: 1, ..Setup::on(&BITCOIN) });
    let [busy, ours, theirs] = [3, 1, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&vec![(theirs.script_pubkey(), 10_000); 2]);
    let [first, second] = [(0, &busy, 9_000), (1, &ours, 8_000)]
        .map(|(vout, key, sat)| tx_spending(&funding, vout, &[(key.script_pubkey(), sat)]));
    let short = ScriptLedger::new()
        .known(&funding)
        .confirmed(&first, MINED_AT, &[&busy])
        .unspent(&first, 0, MINED_AT);
    let whole = short.clone().confirmed(&second, MINED_AT, &[&ours]).unspent(&second, 0, MINED_AT);
    let keys = [&busy, &ours];
    for chain in harness.servers() {
        whole.serve_on(chain, &keys);
    }
    let addresses = [watched(&BITCOIN, 7, busy.address()), watched(&BITCOIN, 8, ours.address())];
    harness.watch(&addresses).await.unwrap();
    harness.sync().await.unwrap();
    harness.drain();

    let listed = format!(r#"[{{"tx_hash":"{}","height":{MINED_AT}}}]"#, second.compute_txid());
    let answers = [(&busy, REFUSED_HISTORY), (&ours, listed.as_str())]
        .map(|(key, json)| (script_hash(&key.script_pubkey()), json.to_owned()));
    harness.chain.server.always(Method::GetHistory, Answer::Keyed(answers.into()));
    short.serve_on(&harness.others[0], &keys);
    assert!(!harness.sync().await.unwrap().is_history_complete, "no server serves both");
    let emitted = harness.drain();
    let bitcoin = AssetId::Native(BITCOIN.chain);
    assert_eq!(balances(&emitted), [(7, bitcoin, units(9_000)), (8, bitcoin, units(8_000))]);
    assert!(records(&emitted).is_empty());
}

/// Nodes there keep whichever of two conflicting transactions they saw first.
#[tokio::test]
async fn bug_a_dearer_conflict_settles_nothing_on_a_chain_without_replacement() {
    for params in [BITCOIN_CASH, LITECOIN] {
        let (harness, wallet) = synced(Setup::on(&params), kind_of(&params), &[FUNDING_SAT]).await;
        let [send, dearer] = [170_000, 160_000].map(|value| {
            wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), value)])
        });
        let ledger = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
        ledger().mempool(&send).serve(&harness);
        harness.sync().await.unwrap();
        harness.drain();

        ledger().mempool(&dearer).serve(&harness);
        harness.sync().await.unwrap();
        let (seen, _) = sightings(&harness.drain(), &send);
        assert!(seen.is_empty(), "{}: the send can still be mined: {seen:?}", params.chain);

        ledger().confirmed(&dearer, MINED_LATER).serve(&harness);
        harness.sync().await.unwrap();
        let (seen, _) = sightings(&harness.drain(), &send);
        let outcomes: Vec<TxOutcome> = seen.iter().map(|record| record.outcome).collect();
        assert_eq!(outcomes, [TxOutcome::Replaced], "{}", params.chain);
    }
}

/// The first address's cursor already has the payment mined when the pass is cut at the second, and
/// then a reorg takes the block back.
#[tokio::test(start_paused = true)]
async fn bug_a_confirmation_a_cut_pass_reported_is_taken_back_by_a_reorg() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let other = harness.key(kind_of(&BITCOIN), 3);
    let stranger = tx_paying(&[(wallet.theirs.script_pubkey(), 9_000)]);
    let second = tx_spending(&stranger, 0, &[(other.script_pubkey(), 8_000)]);
    let keys = [&wallet.ours, &other];
    let ledger = |height: u32| {
        ScriptLedger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, height, &[&wallet.ours])
            .unspent(&wallet.payment, 0, height)
    };
    harness.watch(&[wallet.address(), watched(&BITCOIN, 8, other.address())]).await.unwrap();
    ledger(0).serve(&harness, &keys);
    harness.sync().await.unwrap();

    ledger(TIP)
        .known(&stranger)
        .confirmed(&second, MINED_LATER, &[&other])
        .unspent(&second, 0, MINED_LATER)
        .serve(&harness, &keys);
    let stalling = StallingSink { stalled_address_id: 8, inner: FakeEventSink::new() };
    let deadline = harness.clock.deadline_in(Duration::from_millis(300));
    let pass = harness.adapter.sync(deadline, &stalling);
    timeout(Duration::from_secs(1), pass).await.expect_err("it is cut at the second address");
    let (seen, _) = sightings(&stalling.inner.drain(), &wallet.payment);
    assert_eq!(seen.last().and_then(|record| record.height.value()), Some(u64::from(TIP)));

    harness.drain();
    ledger(0).serve(&harness, &keys);
    harness.sync().await.unwrap();
    let (seen, dropped) = sightings(&harness.drain(), &wallet.payment);
    let is_taken_back = seen
        .iter()
        .any(|record| record.source == TxSource::Whole && record.height.value().is_none());
    assert!(is_taken_back || dropped > 0, "the row would stay confirmed: {seen:?}");
}

/// Runs a pass at `tip_height` and says how each one reported `tx` ended.
async fn outcomes_at(harness: &Harness, tip_height: u32, tx: &Transaction) -> Vec<TxOutcome> {
    harness.chain.tip(tip_height, BLOCK_UNIX_SECONDS);
    let progress = harness.sync().await.expect("a pass");
    assert!(progress.is_history_complete, "one pass reads it all");
    let (seen, _) = sightings(&harness.drain(), tx);
    seen.into_iter().map(|record| record.outcome).collect()
}

/// Whoever sent it can replace it with a payment to somebody else, which no history here shows.
#[tokio::test]
async fn bug_an_incoming_payment_no_server_lists_any_more_stops_being_pending() {
    for params in CHAINS {
        for is_restarted in [false, true] {
            let mut harness = Harness::new(Setup::on(&params));
            let wallet = Wallet::new(&params, kind_of(&params), &[FUNDING_SAT]);
            let listed = Ledger::new().known(&wallet.funding).mempool(&wallet.payment).unconfirmed(
                &wallet.payment,
                0,
                FUNDING_SAT,
            );
            listed.serve(&harness);
            harness.watch(&[wallet.address()]).await.unwrap();
            harness.sync().await.unwrap();
            harness.drain();

            Ledger::new().serve(&harness);
            for passed in 0..=5 {
                let seen = outcomes_at(&harness, TIP + passed, &wallet.payment).await;
                assert_eq!(seen, [], "{}: another server may list it", params.chain);
            }
            if is_restarted {
                harness = Harness::over(Setup::on(&params), Arc::clone(&harness.cursors));
                Ledger::new().serve(&harness);
                harness.watch(&[wallet.address()]).await.unwrap();
            }
            let seen = outcomes_at(&harness, TIP + 6, &wallet.payment).await;
            assert_eq!(seen, [TxOutcome::Replaced], "{} {is_restarted}", params.chain);
            assert_eq!(outcomes_at(&harness, TIP + 7, &wallet.payment).await, [], "once");

            listed.serve(&harness);
            harness.chain.tip(TIP + 8, BLOCK_UNIX_SECONDS);
            harness.sync().await.unwrap();
            let (seen, _) = sightings(&harness.drain(), &wallet.payment);
            let [record] = seen.as_slice() else { panic!("{seen:?}") };
            let back = (record.outcome, record.amount, record.source == TxSource::Whole);
            assert_eq!(back, (TxOutcome::Success, units(FUNDING_SAT), true), "it came back");
        }
    }
}

#[tokio::test]
async fn an_incoming_payment_one_server_misses_for_a_while_stays_pending() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    harness.watch(&[wallet.address()]).await.unwrap();
    for height in (0..24).step_by(4) {
        Ledger::new().known(&wallet.funding).mempool(&wallet.payment).serve(&harness);
        let seen = outcomes_at(&harness, TIP + height, &wallet.payment).await;
        assert_eq!(seen, [TxOutcome::Success], "{height}");
        Ledger::new().serve(&harness);
        for passed in 1..=3 {
            assert_eq!(outcomes_at(&harness, TIP + height + passed, &wallet.payment).await, []);
        }
    }
}

/// Nobody could say anything about the payment in those blocks.
#[tokio::test]
async fn bug_blocks_in_which_every_server_refused_the_address_never_end_an_incoming_payment() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, other, theirs] = [1, 3, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&[(theirs.script_pubkey(), 510_000)]);
    let payment = tx_spending(&funding, 0, &[(ours.script_pubkey(), 500_000)]);
    let keys = [&ours, &other];
    let addresses = [(7, &ours), (8, &other)].map(|(id, key)| watched(&BITCOIN, id, key.address()));
    harness.watch(&addresses).await.unwrap();
    let listed =
        ScriptLedger::new().known(&funding).pending(&payment, &[&ours]).unspent(&payment, 0, 0);
    listed.serve(&harness, &keys);
    assert_eq!(outcomes_at(&harness, TIP, &payment).await, [TxOutcome::Success]);
    ScriptLedger::new().serve(&harness, &keys);
    assert_eq!(outcomes_at(&harness, TIP, &payment).await, []);

    harness.chain.server.always(
        Method::GetHistory,
        Answer::Keyed(BTreeMap::from([
            (script_hash(&ours.script_pubkey()), REFUSED_HISTORY.to_owned()),
            (script_hash(&other.script_pubkey()), "[]".to_owned()),
        ])),
    );
    for passed in 1..=8 {
        harness.chain.tip(TIP + passed, BLOCK_UNIX_SECONDS);
        harness.sync().await.unwrap();
        assert_eq!(sightings(&harness.drain(), &payment).0, [], "{passed}");
    }

    ScriptLedger::new().serve(&harness, &keys);
    for passed in 9..=13 {
        assert_eq!(outcomes_at(&harness, TIP + passed, &payment).await, [], "{passed}");
    }
    assert_eq!(outcomes_at(&harness, TIP + 14, &payment).await, [TxOutcome::Replaced]);
}

/// `BIP-30` aside, no mempool ever holds one, so it can't come back once its block is gone.
#[tokio::test]
async fn bug_a_block_reward_a_reorg_took_back_stops_being_pending() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let ours = harness.key(ScriptKind::P2wpkh, 1);
    let reward = coinbase_paying(ours.script_pubkey(), 900_000, transaction::Version::TWO);
    harness.watch(&[watched(&BITCOIN, 7, ours.address())]).await.unwrap();
    Ledger::new().confirmed(&reward, TIP).unspent(&reward, 0, 900_000, TIP).serve(&harness);
    assert_eq!(outcomes_at(&harness, TIP, &reward).await, [TxOutcome::Success]);

    Ledger::new().serve(&harness);
    harness.sync().await.unwrap();
    let (_, dropped) = sightings(&harness.drain(), &reward);
    assert_eq!(dropped, 1, "its height goes at once");
    assert_eq!(outcomes_at(&harness, TIP + 6, &reward).await, [TxOutcome::Replaced]);
}

/// A wrong guess about the wallet's own send would invite paying twice.
#[tokio::test]
async fn a_send_no_server_lists_any_more_stays_pending() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let [change, theirs] = [&harness.key(ScriptKind::P2wpkh, 3), &wallet.theirs];
    let outputs = [(theirs.script_pubkey(), 50_000), (change.script_pubkey(), 130_000)];
    let send = wallet.spending(&wallet.payment, 0, &outputs);
    let keys = [&wallet.ours, change];
    let mined = || {
        ScriptLedger::new().known(&wallet.funding).confirmed(
            &wallet.payment,
            MINED_AT,
            &[&wallet.ours],
        )
    };
    let addresses = [wallet.address(), watched(&BITCOIN, 8, change.address())];
    harness.watch(&addresses).await.unwrap();
    mined().pending(&send, &keys).unspent(&send, 1, 0).serve(&harness, &keys);
    harness.sync().await.unwrap();
    let (seen, _) = sightings(&harness.drain(), &send);
    let directions: Vec<TxDirection> = seen.iter().map(|record| record.direction).collect();
    assert_eq!(directions, [TxDirection::Outgoing, TxDirection::Incoming]);

    mined().unspent(&wallet.payment, 0, MINED_AT).serve(&harness, &keys);
    for passed in [0, 6, 100] {
        assert_eq!(outcomes_at(&harness, TIP + passed, &send).await, [], "{passed}");
    }
    let request = harness.request(theirs.address(), 60_000, "2");
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    assert!(is_named(&unsigned, &send.compute_txid().to_string()));
}

/// The send may still be mined if the payment under it comes back.
#[tokio::test]
async fn a_send_on_top_of_a_payment_that_vanished_stays_pending() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, kind_of(&BITCOIN), &[FUNDING_SAT]);
    let send = wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 180_000)]);
    Ledger::new().known(&wallet.funding).mempool(&wallet.payment).mempool(&send).serve(&harness);
    harness.watch(&[wallet.address()]).await.unwrap();
    harness.sync().await.unwrap();
    harness.drain();

    Ledger::new().serve(&harness);
    harness.sync().await.unwrap();
    harness.chain.tip(TIP + 6, BLOCK_UNIX_SECONDS);
    harness.sync().await.unwrap();
    let emitted = harness.drain();
    let ended = [&wallet.payment, &send].map(|tx| {
        let (seen, _) = sightings(&emitted, tx);
        seen.iter().map(|record| record.outcome).collect::<Vec<_>>()
    });
    assert_eq!(ended, [vec![TxOutcome::Replaced], vec![]]);
}

const RELEASED_CURSORS: &str = include_str!("../vectors/released_cursors.json");

/// The wallet whose cursors the vectors hold, over the one `version` wrote as `name`.
async fn upgraded(version: &str, name: &str) -> (Harness, Wallet) {
    let file: Value = serde_json::from_str(RELEASED_CURSORS).expect("the vectors parse");
    let rows = file[version].as_array().expect("cursors");
    let row = rows.iter().find(|row| row["name"] == name).expect("a cursor by that name");
    let bytes = hex::decode(row["cursor"].as_str().expect("hex")).expect("hex");
    let cursors = Arc::new(MemoryCursorStore::new());
    let scope = CursorScope::Address(7);
    cursors.advance(scope, BITCOIN.scan_stream, CursorBytes::new(bytes)).await.expect("stored");
    let harness = Harness::over(Setup::on(&BITCOIN), cursors);
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[500_000]);
    harness.watch(&[wallet.address()]).await.expect("the stored cursor reads");
    (harness, wallet)
}

const RELEASES: [&str; 2] = ["0.4.0", "0.5.0"];

#[tokio::test]
async fn an_upgrade_reads_on_from_the_cursor_a_released_version_wrote() {
    for version in RELEASES {
        for name in ["settled", "misstated"] {
            let (harness, wallet) = upgraded(version, name).await;
            wallet.ledger().serve(&harness);
            assert!(harness.sync().await.unwrap().is_history_complete);
            assert_eq!(harness.calls(Method::GetHistory), 1);
            let emitted = harness.drain();
            assert!(records(&emitted).is_empty(), "{version} {name}: nothing new");
            let balance = balances(&emitted).last().map(|(_, _, balance)| *balance);
            assert_eq!(balance, Some(units(500_000)), "{version} {name}");
        }

        let (harness, wallet) = upgraded(version, "send").await;
        let outputs =
            [(wallet.theirs.script_pubkey(), 100_000), (wallet.ours.script_pubkey(), 399_000)];
        let send = wallet.spending(&wallet.payment, 0, &outputs);
        let mined = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
        mined().mempool(&send).unconfirmed(&send, 1, 399_000).serve(&harness);
        harness.sync().await.unwrap();
        let (seen, _) = sightings(&harness.drain(), &send);
        assert_eq!(seen[0].fee, Some(units(1_000)), "{version}");
        mined().confirmed(&send, TIP).unspent(&send, 1, 399_000, TIP).serve(&harness);
        harness.sync().await.unwrap();
        let (seen, _) = sightings(&harness.drain(), &send);
        assert_eq!(seen[0].height.value(), Some(u64::from(TIP)), "{version}");

        let (harness, wallet) = upgraded(version, "send_unlisted").await;
        wallet.ledger().serve(&harness);
        harness.sync().await.unwrap();
        let request = harness.request(wallet.theirs.address(), 50_000, "2");
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        let txid = send.compute_txid().to_string();
        assert!(is_named(&unsigned, &txid), "{version}: the unlisted send is still known");

        let (harness, wallet) = upgraded(version, "incoming").await;
        Ledger::new().serve(&harness);
        harness.sync().await.unwrap();
        let seen = outcomes_at(&harness, TIP + 6, &wallet.payment).await;
        assert_eq!(seen, [TxOutcome::Replaced], "{version}: it vanished before the upgrade");
    }
}

fn without_witness(tx: &Transaction) -> Transaction {
    let mut stripped = tx.clone();
    for txin in &mut stripped.input {
        txin.witness = Witness::new();
    }
    assert_eq!(stripped.compute_txid(), tx.compute_txid(), "a txid doesn't cover it");
    stripped
}

/// Adding the change address has the next pass read the send again for both of them.
#[tokio::test]
async fn bug_a_send_read_before_keeps_its_change_when_its_address_is_added_from_a_damaged_copy() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT]);
    let change = harness.key(ScriptKind::P2wpkh, 3);
    let outputs = [(wallet.theirs.script_pubkey(), 50_000), (change.script_pubkey(), 130_000)];
    let send = wallet.spending(&wallet.payment, 0, &outputs);
    let keys = [&wallet.ours, &change];
    let listed = |tx: &Transaction| {
        ScriptLedger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT, &[&wallet.ours])
            .pending(tx, &keys)
            .unspent(tx, 1, 0)
    };
    harness.watch(&[wallet.address()]).await.unwrap();
    listed(&send).serve(&harness, &keys);
    harness.sync().await.unwrap();

    let harness = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
    let both = [wallet.address(), watched(&BITCOIN, 8, change.address())];
    harness.watch(&both).await.unwrap();
    listed(&without_witness(&send)).serve(&harness, &keys);
    for is_first in [true, false] {
        harness.sync().await.unwrap();
        let emitted = harness.drain();
        let (seen, _) = sightings(&emitted, &send);
        let directions: Vec<TxDirection> = seen.iter().map(|record| record.direction).collect();
        let expected = [TxDirection::Outgoing, TxDirection::Incoming];
        assert_eq!(directions, if is_first { &expected[..] } else { &[] });
        let held: Vec<Amount> =
            balances(&emitted).into_iter().map(|(_, _, balance)| balance).collect();
        assert_eq!(held, [Amount::ZERO, units(130_000)]);
    }
}

/// While the wallet didn't have the address this spends from, it was a stranger's payment.
#[tokio::test]
async fn a_payment_from_an_address_added_later_still_needs_its_signature() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let wallet = Wallet::new(&BITCOIN, ScriptKind::P2wpkh, &[FUNDING_SAT]);
    let other = harness.key(ScriptKind::P2wpkh, 3);
    let forged = tx_spending(&wallet.payment, 0, &[(other.script_pubkey(), 150_000)]);
    let keys = [&wallet.ours, &other];
    ScriptLedger::new()
        .known(&wallet.funding)
        .confirmed(&wallet.payment, MINED_AT, &[&wallet.ours])
        .pending(&forged, &keys)
        .unspent(&forged, 0, 0)
        .serve(&harness, &keys);
    let paid = watched(&BITCOIN, 8, other.address());
    harness.watch(from_ref(&paid)).await.unwrap();
    assert_eq!(outcomes_at(&harness, TIP, &forged).await, [TxOutcome::Success]);

    harness.watch(&[wallet.address(), paid]).await.unwrap();
    for _ in 0..2 {
        harness.sync().await.unwrap();
        let emitted = harness.drain();
        assert_eq!(sightings(&emitted, &forged).0, []);
        assert!(balances(&emitted).iter().all(|(_, _, balance)| balance.is_zero()));
    }
}

/// Neither release checked who signed a transaction that spends the wallet's coins.
#[tokio::test]
async fn bug_an_upgrade_forgets_the_forged_transaction_a_released_version_stored() {
    for version in RELEASES {
        for (name, relisted) in [
            ("forged_pending", 0),
            ("forged_mined", 0),
            ("forged_pending", TIP - 2),
            ("forged_mined", TIP - 2),
        ] {
            let case = format!("{version} {name} at {relisted}");
            let (harness, wallet) = upgraded(version, name).await;
            let stranger = harness.key(ScriptKind::P2wpkh, 9);
            let pay = |to: &TestKey, change| {
                [(to.script_pubkey(), 100_000), (wallet.ours.script_pubkey(), change)]
            };
            let send = wallet.spending(&wallet.payment, 0, &pay(&wallet.theirs, 399_000));
            let forged = tx_spending(&wallet.payment, 0, &pay(&stranger, 390_000));
            Ledger::new()
                .known(&wallet.funding)
                .confirmed(&wallet.payment, MINED_AT)
                .confirmed(&forged, relisted)
                .unspent(&forged, 1, 390_000, relisted)
                .serve(&harness);
            for _ in 0..2 {
                harness.sync().await.unwrap();
                let emitted = harness.drain();
                let (seen, _) = sightings(&emitted, &send);
                assert!(seen.is_empty(), "{case}: a forged rival settles nothing: {seen:?}");
                let balance = balances(&emitted).last().map(|(_, _, balance)| *balance);
                let expected = if relisted == 0 { 0 } else { 390_000 };
                assert_eq!(balance, Some(units(expected)), "{case}");
            }

            wallet.ledger().serve(&harness);
            harness.sync().await.unwrap();
            let request = harness.request(wallet.theirs.address(), 50_000, "2");
            let unsigned = harness.adapter.build_tx(&request).await.unwrap();
            assert!(is_named(&unsigned, &send.compute_txid().to_string()), "{case}");
            assert!(!is_named(&unsigned, &forged.compute_txid().to_string()), "{case}");
        }
    }
}

/// What the review of the next payment says of an earlier one that needs a coin it spends.
#[derive(Debug, PartialEq, Eq)]
enum Named {
    Not,
    Unconfirmed,
    GivenUp,
}

impl Harness {
    async fn named(&self, tx: &Transaction, to: &TestKey) -> Named {
        let unsigned = self.adapter.build_tx(&self.request(to.address(), 50_000, "2")).await;
        let unsigned = unsigned.expect("the wallet has a coin for it");
        let tracker = self.adapter.pending_tracker().expect("the adapter tracks sends");
        tracker.discard(&unsigned).await.expect("nothing was sent");
        let txid = tx.compute_txid().to_string();
        let mut warnings = unsigned.preview.warnings.iter().map(|warning| &warning.message);
        match warnings.find(|message| message.contains(&txid)) {
            None => Named::Not,
            Some(message) if message.contains("is not confirmed yet") => Named::Unconfirmed,
            Some(message) if message.contains("No server shows") => Named::GivenUp,
            Some(message) => panic!("{message}"),
        }
    }

    async fn pass_at(&self, tip_height: u32) {
        self.chain.tip(tip_height, BLOCK_UNIX_SECONDS);
        self.sync().await.expect("a pass");
        assert!(self.records().is_empty(), "nothing says how either one ended");
    }

    fn calls_unseen(&self, tx: &Transaction) -> bool {
        let unseen = self.adapter.resender().expect("the family can resend").unseen();
        unseen.iter().any(|unseen| unseen.txid.value() == tx.compute_txid().to_string())
    }
}

/// Both spend the same coin, and the wallet never signed the second.
fn send_and_forgery(harness: &Harness, wallet: &Wallet) -> [Transaction; 2] {
    let stranger = harness.key(ScriptKind::P2wpkh, 9);
    let pay = |to: &TestKey, change| {
        [(to.script_pubkey(), 100_000), (wallet.ours.script_pubkey(), change)]
    };
    [
        wallet.spending(&wallet.payment, 0, &pay(&wallet.theirs, 399_000)),
        tx_spending(&wallet.payment, 0, &pay(&stranger, 390_000)),
    ]
}

#[tokio::test]
async fn bug_a_forged_spend_a_released_version_stored_stops_holding_its_coin() {
    for version in RELEASES {
        let (harness, wallet) = upgraded(version, "forged_pending").await;
        let [send, forged] = send_and_forgery(&harness, &wallet);
        // No server lists either, but one still has the send.
        wallet.ledger().known(&send).serve(&harness);
        for passed in 0..=5 {
            harness.pass_at(TIP + passed).await;
            for tx in [&send, &forged] {
                let named = harness.named(tx, &wallet.theirs).await;
                assert_eq!(named, Named::Unconfirmed, "{version} {passed}");
            }
        }
        for passed in [6, 7, 200] {
            harness.pass_at(TIP + passed).await;
            let named = harness.named(&forged, &wallet.theirs).await;
            assert_eq!(named, Named::GivenUp, "{version} {passed}");
            let named = harness.named(&send, &wallet.theirs).await;
            assert_eq!(named, Named::Unconfirmed, "{version} {passed}");
        }
        wallet.ledger().serve(&harness);
        harness.forget_calls();
        harness.pass_at(TIP + 300).await;
        let named = harness.named(&send, &wallet.theirs).await;
        assert_eq!(named, Named::Unconfirmed, "{version}: it was checked");
        assert_eq!(harness.calls(Method::GetTransaction), 0, "{version}: and only once");

        let mined = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
        mined().mempool(&send).unconfirmed(&send, 1, 399_000).serve(&harness);
        harness.sync().await.unwrap();
        let emitted = harness.drain();
        let (seen, _) = sightings(&emitted, &send);
        assert_eq!(seen.len(), 1, "{version}: a server shows it again");
        assert!(sightings(&emitted, &forged).0.is_empty(), "{version}: that settles nothing yet");
        let named = harness.named(&forged, &wallet.theirs).await;
        assert_eq!(named, Named::Not, "{version}: the change of the send is free");

        mined().confirmed(&send, TIP + 1).unspent(&send, 1, 399_000, TIP + 1).serve(&harness);
        harness.chain.tip(TIP + 301, BLOCK_UNIX_SECONDS);
        harness.sync().await.unwrap();
        let emitted = harness.drain();
        let ended = [&send, &forged].map(|tx| {
            let (seen, _) = sightings(&emitted, tx);
            seen.iter().map(|record| record.outcome).collect::<Vec<_>>()
        });
        assert_eq!(ended, [[TxOutcome::Success], [TxOutcome::Replaced]], "{version}");
    }
}

#[tokio::test]
async fn a_send_a_released_version_stored_is_given_up_only_after_every_server_lacks_it() {
    let (harness, wallet) = upgraded("0.5.0", "send_unlisted").await;
    let [send, _] = send_and_forgery(&harness, &wallet);
    let mined = || Ledger::new().known(&wallet.funding).confirmed(&wallet.payment, MINED_AT);
    let relisted = mined().mempool(&send).unconfirmed(&send, 1, 399_000);
    let stored = Arc::clone(&harness.cursors);
    for (is_listed_once, is_known) in [(false, false), (false, true), (true, false)] {
        let cursors = Arc::new(MemoryCursorStore::new());
        let scope = CursorScope::Address(7);
        let cursor = stored.load_scan(scope, BITCOIN.scan_stream).await.unwrap().unwrap();
        cursors.advance(scope, BITCOIN.scan_stream, cursor).await.unwrap();
        let harness = Harness::over(Setup { other_servers: 2, ..Setup::on(&BITCOIN) }, cursors);
        harness.watch(&[wallet.address()]).await.unwrap();
        for chain in harness.servers() {
            wallet.ledger().serve_on(chain);
        }
        if is_known {
            wallet.ledger().known(&send).serve_on(&harness.others[1]);
        }
        harness.pass_at(TIP + 1).await;
        if is_listed_once {
            relisted.serve(&harness);
            harness.sync().await.unwrap();
            harness.drain();
            wallet.ledger().serve(&harness);
        }
        for passed in 2..=6 {
            harness.pass_at(TIP + passed).await;
            let named = harness.named(&send, &wallet.theirs).await;
            assert_eq!(named, Named::Unconfirmed, "{passed}");
        }
        let is_checked = is_listed_once || is_known;
        for passed in [7, 13, 200] {
            harness.pass_at(TIP + passed).await;
            assert_eq!(
                harness.named(&send, &wallet.theirs).await,
                if is_checked { Named::Unconfirmed } else { Named::GivenUp },
                "listed once: {is_listed_once}, known: {is_known}, {passed}"
            );
        }
    }
}

/// The later payment pays less, so only a block says that the earlier one can't come back.
#[tokio::test]
async fn bug_a_dropped_send_a_released_version_stored_ends_once_its_coin_is_spent() {
    for version in RELEASES {
        for (blocks, expected) in [
            (1, Named::Unconfirmed),
            (5, Named::Unconfirmed),
            (6, Named::GivenUp),
            (12, Named::GivenUp),
        ] {
            let context = format!("{version} after {blocks} blocks");
            let (older, wallet) = upgraded(version, "send_unlisted").await;
            let [send, _] = send_and_forgery(&older, &wallet);
            wallet.ledger().serve(&older);
            for passed in 0..=blocks {
                older.pass_at(TIP + passed).await;
            }
            let harness = Harness::over(Setup::on(&BITCOIN), Arc::clone(&older.cursors));
            harness.watch(&[wallet.address()]).await.unwrap();
            wallet.ledger().serve(&harness);
            harness.pass_at(TIP + blocks).await;
            harness.clock.advance(Duration::from_hours(1));
            assert!(harness.calls_unseen(&send), "{context}: it reads as pending again");
            assert_eq!(harness.named(&send, &wallet.theirs).await, expected, "{context}");

            let outputs =
                [(wallet.theirs.script_pubkey(), 50_000), (wallet.ours.script_pubkey(), 449_500)];
            let later = wallet.spending(&wallet.payment, 0, &outputs);
            let listing = |height| {
                Ledger::new()
                    .known(&wallet.funding)
                    .confirmed(&wallet.payment, MINED_AT)
                    .confirmed(&later, height)
                    .unspent(&later, 1, 449_500, height)
            };
            listing(0).serve(&harness);
            assert_eq!(outcomes_at(&harness, TIP + blocks, &send).await, [], "{context}");
            assert!(harness.calls_unseen(&send), "{context}: nothing has ended it yet");
            listing(TIP).serve(&harness);
            let ended = outcomes_at(&harness, TIP + blocks + 1, &send).await;
            assert_eq!(ended, [TxOutcome::Replaced], "{context}");
            assert!(!harness.calls_unseen(&send), "{context}");
        }
    }
}

#[tokio::test]
async fn bug_a_pass_asks_only_for_the_histories_that_changed() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, other, theirs] = [1, 3, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&vec![(theirs.script_pubkey(), 10_000); 3]);
    let pay = |vout, key: &TestKey, sat| tx_spending(&funding, vout, &[(key.script_pubkey(), sat)]);
    let (mined, waiting, later) =
        (pay(0, &ours, 9_000), pay(1, &ours, 8_000), pay(2, &other, 7_000));
    let keys = [&ours, &other];
    let ledger = ScriptLedger::new()
        .known(&funding)
        .confirmed(&mined, MINED_AT, &[&ours])
        .unspent(&mined, 0, MINED_AT)
        .pending(&waiting, &[&ours])
        .unspent(&waiting, 0, 0);
    let addresses = [watched(&BITCOIN, 7, ours.address()), watched(&BITCOIN, 8, other.address())];
    harness.watch(&addresses).await.unwrap();
    let asked_after = async |ledger: &ScriptLedger| {
        ledger.serve(&harness, &keys);
        ledger.announce(&harness, &keys);
        harness.forget_calls();
        assert!(harness.sync().await.unwrap().is_history_complete);
        let reported: Vec<Amount> =
            balances(&harness.drain()).into_iter().map(|(_, _, balance)| balance).collect();
        (harness.calls(Method::GetHistory), reported)
    };
    let held = |first, second| vec![units(first), units(second)];
    assert_eq!(asked_after(&ledger).await, (2, held(17_000, 0)));
    assert_eq!(asked_after(&ledger).await, (0, held(17_000, 0)));
    let moved = ledger.confirmed(&later, TIP, &[&other]).unspent(&later, 0, TIP);
    assert_eq!(asked_after(&moved).await, (1, held(17_000, 7_000)));
    assert_eq!(asked_after(&moved).await, (0, held(17_000, 7_000)));
    let request = harness.request(theirs.address(), 5_000, "2");
    harness.adapter.build_tx(&request).await.expect("the coins are as spendable as before");
}

/// A payout from five parents to address 7, whose first parents pay `senders`.
struct Payout {
    parents: Vec<Transaction>,
    tx: Transaction,
}

impl Payout {
    fn new(ours: &TestKey, senders: &[ScriptBuf]) -> Self {
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2).script_pubkey();
        let parents: Vec<Transaction> = (0..5)
            .map(|index| {
                let paid = senders.get(index).unwrap_or(&theirs);
                tx_paying(&vec![(paid.clone(), 10_000); index + 1])
            })
            .collect();
        let spent: Vec<OutPoint> =
            parents.iter().map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 }).collect();
        let tx = tx_spending_each(&spent, &[(ours.script_pubkey(), 45_000)]);
        Self { parents, tx }
    }

    fn ledger(&self, height: u32) -> Ledger {
        let known = self.parents.iter().fold(Ledger::new(), Ledger::known);
        known.confirmed(&self.tx, height).unspent(&self.tx, 0, 45_000, height)
    }
}

#[tokio::test]
async fn a_mined_payout_costs_one_parent_which_names_its_sender() {
    let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
    let [first, second] = [5, 6].map(|seed| test_key(&BITCOIN, ScriptKind::P2wpkh, seed));
    let unnamed = ScriptBuf::from(vec![0x6a]);
    let name = |key: &TestKey| Some(key.address().to_owned());
    for (senders, height, parents, sender) in [
        (vec![first.script_pubkey()], MINED_AT, 1, name(&first)),
        (vec![unnamed.clone(), second.script_pubkey()], MINED_AT, 2, name(&second)),
        (vec![unnamed.clone(), unnamed.clone()], MINED_AT, 2, None),
        (vec![first.script_pubkey()], 0, 5, name(&first)),
    ] {
        let harness = Harness::new(Setup::on(&BITCOIN));
        let payout = Payout::new(&ours, &senders);
        payout.ledger(height).serve(&harness);
        harness.watch(&[watched(&BITCOIN, 7, ours.address())]).await.unwrap();
        assert!(harness.sync().await.unwrap().is_history_complete);
        assert_eq!(harness.calls(Method::GetTransaction), 1 + parents, "{height}");
        let recorded = harness.records();
        let [record] = recorded.as_slice() else { panic!("{recorded:?}") };
        assert_eq!((record.direction, record.amount), (TxDirection::Incoming, units(45_000)));
        assert_eq!((record.counterparty.clone(), record.fee), (sender, None));
    }
}

/// A sender without a name is no reason to hold up a payment.
#[tokio::test]
async fn a_parent_that_only_names_the_sender_never_holds_an_address_up() {
    let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
    let harness = Harness::new(Setup::on(&BITCOIN));
    let payout = Payout::new(&ours, &[]);
    payout.ledger(MINED_AT).serve(&harness);
    serve_transactions(&harness.chain, &[&payout.tx], &[(&payout.parents[0], UNKNOWN_TX)]);
    harness.watch(&[watched(&BITCOIN, 7, ours.address())]).await.unwrap();
    assert!(harness.sync().await.unwrap().is_history_complete);
    let recorded = harness.records();
    assert_eq!((recorded[0].amount, recorded[0].counterparty.as_deref()), (units(45_000), None));
}

/// The refused address may be the one that paid.
#[tokio::test]
async fn a_pass_with_a_refused_address_reads_every_parent() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, busy] = [1, 3].map(|seed| harness.key(ScriptKind::P2wpkh, seed));
    let payout = Payout::new(&ours, &[]);
    payout.ledger(MINED_AT).serve(&harness);
    let listed = format!(r#"[{{"tx_hash":"{}","height":{MINED_AT}}}]"#, payout.tx.compute_txid());
    let answers = [(&busy, REFUSED_HISTORY), (&ours, listed.as_str())]
        .map(|(key, json)| (script_hash(&key.script_pubkey()), json.to_owned()));
    harness.chain.server.always(Method::GetHistory, Answer::Keyed(answers.into()));
    let addresses = [watched(&BITCOIN, 7, busy.address()), watched(&BITCOIN, 8, ours.address())];
    harness.watch(&addresses).await.unwrap();
    harness.sync().await.unwrap();
    assert_eq!(harness.calls(Method::GetTransaction), 6);
}

/// The server hides the payment the forged transaction spends, whose first input is a stranger's.
#[tokio::test]
async fn a_conflict_whose_hidden_parent_paid_the_wallet_is_still_checked_for_its_signature() {
    for is_restarted in [false, true] {
        let (mut harness, wallet) =
            synced(Setup::on(&BITCOIN), kind_of(&BITCOIN), &[FUNDING_SAT]).await;
        let send = wallet.spending(&wallet.payment, 0, &[(wallet.theirs.script_pubkey(), 170_000)]);
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&send)
            .serve(&harness);
        harness.sync().await.unwrap();
        harness.drain();
        if is_restarted {
            harness = Harness::over(Setup::on(&BITCOIN), Arc::clone(&harness.cursors));
            harness.watch(&[wallet.address()]).await.unwrap();
        }

        let foreign = tx_paying(&vec![(wallet.theirs.script_pubkey(), 50_000); 2]);
        let spent =
            [&foreign, &wallet.payment].map(|tx| OutPoint { txid: tx.compute_txid(), vout: 0 });
        let forged = tx_spending_each(&spent, &[(wallet.ours.script_pubkey(), 200_000)]);
        Ledger::new()
            .known(&foreign)
            .known(&wallet.payment)
            .known(&wallet.funding)
            .confirmed(&forged, MINED_LATER)
            .serve(&harness);
        for _ in 0..2 {
            harness.sync().await.unwrap();
            let (seen, _) = sightings(&harness.drain(), &send);
            assert!(seen.is_empty(), "the wallet signed only the send: {seen:?}");
        }
    }
}

/// The fake holds a deferred answer back until the next request comes in.
#[tokio::test(start_paused = true)]
async fn a_long_history_downloads_two_batches_at_a_time() {
    let harness = Harness::new(Setup::on(&BITCOIN));
    let [ours, theirs] = [1, 2].map(|seed| harness.key(kind_of(&BITCOIN), seed));
    let funding = tx_paying(&vec![(theirs.script_pubkey(), 2_000); 40]);
    let mut payments: Vec<Transaction> =
        (0..40).map(|vout| tx_spending(&funding, vout, &[(ours.script_pubkey(), 1_000)])).collect();
    payments.sort_by_key(Transaction::compute_txid);
    let ledger = Ledger::new().known(&funding);
    let ledger = payments.iter().fold(ledger, |ledger, tx| ledger.confirmed(tx, MINED_AT));
    ledger.serve(&harness);
    let answers: Vec<String> =
        payments.iter().map(|tx| quoted(&hex::encode(serialize(tx)))).collect();
    harness.chain.server.on(Method::GetTransaction, Answer::DeferredEach(answers[..20].to_vec()));
    harness.watch(&[watched(&BITCOIN, 7, ours.address())]).await.unwrap();
    assert!(harness.sync().await.unwrap().is_history_complete);
    assert_eq!(harness.records().len(), 40);
}
