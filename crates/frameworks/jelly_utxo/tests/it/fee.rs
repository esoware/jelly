use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, FeeLevel, FeeQuote, FeeRate, FeeSelection,
    ScriptKind, TxRequest, UnsignedTx,
    test_util::{FakeClock, TxRequestBuilder},
};
use jelly_electrum::{Method, test_util::Answer};
use jelly_utxo::{
    BumpMethod, FeeApi, RecommendedFees, UtxoError, UtxoParams,
    test_util::{BLOCK_UNIX_SECONDS, MINED_AT, TIP, kwu, units},
};

use crate::common::{
    AUCTIONED, BITCOIN, BITCOIN_CASH, CHANGE_VOUT, DOGECOIN, FakeFeeApi, Harness, LITECOIN, Ledger,
    Setup, Wallet, at, decode, drain, every_level_at, fee_rate_vectors, number, quoted_rate,
    synced, text,
};

const FUNDING_SAT: u64 = 500_000;

/// Every level is above both chains' wallet floors.
const fn recommended() -> RecommendedFees {
    RecommendedFees {
        hour: FeeRate::from_sat_per_kwu(2_750),
        half_hour: FeeRate::from_sat_per_kwu(3_000),
        fastest: FeeRate::from_sat_per_kwu(4_000),
        minimum: None,
    }
}

const fn native(params: &UtxoParams) -> AssetId {
    AssetId::Native(params.chain)
}

fn payment(wallet: &Wallet, params: &UtxoParams, fee: FeeSelection) -> TxRequest {
    TxRequestBuilder::new(7, wallet.theirs.address(), native(params), units(100_000))
        .fee(fee)
        .build()
}

async fn quote_over(harness: &Harness, wallet: &Wallet) -> Result<FeeQuote, ChainError> {
    let request = payment(wallet, &harness.params, FeeSelection::NORMAL);
    harness.adapter.quote_fee(&request).await
}

#[tokio::test]
async fn the_fee_services_half_hour_rate_is_preferred_over_the_servers_own_estimator() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, Arc::clone(&api)), ScriptKind::P2wpkh, &[FUNDING_SAT])
                .await;

        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), recommended().half_hour);
        assert_eq!(api.calls(), 1);
        assert_eq!(harness.calls(Method::EstimateFee), 0, "the estimator was never asked");
    }
}

#[tokio::test]
async fn a_quote_prices_every_level_at_the_fee_it_builds_at() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let tracker = harness.adapter.pending_tracker().expect("the adapter tracks pending sends");

        let quote = quote_over(&harness, &wallet).await.unwrap();
        let levels: Vec<FeeLevel> = quote.levels.iter().map(|row| row.level).collect();
        assert_eq!(levels, FeeLevel::ALL, "{}", params.chain);
        assert!(
            quote.levels.windows(2).all(|pair| match pair {
                [slower, faster] => slower.fee < faster.fee,
                _ => false,
            }),
            "{}: {:?}",
            params.chain,
            quote.levels
        );
        for row in &quote.levels {
            let level = FeeSelection::Level { level: row.level };
            let built = harness.adapter.build_tx(&payment(&wallet, &params, level)).await.unwrap();
            assert_eq!(built.preview.fee, row.fee, "{} {}", params.chain, row.level);
            tracker.discard(&built).await.unwrap();
        }
    }
}

fn targets_of(quote: &FeeQuote) -> Vec<Option<u16>> {
    quote.levels.iter().map(|row| row.target_blocks).collect()
}

/// The fee service prices its next three projected blocks, whatever the chain asks an estimator.
#[tokio::test]
async fn a_level_names_the_blocks_its_own_source_aims_at() {
    for (params, estimated, read) in
        [(BITCOIN, [6, 3, 2], [6, 3, 1]), (LITECOIN, [24, 6, 2], [24, 6, 2])]
    {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(targets_of(&quote), [3, 2, 1].map(Some), "{}", params.chain);

        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        for rate in ["0.00015", "0.0002", "0.0003"] {
            harness.chain.server.on(Method::EstimateFee, Answer::Result(rate.to_owned()));
        }
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(targets_of(&quote), estimated.map(Some), "{}", params.chain);

        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.serve(Method::EstimateFee, "-1");
        harness.serve(Method::FeeHistogram, "[[90,1000000],[60,2000000],[30,3000000]]");
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(targets_of(&quote), read.map(Some), "{}", params.chain);
    }
}

#[tokio::test]
async fn levels_that_cost_the_same_name_no_target() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(every_level_at(kwu(1), Some(kwu(1)))));
        let (floored, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let quote = quote_over(&floored, &wallet).await.unwrap();
        assert_eq!(targets_of(&quote), [None; 3], "{}", params.chain);

        let (empty, wallet) = synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        empty.serve(Method::EstimateFee, "-1");
        empty.serve(Method::FeeHistogram, "[]");
        let quote = quote_over(&empty, &wallet).await.unwrap();
        assert_eq!(targets_of(&quote), [None; 3], "{}", params.chain);
    }
}

#[tokio::test]
async fn a_faster_level_never_pays_less_than_a_slower_one() {
    for params in AUCTIONED {
        let inverted = RecommendedFees {
            hour: kwu(5_000),
            half_hour: kwu(4_000),
            fastest: kwu(3_000),
            minimum: None,
        };
        let api = Arc::new(FakeFeeApi::answering(inverted));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), kwu(5_000), "{}", params.chain);
        assert!(quote.levels.iter().all(|row| row.fee == quote.fee), "{:?}", quote.levels);
    }
}

#[tokio::test]
async fn a_silent_fee_service_falls_through_to_the_server_estimator() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::silent());
        let (harness, wallet) =
            synced(Setup::with_fees(&params, Arc::clone(&api)), ScriptKind::P2wpkh, &[FUNDING_SAT])
                .await;
        harness.serve(Method::EstimateFee, "0.00015");

        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), kwu(3_750), "{}", params.chain);
        assert_eq!(api.calls(), 1);

        let mode = if matches!(params.bump_method, Some(BumpMethod::Replace { .. })) {
            "ECONOMICAL"
        } else {
            "CONSERVATIVE"
        };
        let asked = harness.chain.server.calls_to(Method::EstimateFee);
        assert!(asked.iter().all(|call| call.params.contains(mode)), "{}: {asked:?}", params.chain);
        assert!(!asked.is_empty());
    }
}

#[tokio::test]
async fn a_node_with_no_estimate_falls_through_to_the_mempool_histogram_at_each_chains_target() {
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.serve(Method::EstimateFee, "-1");
        harness.serve(Method::FeeHistogram, "[[30,2500000],[15,3000000],[1,20000000]]");

        let quote = quote_over(&harness, &wallet).await.unwrap();
        // Bitcoin's three blocks fill up inside the bucket at fifteen. Litecoin's six fill up
        // inside the one at one, and its wallet floor is higher.
        let expected = if params.chain == BITCOIN.chain { kwu(4_000) } else { kwu(2_500) };
        assert_eq!(quoted_rate(&quote), expected, "{}", params.chain);
    }
}

#[tokio::test]
async fn with_nothing_to_go_on_the_floor_is_all_that_is_offered() {
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.serve(
            Method::MempoolInfo,
            r#"{"mempoolminfee":0.00002,"minrelaytxfee":0.00001,"incrementalrelayfee":0.00001}"#,
        );
        harness.serve(Method::EstimateFee, "-1");
        harness.serve(Method::FeeHistogram, "[]");

        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(
            quoted_rate(&quote),
            kwu(500).max(params.min_tx_fee),
            "a mempool charging more is the floor, and the wallet floor still holds"
        );
    }
}

const UNREAD_MARKET: &str =
    "The current network fees could not be read. This fee may be too low to confirm.";

/// No call fails, because the next one would wait out a cooldown the frozen clock never leaves.
fn stop_estimating(harness: &Harness) {
    harness.serve(Method::EstimateFee, "-1");
    harness.serve(Method::FeeHistogram, "[[1,5000000],[20,1000000]]");
}

fn warnings_of(tx: &UnsignedTx) -> Vec<&str> {
    tx.preview.warnings.iter().map(|warning| warning.message.as_str()).collect()
}

#[tokio::test(start_paused = true)]
async fn bug_a_send_priced_with_no_fee_source_answering_says_so() {
    for params in AUCTIONED {
        let setup = Setup::with_fees(&params, Arc::new(FakeFeeApi::silent()));
        let (harness, wallet) = synced(setup, ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.serve(Method::EstimateFee, "-1");
        let refusal = Answer::Error { code: 1, message: "bitcoind is not reachable".to_owned() };
        harness.chain.server.always(Method::FeeHistogram, refusal);
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), params.min_tx_fee, "{}", params.chain);
        assert!(quote.levels.is_empty(), "nobody gave these rates: {:?}", quote.levels);

        // A rate fifty times the floor may be low too, and no reading calls it high.
        let custom = at(kwu(params.min_tx_fee.sat_per_kwu() * 50));
        for fee in [FeeSelection::NORMAL, custom] {
            let built = harness.adapter.build_tx(&payment(&wallet, &params, fee)).await.unwrap();
            assert_eq!(warnings_of(&built), [UNREAD_MARKET], "{}", params.chain);
            harness.adapter.pending_tracker().unwrap().discard(&built).await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_histogram_out_of_order_is_no_reading() {
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        stop_estimating(&harness);
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert!(quote.levels.is_empty(), "{}: {:?}", params.chain, quote.levels);
    }
}

#[tokio::test]
async fn bug_a_good_fee_reading_outlives_an_outage_of_some_minutes() {
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.serve(Method::EstimateFee, "0.00015");
        let read = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&read), kwu(3_750), "{}", params.chain);

        harness.clock.advance(Duration::from_secs(60));
        stop_estimating(&harness);
        assert_eq!(quote_over(&harness, &wallet).await.unwrap(), read, "{}", params.chain);
        let request = payment(&wallet, &params, FeeSelection::NORMAL);
        let built = harness.adapter.build_tx(&request).await.unwrap();
        assert_eq!(built.preview.fee, read.fee);
        assert!(warnings_of(&built).is_empty(), "{:?}", warnings_of(&built));
        harness.adapter.pending_tracker().unwrap().discard(&built).await.unwrap();

        harness.clock.advance(Duration::from_secs(600));
        let unread = quote_over(&harness, &wallet).await.unwrap();
        assert!(unread.levels.is_empty(), "{}: {:?}", params.chain, unread.levels);

        // The next build after the network returns has a real price again.
        harness.serve(Method::EstimateFee, "0.00015");
        harness.clock.advance(Duration::from_secs(5));
        assert_eq!(quote_over(&harness, &wallet).await.unwrap(), read, "{}", params.chain);
    }
}

#[tokio::test(start_paused = true)]
async fn a_flat_market_needs_no_reading() {
    for params in [BITCOIN_CASH, DOGECOIN] {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2pkh, &[10_000_000_000]).await;
        let refusal = Answer::Error { code: 1, message: "bitcoind is not reachable".to_owned() };
        harness.chain.server.always(Method::MempoolInfo, refusal);
        let request = harness.request(wallet.theirs.address(), 1_000_000_000, "1000");
        let request = TxRequest { fee: FeeSelection::NORMAL, ..request };
        let quote = harness.adapter.quote_fee(&request).await.unwrap();
        assert_eq!(quote.levels.len(), 1, "{}", params.chain);
        let built = harness.adapter.build_tx(&request).await.unwrap();
        assert!(!warnings_of(&built).contains(&UNREAD_MARKET), "{}", params.chain);
    }
}

#[tokio::test]
async fn a_level_never_drops_below_the_wallet_minimum() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(every_level_at(kwu(1), Some(kwu(1)))));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), params.min_tx_fee, "{}", params.chain);
    }
}

#[tokio::test]
async fn an_unreadable_server_floor_falls_back_to_the_fee_services_floor() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(every_level_at(kwu(100), Some(kwu(3_000)))));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.chain.server.always(
            Method::MempoolInfo,
            Answer::Error { code: 1, message: "unknown method".to_owned() },
        );

        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), kwu(3_000));
    }
}

const ABSURD_FLOORS: &str =
    r#"{"mempoolminfee":0.05,"minrelaytxfee":0.00001,"incrementalrelayfee":0.05}"#;

#[tokio::test]
async fn bug_one_servers_absurd_floor_never_sets_the_fee_or_refuses_a_sane_rate() {
    let two = every_level_at(kwu(500), Some(kwu(250)));
    // Without the fee service nothing vouches for a floor, so it counts up to a limit.
    for (fees, highest) in [(Some(two), 500), (None, 12_500)] {
        let api = Arc::new(fees.map_or_else(FakeFeeApi::silent, FakeFeeApi::answering));
        let setup = Setup::with_fees(&BITCOIN, api);
        let (harness, wallet) = synced(setup, ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        harness.serve(Method::MempoolInfo, ABSURD_FLOORS);
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), kwu(highest), "one server claims 5000 sat/vB");
        let custom = payment(&wallet, &BITCOIN, at(kwu(highest)));
        harness.adapter.build_tx(&custom).await.expect("a rate the market takes");
    }
}

#[tokio::test]
async fn an_absurd_market_rate_is_offered_only_up_to_a_limit() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(every_level_at(kwu(10_000_000), None)));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote).format_sat_per_vb(), "1500", "{}", params.chain);
    }
}

/// Neither chain's node is asked for a price, but either can want more than the usual minimum.
#[tokio::test]
async fn a_flat_market_still_asks_what_its_node_takes() {
    for (params, stated, floor) in
        [(BITCOIN_CASH, "0.00002", "2"), (DOGECOIN, "0.002", "200"), (DOGECOIN, "9", "5000")]
    {
        let harness = Harness::new(Setup::on(&params));
        harness.serve(Method::ServerVersion, r#"["ElectrumX 1.16.0","1.4"]"#);
        harness.serve(Method::RelayFee, stated);
        let wallet = Wallet::new(&params, ScriptKind::P2pkh, &[10_000_000_000]);
        wallet.ledger().serve(&harness);
        harness.watch(&[wallet.address()]).await.unwrap();
        harness.sync().await.unwrap();
        let request = harness.request(wallet.theirs.address(), 1_000_000_000, "1.5");
        let error = harness.adapter.build_tx(&request).await.unwrap_err();
        let minimum = format!("below the network minimum of {floor} {}.", params.fee_rate_unit);
        assert!(error.to_string().contains(&minimum), "{}: {error}", params.chain);
    }
}

#[tokio::test]
async fn a_quote_is_priced_by_building_the_transaction_it_would_produce() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let quote = quote_over(&harness, &wallet).await.unwrap();
        let tracker = harness.adapter.pending_tracker().expect("the adapter tracks pending sends");

        let custom = quote.custom.clone().expect("a utxo quote names its rate");
        for fee in [FeeSelection::NORMAL, custom] {
            let built = harness.adapter.build_tx(&payment(&wallet, &params, fee)).await.unwrap();
            assert_eq!(built.preview.fee, quote.fee);
            tracker.discard(&built).await.unwrap();
        }
        assert_eq!(quote.max_amount, None);
    }
}

#[tokio::test]
async fn a_manual_rate_is_quoted_as_given_and_refused_below_the_relay_floor() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let chosen = FeeSelection::Rate { rate: "20".to_owned() };
        let quote =
            harness.adapter.quote_fee(&payment(&wallet, &params, chosen.clone())).await.unwrap();
        assert_eq!(quote.custom, Some(chosen.clone()));
        let built = harness.adapter.build_tx(&payment(&wallet, &params, chosen)).await.unwrap();
        assert_eq!(built.preview.fee, quote.fee);

        let below = FeeSelection::Rate { rate: "0.5".to_owned() };
        let error = harness
            .adapter
            .quote_fee(&payment(&wallet, &params, below))
            .await
            .expect_err("below the relay floor");
        assert!(error.to_string().contains("network minimum"), "{error}");
    }
}

#[tokio::test]
async fn a_send_max_quote_names_what_the_build_moves() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[150_000, 90_000]).await;
        let tracker = harness.adapter.pending_tracker().expect("the adapter tracks pending sends");
        for fee in [FeeSelection::NORMAL, FeeSelection::Rate { rate: "20".to_owned() }] {
            let quote = harness
                .adapter
                .quote_fee(&drain(&params, wallet.theirs.address(), fee.clone()))
                .await
                .unwrap();
            let built = harness
                .adapter
                .build_tx(&drain(&params, wallet.theirs.address(), fee))
                .await
                .unwrap();
            assert_eq!(quote.max_amount, Some(built.preview.amount));
            assert_eq!(built.preview.amount.checked_add(quote.fee), Some(units(wallet.total())));
            tracker.discard(&built).await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_send_max_quote_refuses_when_its_fee_leaves_dust() {
    let api = Arc::new(FakeFeeApi::answering(every_level_at(kwu(250), None)));
    let (harness, wallet) =
        synced(Setup::with_fees(&BITCOIN, api), ScriptKind::P2wpkh, &[400]).await;
    let error = harness
        .adapter
        .quote_fee(&drain(&BITCOIN, wallet.theirs.address(), FeeSelection::NORMAL))
        .await
        .expect_err("what is left is dust");
    assert!(error.to_string().contains("network minimum"), "{error}");
}

#[tokio::test]
async fn a_send_max_before_this_sessions_first_pass_spends_the_stored_coins() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let (earlier, wallet) = synced(
            Setup::with_fees(&params, Arc::clone(&api)),
            ScriptKind::P2wpkh,
            &[150_000, 90_000],
        )
        .await;
        let later = Harness::over(Setup::with_fees(&params, api), Arc::clone(&earlier.cursors));
        later.chain.tip(TIP, BLOCK_UNIX_SECONDS);
        later.watch(&[wallet.address()]).await.unwrap();

        let quote = later
            .adapter
            .quote_fee(&drain(&params, wallet.theirs.address(), FeeSelection::NORMAL))
            .await
            .unwrap();
        let moved = quote.max_amount.expect("a send-max moves something");
        assert_eq!(moved.checked_add(quote.fee), Some(units(wallet.total())));
    }
}

#[tokio::test]
async fn a_rate_the_balance_cannot_cover_is_still_priced() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(every_level_at(kwu(250_000), None)));
        let (harness, wallet) =
            synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[110_000]).await;
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert!(quote.fee > Amount::ZERO);
        assert_eq!(quoted_rate(&quote), kwu(250_000));
    }
}

#[tokio::test]
async fn a_quote_preserves_dust_weight_and_fee_ceiling_refusals() {
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let request =
            TxRequestBuilder::new(7, wallet.theirs.address(), native(&params), units(1)).build();
        let error = harness.adapter.quote_fee(&request).await.expect_err("the payment is dust");
        assert!(error.to_string().contains("network minimum"), "{error}");

        let limited = UtxoParams { fee_ceiling: units(1), ..params };
        let (harness, wallet) =
            synced(Setup::on(&limited), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let error = quote_over(&harness, &wallet).await.expect_err("the fee exceeds the ceiling");
        assert!(error.to_string().contains("exceeds Jelly's limit"), "{error}");

        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[100_000; 1_600]).await;
        let request =
            TxRequestBuilder::new(7, wallet.theirs.address(), native(&params), units(155_000_000))
                .build();
        let error = harness.adapter.quote_fee(&request).await.expect_err("too many coins");
        assert!(error.to_string().contains("more than one transaction can spend"), "{error}");
    }
}

#[tokio::test]
async fn another_chains_fee_is_refused() {
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let solana = FeeSelection::Solana { priority_fee_lamports: "5000".to_owned() };
        let error = harness
            .adapter
            .build_tx(&payment(&wallet, &params, solana))
            .await
            .expect_err("not a utxo fee");
        assert_eq!(
            error.to_string(),
            format!("Choose a {} fee rate.", params.chain.display_name())
        );
    }
}

#[tokio::test]
async fn one_reading_serves_a_burst_of_quotes_and_expires_with_its_window() {
    for params in AUCTIONED {
        let api = Arc::new(FakeFeeApi::answering(recommended()));
        let ttl = Duration::from_secs(30);
        let (harness, wallet) =
            synced(Setup::with_fees(&params, Arc::clone(&api)), ScriptKind::P2wpkh, &[FUNDING_SAT])
                .await;

        quote_over(&harness, &wallet).await.unwrap();
        quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(api.calls(), 1, "a keystroke in the send form is not a round trip");

        harness.clock.advance(ttl + Duration::from_secs(1));
        quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(api.calls(), 2);
    }
}

/// Moves the clock while it answers, as a host that only fails after its timeout does.
#[derive(Debug, Default)]
struct SlowFeeApi {
    clock: OnceLock<Arc<FakeClock>>,
    calls: AtomicU64,
}

#[async_trait]
impl FeeApi for SlowFeeApi {
    async fn recommended(&self) -> Result<RecommendedFees, UtxoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.clock.get().expect("a clock to move").advance(Duration::from_secs(60));
        Ok(recommended())
    }
}

#[tokio::test]
async fn bug_a_slow_fee_read_still_serves_the_quotes_after_it() {
    for params in AUCTIONED {
        let api = Arc::new(SlowFeeApi::default());
        let setup = Setup { fees: Some(Arc::<SlowFeeApi>::clone(&api)), ..Setup::on(&params) };
        let (harness, wallet) = synced(setup, ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        api.clock.set(Arc::clone(&harness.clock)).expect("set once");

        quote_over(&harness, &wallet).await.unwrap();
        harness.clock.advance(Duration::from_secs(29));
        quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(api.calls.load(Ordering::SeqCst), 1, "{}", params.chain);
        harness.clock.advance(Duration::from_secs(1));
        quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(api.calls.load(Ordering::SeqCst), 2, "{}", params.chain);
    }
}

#[tokio::test]
async fn the_recorded_answers_produce_the_recorded_rates() {
    for params in AUCTIONED {
        let file = fee_rate_vectors(&params);
        let node = |pointer: &str| file.pointer(pointer).cloned().unwrap();
        let expected = |pointer: &str| kwu(number(&node(pointer), "kwu"));

        for pointer in ["/recommended", "/quiet"] {
            let answer = node(pointer)["answer"].clone();
            let fees: RecommendedFees = serde_json::from_value(answer).unwrap();
            let api = Arc::new(FakeFeeApi::answering(fees));
            let (served, wallet) =
                synced(Setup::with_fees(&params, api), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
            let quote = quote_over(&served, &wallet).await.unwrap();
            assert_eq!(quoted_rate(&quote), expected(pointer), "{}{pointer}", params.chain);
        }

        // One adapter for the rest, expiring the cached reading between rows.
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let answer_at = format!("{}PerKvb", params.chain.coin().as_str());
        for pointer in ["/estimate", "/estimateBelowTheFloor"] {
            harness.clock.advance(Duration::from_secs(60));
            harness.serve(Method::EstimateFee, &text(&node(pointer), &answer_at));
            let quote = quote_over(&harness, &wallet).await.unwrap();
            assert_eq!(quoted_rate(&quote), expected(pointer), "{}{pointer}", params.chain);
        }

        let buckets = node("/histogram/buckets");
        harness.clock.advance(Duration::from_secs(60));
        harness.serve(Method::EstimateFee, "-1");
        harness.serve(Method::FeeHistogram, &serde_json::to_string(&buckets).unwrap());
        let quote = quote_over(&harness, &wallet).await.unwrap();
        assert_eq!(quoted_rate(&quote), expected("/histogram"), "{}", params.chain);
    }
}

/// `u64::MAX` per thousand weight units is the highest rate that parses.
const HIGHEST_RATE: &str = "73786976294838206.46";

#[tokio::test]
async fn an_extreme_rate_is_refused_and_never_overflows() {
    assert_eq!(FeeRate::parse_sat_per_vb(HIGHEST_RATE).unwrap(), kwu(u64::MAX));
    let rates = [kwu(u64::MAX), kwu(u64::MAX / 561), kwu(u64::MAX / 200)];
    for params in AUCTIONED {
        let (harness, wallet) =
            synced(Setup::on(&params), ScriptKind::P2wpkh, &[FUNDING_SAT]).await;
        let to = wallet.theirs.address();
        for rate in rates.map(at) {
            for request in
                [payment(&wallet, &params, rate.clone()), drain(&params, to, rate.clone())]
            {
                if let Ok(quote) = harness.adapter.quote_fee(&request).await {
                    assert!(quote.fee > units(FUNDING_SAT), "{quote:?}");
                }
                harness.adapter.build_tx(&request).await.unwrap_err();
            }
        }

        let sent = harness
            .adapter
            .build_tx(&payment(&wallet, &params, FeeSelection::NORMAL))
            .await
            .unwrap();
        let signed = harness.adapter.sign_tx(&sent, &[wallet.ours.material()]).unwrap();
        let tx = decode(signed.raw.as_bytes());
        let change = tx.output[CHANGE_VOUT as usize].value.to_sat();
        Ledger::new()
            .known(&wallet.funding)
            .confirmed(&wallet.payment, MINED_AT)
            .mempool(&tx)
            .unconfirmed(&tx, CHANGE_VOUT, change)
            .serve(&harness);
        harness.sync().await.unwrap();
        let bump = harness.adapter.fee_bump().expect("both chains bump");
        bump.quote_bump(&signed.txid, &at(kwu(25_000))).await.expect("a sane rate is fine");
        for rate in rates.map(at) {
            bump.quote_bump(&signed.txid, &rate).await.unwrap_err();
            bump.build_bump(&signed.txid, &rate).await.unwrap_err();
        }
    }
}
