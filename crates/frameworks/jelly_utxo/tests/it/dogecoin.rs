use std::slice::from_ref;

use bitcoin::transaction::Version;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, CursorScope, CursorStore as _, FeeSelection,
    ScriptKind, TxWarningKind,
    test_util::{TxRequestBuilder, balances, records},
};
use jelly_electrum::Method;
use jelly_utxo::test_util::{TIP, cursor_summary, units};

use crate::common::{
    CHANGE_VOUT, DOGECOIN, Harness, Ledger, Setup, Wallet, coinbase_paying, decode, header_vector,
    payload, quoted, synced, watched,
};

const FUNDING_KOINU: u64 = 1_000_000_000;
const PAYMENT_KOINU: u64 = 100_000_000;
const DUST_KOINU: u64 = 1_000_000;
/// A 226-byte one-input, two-output P2PKH spend at the recommended 1000 koinu per byte.
const FEE_KOINU: u64 = 226_000;

const KIND: ScriptKind = ScriptKind::P2pkh;

#[tokio::test]
async fn a_wallet_syncs_through_merge_mined_headers() {
    let harness = Harness::new(Setup::on(&DOGECOIN));
    let wallet = Wallet::new(&DOGECOIN, KIND, &[FUNDING_KOINU]);
    wallet.ledger().serve(&harness);
    let merge_mined = header_vector("dogecoin5000000");
    harness
        .serve(Method::HeadersSubscribe, &format!(r#"{{"height":{TIP},"hex":"{merge_mined}"}}"#));
    harness.serve(Method::BlockHeader, &quoted(&merge_mined));
    harness.watch(&[wallet.address()]).await.unwrap();

    let progress = harness.sync().await.unwrap();
    assert_eq!(progress.tip_height, Some(u64::from(TIP)));
    let emitted = harness.drain();
    let record = records(&emitted).into_iter().next().expect("the payment is recorded");
    assert_eq!(record.amount, units(FUNDING_KOINU));
    assert_eq!(record.timestamp, Some(1_702_188_235), "the time the merge-mined header carries");
}

#[tokio::test]
async fn the_normal_level_pays_the_recommended_rate_without_asking_for_an_estimate() {
    let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[FUNDING_KOINU]).await;
    harness.serve(Method::EstimateFee, "1.63426479");
    harness.forget_calls();
    let request = TxRequestBuilder::new(
        7,
        wallet.theirs.address(),
        AssetId::Native(DOGECOIN.chain),
        units(PAYMENT_KOINU),
    )
    .fee(FeeSelection::NORMAL)
    .build();
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.custom, Some(FeeSelection::Rate { rate: "1000".to_owned() }));
    for method in [Method::EstimateFee, Method::FeeHistogram] {
        assert_eq!(harness.calls(method), 0, "{method}");
    }

    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    let payload = payload(&unsigned);
    assert_eq!(unsigned.preview.fee, payload.fee);
    assert_eq!(payload.fee, units(FEE_KOINU));
    let detail = |label: &str| {
        unsigned.preview.details.iter().find(|row| row.label == label).map(|row| row.value.as_str())
    };
    assert_eq!(detail("Fee rate"), Some("1000 koinu/B"));
    assert_eq!(detail("Size"), Some("226 bytes"));
}

#[tokio::test]
async fn a_rate_below_the_recommendation_is_slow_and_below_the_relay_floor_is_refused() {
    let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[FUNDING_KOINU]).await;
    let slow = harness
        .adapter
        .build_tx(&harness.request(
            wallet.theirs.address(),
            PAYMENT_KOINU,
            &DOGECOIN.min_relay_fee.format_sat_per_vb(),
        ))
        .await
        .unwrap();
    assert!(
        slow.preview.warnings.iter().any(|warning| warning.message.contains("long time")),
        "{:?}",
        slow.preview.warnings
    );
    harness.adapter.pending_tracker().expect("pending").discard(&slow).await.unwrap();

    let error = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), PAYMENT_KOINU, "50"))
        .await
        .expect_err("half the relay floor");
    assert!(error.to_string().contains("koinu/B"), "{error}");
}

#[tokio::test]
async fn an_output_below_the_soft_dust_limit_is_never_written() {
    let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[FUNDING_KOINU]).await;
    let error = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), DUST_KOINU - 1, "1000"))
        .await
        .expect_err("below the soft dust limit");
    assert!(error.to_string().contains("0.01 DOGE"), "{error}");
    harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), DUST_KOINU, "1000"))
        .await
        .expect("exactly the soft dust limit");

    let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[FUNDING_KOINU]).await;
    let almost_all = FUNDING_KOINU - FEE_KOINU - DUST_KOINU / 2;
    let unsigned = harness
        .adapter
        .build_tx(&harness.request(wallet.theirs.address(), almost_all, "1000"))
        .await
        .unwrap();
    let payload = payload(&unsigned);
    assert_eq!(payload.tx.output.len(), 1, "no change output");
    assert!(payload.donated > Amount::ZERO);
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

#[tokio::test]
async fn a_dogecoin_payment_can_be_replaced_at_a_higher_rate() {
    let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[FUNDING_KOINU]).await;
    let unsigned = harness
        .adapter
        .build_tx(&harness.request(
            wallet.theirs.address(),
            PAYMENT_KOINU,
            &DOGECOIN.min_relay_fee.format_sat_per_vb(),
        ))
        .await
        .unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let original = decode(signed.raw.as_bytes());
    assert!(original.input.iter().all(|txin| txin.sequence.is_rbf()));

    harness.queue_transactions(from_ref(&original));
    harness.queue_transactions(from_ref(&wallet.payment));
    let bump = harness.adapter.fee_bump().expect("dogecoin replaces");
    let replacement = bump.build_bump(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    let after = payload(&replacement);
    let before = payload(&unsigned);
    assert_eq!(after.replaces.map(|txid| txid.to_string()).as_deref(), Some(signed.txid.value()));
    assert_eq!(after.to, wallet.theirs.address());
    assert_eq!(replacement.preview.amount, units(PAYMENT_KOINU));
    assert!(after.fee > before.fee);
    assert!(after.tx.output.get(CHANGE_VOUT as usize).is_some());
    assert!(after.fee >= units(FEE_KOINU), "{}", after.fee);
}

/// Dogecoin Core's wallet adds 100 koinu/B, ten times what its node asks for.
#[tokio::test]
async fn bug_bumping_a_payment_at_the_normal_rate_moves_it_by_a_useful_step() {
    let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[FUNDING_KOINU]).await;
    let request = harness.request(wallet.theirs.address(), PAYMENT_KOINU, "1000");
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
    let serve_original = || {
        harness.queue_transactions(from_ref(&decode(signed.raw.as_bytes())));
        harness.queue_transactions(from_ref(&wallet.payment));
    };

    let bump = harness.adapter.fee_bump().expect("dogecoin replaces");
    serve_original();
    let quote = bump.quote_bump(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    serve_original();
    let replacement = bump.build_bump(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    assert!(replacement.preview.fee >= units(226 * 1_100), "{}", replacement.preview.fee);
    assert_eq!(quote.fee, replacement.preview.fee);
    assert!(quote.levels.iter().all(|row| row.fee == quote.fee), "{:?}", quote.levels);

    // The node takes less, so the user can still choose it.
    let least = FeeSelection::Rate { rate: "1011".to_owned() };
    serve_original();
    let replacement = bump.build_bump(&signed.txid, &least).await.unwrap();
    assert!(replacement.preview.fee < units(226 * 1_020), "{}", replacement.preview.fee);
}

/// A float holds no odd number of koinu above 2^53, about 90 million DOGE.
#[tokio::test]
async fn an_amount_above_what_a_float_holds_stays_exact() {
    for funded in [9_007_199_254_740_993, 999_999_999_999_999_999] {
        let (harness, wallet) = synced(Setup::on(&DOGECOIN), KIND, &[funded]).await;
        harness.sync().await.unwrap();
        let reported = balances(&harness.drain()).last().map(|(_, _, balance)| *balance);
        assert_eq!(reported, Some(units(funded)));
        let scope = CursorScope::Address(7);
        let cursor = harness.cursors.load_scan(scope, DOGECOIN.scan_stream).await.unwrap().unwrap();
        assert_eq!(cursor.with_bytes(cursor_summary), Some((units(funded), 1)));

        let paid = funded - 500_000_001;
        let unsigned = harness
            .adapter
            .build_tx(&harness.request(wallet.theirs.address(), paid, "1000"))
            .await
            .unwrap();
        assert_eq!(unsigned.preview.amount, units(paid));
        let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).unwrap();
        let outputs: Vec<u64> =
            decode(signed.raw.as_bytes()).output.iter().map(|txout| txout.value.to_sat()).collect();
        assert_eq!(outputs, [paid, 500_000_001 - FEE_KOINU]);
    }
}

#[tokio::test]
async fn a_coinbase_output_waits_two_hundred_forty_blocks() {
    for (confirmations, is_spendable) in [(150u32, false), (239, false), (240, true)] {
        let harness = Harness::new(Setup::on(&DOGECOIN));
        let ours = harness.key(KIND, 1);
        let theirs = harness.key(KIND, 2);
        let coinbase = coinbase_paying(ours.script_pubkey(), FUNDING_KOINU, Version::ONE);
        let mined = TIP + 1 - confirmations;
        Ledger::new()
            .confirmed(&coinbase, mined)
            .unspent(&coinbase, 0, FUNDING_KOINU, mined)
            .serve(&harness);
        harness.watch(&[watched(&DOGECOIN, 7, ours.address())]).await.unwrap();
        harness.sync().await.unwrap();

        let built = harness
            .adapter
            .build_tx(&harness.request(theirs.address(), PAYMENT_KOINU, "1000"))
            .await;
        match built {
            Ok(_) => assert!(is_spendable, "{confirmations}"),
            Err(error) => {
                assert!(!is_spendable, "{confirmations}: {error}");
                assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
            }
        }
    }
}
