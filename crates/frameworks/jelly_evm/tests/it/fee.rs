use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, FeeLevel, FeeSelection, SendAmount, TokenId,
    WalletEvent,
};
use jelly_evm::Method;

use crate::common::{
    self, ARBITRUM, AVALANCHE, Answer, BASE, ETH, ETHEREUM, GWEI, Harness, L1_FEE_WEI, OWNER, PEER,
    SHEET_ENTRIES, Setup, custom_fee, detail, evm_fee, quantity, request, sheet, sheet_index, usdt,
    word,
};

fn preflight(harness: &Harness, nonce: u64, native_wei: u128, key: &str) {
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(u128::from(nonce))));
    harness.node.always(Method::GetBalance, Answer::ok(&quantity(native_wei)));
    harness.node.always(Method::FeeHistory, Answer::ok(&common::fixture("fee_history.json", key)));
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    harness.node.always(Method::Call, Answer::ok(&word(L1_FEE_WEI)));
}

/// The recorded history's three columns have medians of 1, 2 and 3 gwei over a
/// predicted 12 gwei base fee.
const SLOW_TIP_WEI: u128 = 940_000_000;
const NORMAL_TIP_WEI: u128 = 1_940_000_000;
const FAST_TIP_WEI: u128 = 2_940_000_000;

#[tokio::test]
async fn a_normal_quote_pays_the_normal_level() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 7, 5 * ETH, "result");

    let quote = harness.adapter.quote_fee(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
    assert_eq!(
        custom_fee(&quote),
        (21_000, 24 * GWEI + NORMAL_TIP_WEI, NORMAL_TIP_WEI),
        "a transfer that runs no code uses exactly its intrinsic gas, so it is not padded"
    );
    assert_eq!(quote.fee.base_units(), 21_000 * (12 * GWEI + NORMAL_TIP_WEI));
    assert_eq!(quote.max_amount, None);
}

#[tokio::test]
async fn a_quote_prices_every_level_so_each_can_be_shown_with_its_cost() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 7, 5 * ETH, "result");

    let quote = harness.adapter.quote_fee(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
    let levels: Vec<(FeeLevel, u128)> =
        quote.levels.iter().map(|row| (row.level, row.fee.base_units())).collect();
    assert_eq!(
        levels,
        vec![
            (FeeLevel::Slow, 21_000 * (12 * GWEI + SLOW_TIP_WEI)),
            (FeeLevel::Normal, 21_000 * (12 * GWEI + NORMAL_TIP_WEI)),
            (FeeLevel::Fast, 21_000 * (12 * GWEI + FAST_TIP_WEI)),
        ]
    );
    assert_eq!(harness.node.calls_to(Method::FeeHistory).len(), 1, "one read prices them all");
    let asked = harness.node.calls_to(Method::FeeHistory);
    assert!(asked[0].params.ends_with(r#""latest",[10,20,30]]"#), "{asked:?}");
}

#[tokio::test]
async fn a_level_quote_pays_that_levels_pair_and_a_level_build_matches_it() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 7, 5 * ETH, "result");

    for (level, cap, tip) in [
        (FeeLevel::Slow, 24 * GWEI + SLOW_TIP_WEI, SLOW_TIP_WEI),
        (FeeLevel::Fast, 24 * GWEI + FAST_TIP_WEI, FAST_TIP_WEI),
    ] {
        let mut request = request(PEER, ETHEREUM.native(), ETH);
        request.fee = FeeSelection::Level { level };
        let quote = harness.adapter.quote_fee(&request).await.unwrap();
        assert_eq!(custom_fee(&quote), (21_000, cap, tip), "{level}");
        assert_eq!(
            quote.levels.iter().find(|row| row.level == level).map(|row| row.fee),
            Some(quote.fee),
            "{level}"
        );
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        assert_eq!(unsigned.preview.fee, quote.fee, "{level}");
        harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    }
}

/// The recorded blocks tipped far above the node's oracle, so every level is held at its
/// 150 wei.
#[tokio::test]
async fn a_c_chain_quote_tips_what_its_own_oracle_would_over_its_base_fee() {
    let harness = Harness::new(Setup::on(AVALANCHE));
    harness.watch(&[common::watched(7, AVALANCHE.chain, OWNER)]).await.unwrap();
    preflight(&harness, 0, 5 * ETH, "avalanche");

    let quote = harness.adapter.quote_fee(&request(PEER, AVALANCHE.native(), ETH)).await.unwrap();
    let base_fee = 2_503_533_220;
    let tip = 150;
    assert_eq!(custom_fee(&quote), (21_000, 2 * base_fee + tip, tip));
    assert_eq!(quote.fee.base_units(), 21_000 * (base_fee + tip));
    assert!(quote.levels.iter().all(|row| row.fee == quote.fee), "{:?}", quote.levels);
}

#[tokio::test]
async fn a_quote_costs_one_batch_and_one_estimate() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 7, 5 * ETH, "result");
    harness.adapter.quote_fee(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();

    assert_eq!(harness.node.calls_to(Method::GetTransactionCount).len(), 2, "pending, mined");
    assert_eq!(harness.node.calls_to(Method::GetBalance).len(), 1);
    assert_eq!(harness.node.calls_to(Method::FeeHistory).len(), 1);
    assert_eq!(harness.node.calls_to(Method::EstimateGas).len(), 1);
    assert_eq!(harness.node.calls().len(), 5);
    assert_eq!(harness.node.batch_count(), 1);
}

#[tokio::test]
async fn a_node_that_omits_the_trailing_prediction_is_priced_at_its_newest_base_fee() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, 5 * ETH, "no_prediction");
    let quote = harness.adapter.quote_fee(&request(PEER, ETHEREUM.native(), ETH)).await.unwrap();
    let floor = ETHEREUM.min_priority_fee_wei;
    assert_eq!(quote.fee.base_units(), 21_000 * (10 * GWEI + floor));
}

#[tokio::test]
async fn a_send_max_quote_leaves_the_worst_case_behind() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), 0);
    request.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    let (limit, cap, _) = custom_fee(&quote);
    let worst = u128::from(limit) * cap;
    assert_eq!(quote.max_amount.map(Amount::base_units), Some(ETH - worst));
}

#[tokio::test]
async fn a_native_send_max_estimates_gas_with_its_value_attached() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), 0);
    request.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert!(quote.max_amount.is_some_and(|amount| amount.base_units() > 0));

    let estimates = harness.node.calls_to(Method::EstimateGas);
    let estimate = &estimates[0];
    assert!(
        estimate.params.contains("\"value\""),
        "the transaction carries almost the whole balance, so the gas it needs has to be \
         estimated with coin attached, but the estimate asked about {}",
        estimate.params
    );
}

#[tokio::test]
async fn a_token_send_max_quote_names_the_whole_token_balance() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, ETH, "result");
    harness.node.on(Method::Call, Answer::ok(&word(10_000_000)));

    let mut request = request(PEER, usdt(), 0);
    request.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.max_amount.map(Amount::base_units), Some(10_000_000));
}

#[tokio::test]
async fn a_custom_pair_is_quoted_at_what_it_is_expected_to_pay() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 3, 5 * ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(None, Some(99 * GWEI), Some(3 * GWEI));
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(custom_fee(&quote), (21_000, 99 * GWEI, 3 * GWEI));
    assert_eq!(
        quote.fee.base_units(),
        21_000 * 15 * GWEI,
        "the next base fee plus the tip, well under the cap"
    );
}

#[tokio::test]
async fn a_pinned_pair_is_quoted_at_its_worst_case_when_the_node_will_not_serve_fee_history() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 3, 5 * ETH, "result");
    harness.node.always(Method::FeeHistory, Answer::refused("the method does not exist"));

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(None, Some(99 * GWEI), Some(3 * GWEI));
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(custom_fee(&quote), (21_000, 99 * GWEI, 3 * GWEI));
    assert_eq!(quote.fee.base_units(), 21_000 * 99 * GWEI, "no base fee to price against");
    assert!(quote.levels.is_empty(), "without a market there are no levels to price");

    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.fee, quote.fee);

    request.fee = evm_fee(None, None, Some(3 * GWEI));
    harness.adapter.quote_fee(&request).await.expect_err("an automatic half needs the fee history");
}

#[tokio::test]
async fn half_a_fee_set_by_hand_takes_the_other_half_from_the_market() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, 5 * ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(None, Some(99 * GWEI), None);
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(custom_fee(&quote), (21_000, 99 * GWEI, NORMAL_TIP_WEI));
}

#[tokio::test]
async fn a_gas_limit_set_by_hand_is_used_and_named() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, 5 * ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(Some(30_000), None, None);
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(custom_fee(&quote).0, 30_000);
    let unsigned = harness.adapter.build_tx(&request).await.unwrap();
    assert_eq!(detail(&unsigned.preview.details, "Gas limit source"), "Set by hand");
    assert_eq!(unsigned.preview.warnings, []);
}

#[tokio::test]
async fn a_gas_limit_above_the_eip_7825_cap_is_refused() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, u128::MAX, "result");

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(Some(16_777_217), None, None);
    let error = harness.adapter.quote_fee(&request).await.expect_err("above the cap");
    assert!(
        matches!(error, ChainError::InvalidInput { detail: ref text, .. } if text.contains("16777216"))
    );
}

#[tokio::test]
async fn an_estimate_that_reverts_refuses_the_send_with_copy_the_user_can_act_on() {
    for revert in ["execution reverted: blacklisted", "gas required exceeds allowance (30000000)"] {
        let harness = Harness::ethereum();
        harness.watch_owner().await.unwrap();
        preflight(&harness, 0, 5 * ETH, "result");
        harness.node.on(Method::Call, Answer::ok(&word(10_000_000)));
        harness
            .node
            .always(Method::EstimateGas, Answer::Error { code: 3, message: revert.to_owned() });

        let ask = request(PEER, usdt(), 2_500_000);
        for refused in [
            harness.adapter.quote_fee(&ask).await.expect_err("a reverting quote"),
            harness.adapter.build_tx(&ask).await.expect_err("a reverting build"),
        ] {
            let ChainError::InvalidInput { detail: text, .. } = refused else {
                panic!("a revert is refused as copy: {refused:?}")
            };
            assert_eq!(
                text,
                "The network expects this transaction to fail, so Jelly will not send it. Check \
                 the recipient, the amount, and any custom data."
            );
        }
        assert_eq!(harness.adapter.in_flight(), 0, "a refused build holds no nonce slot");
    }
}

#[tokio::test]
async fn an_estimate_the_node_cannot_answer_fails_the_quote_as_the_node_failed() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, 5 * ETH, "result");
    harness.node.always(Method::EstimateGas, Answer::Unreachable);

    let error = harness
        .adapter
        .quote_fee(&request(PEER, ETHEREUM.native(), ETH))
        .await
        .expect_err("no estimate, no send");
    assert!(
        matches!(error, ChainError::EndpointsDown { .. }),
        "the failure keeps its own code: {error:?}"
    );

    harness
        .node
        .always(Method::EstimateGas, Answer::Error { code: -32603, message: "busy".into() });
    let error = harness
        .adapter
        .quote_fee(&request(PEER, ETHEREUM.native(), ETH))
        .await
        .expect_err("no estimate, no send");
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
}

#[tokio::test]
async fn a_token_quote_pads_the_estimate_and_reads_the_token_balance() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    harness.node.on(Method::GetTransactionCount, Answer::ok(&quantity(0)));
    harness.node.on(Method::GetBalance, Answer::ok(&quantity(ETH)));
    harness.node.on(Method::Call, Answer::ok(&word(10_000_000)));
    harness.node.on(Method::FeeHistory, Answer::ok(&common::fixture("fee_history.json", "result")));
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(65_000)));

    let quote = harness.adapter.quote_fee(&request(PEER, usdt(), 2_500_000)).await.unwrap();
    assert_eq!(custom_fee(&quote).0, 162_920, "the estimate and a new storage slot");
    assert_eq!(harness.node.calls_to(Method::Call).len(), 1, "one balanceOf");
    assert_eq!(harness.node.batch_count(), 1, "inside the batch");
}

#[tokio::test]
async fn a_tip_above_the_cap_is_refused() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, 5 * ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(None, Some(GWEI), Some(30 * GWEI));
    let error = harness.adapter.quote_fee(&request).await.expect_err("a tip above the cap");
    assert!(matches!(error, ChainError::InvalidInput { .. }), "{error:?}");
}

#[tokio::test]
async fn a_fee_selection_from_another_chain_is_refused_rather_than_ignored() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = FeeSelection::Rate { rate: String::from("5") };
    let error = harness.adapter.quote_fee(&request).await.expect_err("another chain's controls");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
    assert!(harness.node.calls().is_empty(), "nothing was read");
}

#[tokio::test]
async fn an_aggregate_entry_that_failed_reads_as_unknown_rather_than_zero() {
    let harness = Harness::new(Setup::default().one_window());
    harness.watch_owner().await.unwrap();
    let mut balances = sheet(5 * ETH);
    balances[sheet_index(ETHEREUM, TokenId::UsdtErc20)] = None;
    balances[sheet_index(ETHEREUM, TokenId::UsdcErc20)] = Some(7);
    harness.node.quiet(&balances);

    harness.sync().await.unwrap();
    let balances = harness
        .drain()
        .into_iter()
        .filter(|event| matches!(*event, WalletEvent::BalanceChanged(_)))
        .count();
    assert_eq!(balances, SHEET_ENTRIES - 1, "the failed entry is absent, not reported as zero");
}

#[tokio::test]
async fn an_op_stack_quote_adds_the_oracles_l1_data_fee_to_the_gas() {
    let harness = Harness::new(Setup::on(BASE));
    harness.watch(&[common::watched(7, BASE.chain, OWNER)]).await.unwrap();
    preflight(&harness, 7, 5 * ETH, "result");

    let quote = harness.adapter.quote_fee(&request(PEER, BASE.native(), ETH)).await.unwrap();
    assert_eq!(quote.fee.base_units(), 21_000 * (12 * GWEI + NORMAL_TIP_WEI) + L1_FEE_WEI);
    assert!(
        quote.levels.iter().all(|row| row.fee.base_units() > L1_FEE_WEI),
        "every level carries the data fee: {:?}",
        quote.levels
    );

    let asked = harness.node.calls_to(Method::Call);
    let [oracle, operator @ ..] = asked.as_slice() else { panic!("no oracle read: {asked:?}") };
    let params = oracle.params.to_ascii_lowercase();
    assert!(params.contains(r#""to":"0x420000000000000000000000000000000000000f""#), "{params}");
    assert!(
        params.contains(&format!("0xf1c7a58b{:064x}", 52)),
        "the oracle prices the 52 unsigned bytes of the payment: {params}"
    );
    let gas_limit = format!("{}{:064x}", common::operator_fee_selector(), 21_000);
    assert_eq!(operator.len(), 2, "the gas it uses and the gas limit: {operator:?}");
    assert!(operator.iter().all(|read| read.params.contains(&gas_limit)), "{operator:?}");
}

#[tokio::test]
async fn bug_an_op_stack_operator_fee_is_quoted_and_left_behind_by_a_send_max() {
    const OPERATOR_WEI_PER_GAS: u128 = 250_000;
    let harness = Harness::new(Setup::on(BASE));
    harness.watch(&[common::watched(7, BASE.chain, OWNER)]).await.unwrap();
    preflight(&harness, 0, ETH, "result");
    harness.node.charge_operator_fee(OPERATOR_WEI_PER_GAS);

    let mut request = request(PEER, BASE.native(), 0);
    request.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    let gas_wei = 21_000 * (12 * GWEI + NORMAL_TIP_WEI);
    let operator_wei = 21_000 * OPERATOR_WEI_PER_GAS;
    assert_eq!(quote.fee.base_units(), gas_wei + L1_FEE_WEI + operator_wei);
    let (limit, cap, _) = custom_fee(&quote);
    let reserved = u128::from(limit) * cap + 2 * L1_FEE_WEI + operator_wei;
    assert_eq!(quote.max_amount.map(Amount::base_units), Some(ETH - reserved));
}

#[tokio::test]
async fn bug_an_op_stack_token_send_is_quoted_the_operator_fee_of_the_gas_it_uses() {
    const OPERATOR_WEI_PER_GAS: u128 = 250_000;
    let harness = Harness::new(Setup::on(BASE));
    harness.watch(&[common::watched(7, BASE.chain, OWNER)]).await.unwrap();
    preflight(&harness, 0, ETH, "result");
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(46_109)));
    harness.node.charge_operator_fee(OPERATOR_WEI_PER_GAS);

    let mut ask = request(PEER, AssetId::Token(TokenId::UsdcBase.into()), 1);
    let quote = harness.adapter.quote_fee(&ask).await.unwrap();
    let (limit, cap, tip) = custom_fee(&quote);
    assert_eq!(limit, 46_109 + 20_000);
    let used_wei = 46_109 * (12 * GWEI + NORMAL_TIP_WEI + OPERATOR_WEI_PER_GAS) + L1_FEE_WEI;
    assert_eq!(quote.fee.base_units(), used_wei);
    let normal = quote.levels.iter().find(|row| row.level == FeeLevel::Normal);
    assert_eq!(normal.map(|row| row.fee), Some(quote.fee));

    let limit_wei = u128::from(limit) * (cap + OPERATOR_WEI_PER_GAS);
    let reserved_wei = limit_wei + 2 * L1_FEE_WEI;
    let unsigned = harness.adapter.build_tx(&ask).await.unwrap();
    let details = &unsigned.preview.details;
    assert_eq!(unsigned.preview.fee, quote.fee);
    for (label, wei) in [
        ("Operator fee", 46_109 * OPERATOR_WEI_PER_GAS),
        ("Estimated fee", used_wei),
        ("Max total fee", reserved_wei),
    ] {
        let shown = detail(details, label);
        assert!(shown.ends_with(&format!("({wei} wei)")), "{label}: {shown}");
    }
    harness.adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();

    harness.node.always(Method::FeeHistory, Answer::refused("the method does not exist"));
    ask.fee = evm_fee(None, Some(cap), Some(tip));
    let quote = harness.adapter.quote_fee(&ask).await.unwrap();
    assert_eq!(quote.fee.base_units(), limit_wei + L1_FEE_WEI, "priced at the whole limit");
}

#[tokio::test]
async fn an_op_stack_send_max_leaves_the_l1_data_fee_behind_with_the_gas() {
    let harness = Harness::new(Setup::on(BASE));
    harness.watch(&[common::watched(7, BASE.chain, OWNER)]).await.unwrap();
    preflight(&harness, 0, ETH, "result");

    let mut request = request(PEER, BASE.native(), 0);
    request.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    let (limit, cap, _) = custom_fee(&quote);
    let reserved = u128::from(limit) * cap + 2 * L1_FEE_WEI;
    assert_eq!(
        quote.max_amount.map(Amount::base_units),
        Some(ETH - reserved),
        "twice the oracle's bound, since L1 prices can rise before the send lands"
    );
}

#[tokio::test]
async fn a_network_that_prices_its_data_in_gas_never_asks_the_oracle() {
    for network in [ETHEREUM, ARBITRUM, AVALANCHE] {
        let harness = Harness::new(Setup::on(network));
        harness.watch(&[common::watched(7, network.chain, OWNER)]).await.unwrap();
        preflight(&harness, 0, 5 * ETH, "result");
        harness.adapter.quote_fee(&request(PEER, network.native(), ETH)).await.unwrap();
        assert!(harness.node.calls_to(Method::Call).is_empty(), "{:?}", network.chain);
    }
}

#[tokio::test]
async fn an_arbitrum_payment_pays_the_gas_its_estimate_says_its_l1_data_costs() {
    let harness = Harness::new(Setup::on(ARBITRUM));
    harness.watch(&[common::watched(7, ARBITRUM.chain, OWNER)]).await.unwrap();
    preflight(&harness, 0, 5 * ETH, "result");
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(300_000)));

    let quote = harness.adapter.quote_fee(&request(PEER, ARBITRUM.native(), ETH)).await.unwrap();
    assert_eq!(custom_fee(&quote).0, 360_000);
}

/// `ArbOS` 50 lets a transaction use 32,000,000 gas, and refunds a limit above that.
#[tokio::test]
async fn bug_a_gas_limit_arbitrum_takes_is_not_refused_under_ethereums_cap() {
    let harness = Harness::new(Setup::on(ARBITRUM));
    harness.watch(&[common::watched(7, ARBITRUM.chain, OWNER)]).await.unwrap();
    preflight(&harness, 0, 5 * ETH, "result");

    let mut request = request(PEER, ARBITRUM.native(), ETH);
    request.fee = evm_fee(Some(20_000_000), None, None);
    let quote = harness.adapter.quote_fee(&request).await;
    assert!(
        quote.is_ok(),
        "Arbitrum runs a transaction with this limit, so it is not above the network's maximum: \
         {quote:?}"
    );
}

/// A payment to an address nobody has used needs 204,600 gas from Glamsterdam on.
#[tokio::test]
async fn a_gas_limit_set_by_hand_below_the_estimate_is_called_out() {
    let short = "The network expects this to need 204600 gas. With a limit of 21000, it is likely to fail and still cost its fee.";
    let fails = "The network expects this transaction to fail. It would still cost its fee.";
    let revert = Answer::Error { code: 3, message: "execution reverted".to_owned() };
    for network in [ETHEREUM, BASE] {
        for (estimate, warned) in [
            (Answer::ok(&quantity(204_600)), Some(short)),
            (Answer::ok(&quantity(21_000)), None),
            (revert.clone(), Some(fails)),
            (Answer::Unreachable, None),
            (Answer::refused("the method does not exist"), None),
        ] {
            let harness = Harness::new(Setup::on(network));
            harness.watch(&[common::watched(7, network.chain, OWNER)]).await.unwrap();
            preflight(&harness, 0, 5 * ETH, "result");
            harness.node.always(Method::EstimateGas, estimate.clone());
            let mut ask = request(PEER, network.native(), ETH);
            ask.fee = evm_fee(Some(21_000), None, None);
            let unsigned = harness.adapter.build_tx(&ask).await.expect("the limit is the user's");
            assert_eq!(detail(&unsigned.preview.details, "Gas limit"), "21000");
            let said: Vec<&str> =
                unsigned.preview.warnings.iter().map(|warning| warning.message.as_str()).collect();
            let expected: Vec<&str> = warned.into_iter().collect();
            assert_eq!(said, expected, "{:?}: {estimate:?}", network.chain);
        }
    }
}

/// Ethereum's builders skip less than 0.1 gwei.
#[tokio::test]
async fn a_price_that_leaves_block_producers_next_to_nothing_is_called_out() {
    for (cap, tip, is_warned) in [
        (13 * GWEI, 0, true),
        (12 * GWEI, 2 * GWEI, true),
        (12 * GWEI + GWEI / 10, 2 * GWEI, false),
        (13 * GWEI, GWEI / 10, false),
    ] {
        let harness = Harness::ethereum();
        harness.watch_owner().await.unwrap();
        preflight(&harness, 0, 5 * ETH, "result");
        let mut ask = request(PEER, ETHEREUM.native(), ETH);
        ask.fee = evm_fee(None, Some(cap), Some(tip));
        let unsigned = harness.adapter.build_tx(&ask).await.unwrap();
        let warnings = &unsigned.preview.warnings;
        let has_said =
            warnings.iter().any(|warning| warning.message.contains("The network asks for"));
        assert_eq!(has_said, is_warned, "{cap} {tip}: {warnings:?}");
    }
}

/// A contract's `receive` code, or a new account after EIP-2780.
#[tokio::test]
async fn a_send_max_whose_recipient_costs_more_gas_leaves_the_padded_limit_behind() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 0, ETH, "result");
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(204_600)));

    let mut request = request(PEER, ETHEREUM.native(), 0);
    request.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&request).await.unwrap();
    let (limit, cap, _) = custom_fee(&quote);
    assert_eq!(limit, 245_520, "the estimate and a fifth again");
    let left = ETH - u128::from(limit) * cap;
    assert_eq!(quote.max_amount.map(Amount::base_units), Some(left));

    let built = harness.adapter.build_tx(&request).await.expect("the balance covers it exactly");
    assert_eq!(built.preview.amount.base_units(), left);
}

/// A node given a price caps the gas by what the balance can pay, and its refusal then reads as a
/// revert.
#[tokio::test]
async fn an_estimate_names_no_price_even_when_the_fee_is_set_by_hand() {
    let harness = Harness::ethereum();
    harness.watch_owner().await.unwrap();
    preflight(&harness, 3, 5 * ETH, "result");

    let mut request = request(PEER, ETHEREUM.native(), ETH);
    request.fee = evm_fee(None, Some(99 * GWEI), Some(3 * GWEI));
    harness.adapter.quote_fee(&request).await.unwrap();
    let estimates = harness.node.calls_to(Method::EstimateGas);
    let [estimate] = estimates.as_slice() else { panic!("one estimate: {estimates:?}") };
    for price in ["gasPrice", "maxFeePerGas", "maxPriorityFeePerGas"] {
        assert!(!estimate.params.contains(price), "{price}: {}", estimate.params);
    }
}

/// EIP-2780 prices a call from 15,000 gas, and code can still run in it.
#[tokio::test]
async fn bug_a_cheap_call_is_padded_and_a_plain_payment_is_not() {
    for (estimate, data, limit) in
        [(18_500, Some("0xdeadbeef"), 22_200), (15_000, None, 18_000), (21_000, None, 21_000)]
    {
        let harness = Harness::ethereum();
        harness.watch_owner().await.unwrap();
        preflight(&harness, 0, 5 * ETH, "result");
        harness.node.always(Method::EstimateGas, Answer::ok(&quantity(estimate)));
        let mut ask = request(PEER, ETHEREUM.native(), ETH);
        ask.data = data.map(str::to_owned);
        let quote = harness.adapter.quote_fee(&ask).await.unwrap();
        assert_eq!(custom_fee(&quote).0, limit, "estimated at {estimate}");
    }
}

/// The recipient can empty its balance after the estimate, and the transfer then writes a new slot.
#[tokio::test]
async fn bug_a_token_transfer_has_the_gas_to_fill_an_empty_balance() {
    for (network, token) in [
        (ETHEREUM, TokenId::UsdtErc20),
        (BASE, TokenId::UsdcBase),
        (ARBITRUM, TokenId::UsdtArbitrum),
        (AVALANCHE, TokenId::UsdtAvalanche),
    ] {
        for estimate in [41_000, 46_109, 65_000, 300_000] {
            let harness = Harness::new(Setup::on(network));
            harness.watch(&[common::watched(7, network.chain, OWNER)]).await.unwrap();
            preflight(&harness, 0, 5 * ETH, "result");
            harness.node.always(Method::EstimateGas, Answer::ok(&quantity(estimate)));
            let ask = request(PEER, AssetId::Token(token.into()), 1);
            let quote = harness.adapter.quote_fee(&ask).await.unwrap();
            let limit = u128::from(custom_fee(&quote).0);
            let new_slot = if network.chain == ETHEREUM.chain { 97_920 } else { 20_000 };
            let padded = estimate + new_slot.max(estimate / 5);
            assert_eq!(limit, padded, "{:?} at {estimate}", network.chain);
        }
    }
}
