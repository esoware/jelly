use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, SendAmount, TokenId, TxRequest,
    TxWarningKind,
};
use jelly_solana::{Method, SolanaConfig, test_util::TokenState};
use serde_json::json;

use crate::common::{
    self, ACCOUNTS_PER_OWNER, Answer, Harness, OWNER, PEER, detail, missing_account, native,
    request, send_max, sent, signed, statuses, stock_usdc, system_account, token_account_address,
    token_program_account, usdc, wallet_account, warns, watched,
};

mod native_transfers {
    use super::*;

    #[tokio::test]
    async fn a_transfer_previews_the_bytes_it_signs() {
        let harness = Harness::priced().await;
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000_000)).await.unwrap();

        assert_eq!(unsigned.chain(), ChainId::Solana);
        assert_eq!(unsigned.preview.from, [OWNER]);
        assert_eq!(unsigned.preview.to, PEER);
        assert_eq!(unsigned.preview.asset, native());
        assert_eq!(unsigned.preview.amount, Amount::from_base_units(1_000_000));
        assert_eq!(
            detail(&unsigned.preview.details, "Valid until block height"),
            Some(common::EXPIRY_HEIGHT.to_string())
        );

        let transaction = signed(&harness, &request(PEER, native(), 1_000_000)).await;
        assert_eq!(transaction.message.static_account_keys()[0].to_string(), OWNER);
        assert_eq!(transaction.signatures.len(), 1);
    }

    #[tokio::test]
    async fn the_preview_names_every_instruction_the_message_carries() {
        let harness = Harness::priced().await;
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000_000)).await.unwrap();
        let rows: Vec<String> = unsigned
            .preview
            .details
            .iter()
            .filter(|row| row.label.starts_with("Instruction "))
            .map(|row| row.value.clone())
            .collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("set compute unit limit")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("set compute unit price")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("transfer 0.001 SOL")), "{rows:?}");
    }

    #[tokio::test]
    async fn every_build_reads_a_blockhash_of_its_own() {
        let harness = Harness::priced().await;
        harness.adapter.quote_fee(&request(PEER, native(), 1_000)).await.unwrap();
        let before = harness.node.count(Method::GetLatestBlockhash);
        harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
        assert_eq!(harness.node.count(Method::GetLatestBlockhash), before + 1);
    }

    #[tokio::test]
    async fn every_build_costs_three_round_trips() {
        let harness = Harness::priced().await;
        for _ in 0..2 {
            harness.node.forget_calls();
            harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
            assert_eq!(
                harness.node.documents(),
                vec![4, 2, 1],
                "the build reads, the optional reads, and one simulation"
            );
        }
    }

    #[tokio::test]
    async fn send_max_leaves_the_fee_behind_and_says_it_empties_the_account() {
        let harness = Harness::priced().await;
        let unsigned = harness.adapter.build_tx(&send_max(PEER, native())).await.unwrap();
        let fee = unsigned.preview.fee.base_units();
        assert_eq!(
            unsigned.preview.amount,
            Amount::from_base_units(u128::from(common::BALANCE_LAMPORTS) - fee)
        );
        assert!(warns(&unsigned.preview.warnings, TxWarningKind::RentExemption));
        assert_eq!(
            detail(&unsigned.preview.details, "Total SOL debited"),
            detail(&unsigned.preview.details, "SOL balance"),
            "a send-max spends the whole balance"
        );
    }

    #[tokio::test]
    async fn bug_a_send_max_to_a_new_account_is_simulated_at_an_amount_the_network_takes() {
        for has_pending_send in [false, true] {
            let harness = Harness::priced().await;
            if has_pending_send {
                stock_usdc(&harness.node, 50_000_000, false);
                sent(&harness, &request(PEER, usdc(), 1_000_000)).await;
                harness.node.forget_calls();
            }
            harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&missing_account()));
            harness.adapter.build_tx(&send_max(PEER, native())).await.unwrap();

            let simulated = harness.node.first_params(Method::SimulateTransaction).remove(0);
            let simulated = BASE64.decode(simulated).unwrap();
            let simulated = wincode::deserialize_exact(&simulated).unwrap();
            let (_, transfer) = common::instructions(&simulated).pop().unwrap();
            let everything = common::BALANCE_LAMPORTS - common::BASE_FEE_LAMPORTS;
            assert_eq!(
                transfer,
                format!("02000000{}", hex::encode(everything.to_le_bytes())),
                "either account left between zero and the rent minimum fails the simulation"
            );
        }
    }

    #[tokio::test]
    async fn bug_a_send_max_leaves_what_a_pending_send_will_spend() {
        const PAID: u64 = 3_000_000_000;
        let harness = Harness::priced().await;
        sent(&harness, &request(PEER, native(), PAID)).await;

        let quote = harness.adapter.quote_fee(&send_max(PEER, native())).await.unwrap();
        let max = quote.max_amount.expect("a send-max names its amount").base_units();
        let left = u128::from(common::BALANCE_LAMPORTS - PAID) - 2 * quote.fee.base_units();
        assert_eq!(max, left, "what the payment still in flight leaves after both fees");
    }

    #[tokio::test]
    async fn what_a_pending_send_takes_is_not_there_to_send_until_its_window_closes() {
        const PAID: u64 = 3_000_000_000;
        const DAYS_LATER: u64 = common::EXPIRY_HEIGHT + 1_000_000;
        let harness = Harness::priced().await;
        let payment = request(PEER, native(), PAID);
        sent(&harness, &payment).await;
        let error = harness.adapter.build_tx(&payment).await.expect_err("two do not fit");
        let ChainError::InsufficientFunds { available, .. } = error else { panic!("{error}") };
        assert!(available < Amount::from(common::BALANCE_LAMPORTS - PAID), "{available}");

        harness.node.always(Method::GetSignatureStatuses, Answer::ok(&statuses(&[None])));
        harness.node.set_block_height(DAYS_LATER);
        harness.node.archive_answers(Answer::Unreachable);
        harness.node.always(
            Method::GetLatestBlockhash,
            Answer::ok(&common::contextual(&json!({
                "blockhash": common::BLOCKHASH,
                "lastValidBlockHeight": DAYS_LATER + 150,
            }))),
        );
        harness.sync().await.unwrap();
        assert_eq!(harness.adapter.in_flight(), 1, "no node can say whether it landed");
        harness.adapter.build_tx(&payment).await.expect("the first can no longer land");
    }

    /// A phishing site takes such an account by having its owner sign `SystemInstruction::Assign`.
    #[tokio::test]
    async fn bug_a_send_from_an_account_another_program_owns_is_refused_before_it_is_signed() {
        let harness = Harness::priced().await;
        let mut taken = system_account();
        taken["value"]["owner"] = json!(common::DERIVED);
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::ok(&taken));
        let refused = json!({ "err": "InvalidAccountForFee", "unitsConsumed": 0, "logs": [] });
        harness.node.always(Method::SimulateTransaction, Answer::ok(&common::contextual(&refused)));

        let built = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await;
        assert!(
            built.is_err(),
            "the network takes no transaction this account pays for, so none is built: {built:?}"
        );
    }

    #[tokio::test]
    async fn bug_a_taken_over_account_is_refused_after_another_send_was_measured() {
        let harness = Harness::priced().await;
        let payment = request(PEER, native(), 2_000_000);
        harness.adapter.build_tx(&payment).await.unwrap();
        let refused = json!({ "err": "InvalidAccountForFee", "unitsConsumed": 0, "logs": [] });
        harness.node.always(Method::SimulateTransaction, Answer::ok(&common::contextual(&refused)));

        let mut taken = system_account();
        taken["value"]["owner"] = json!(common::DERIVED);
        let mut holding_data = system_account();
        holding_data["value"]["data"] = json!([BASE64.encode([1; 80]), "base64"]);
        for account in [taken, holding_data] {
            harness.node.at(Method::GetAccountInfo, OWNER, Answer::ok(&account));
            for outcome in [
                harness.adapter.build_tx(&payment).await.map(|_| ()),
                harness.adapter.quote_fee(&payment).await.map(|_| ()),
            ] {
                let Err(ChainError::InvalidInput { detail, .. }) = outcome else {
                    panic!("{outcome:?}")
                };
                assert!(detail.contains("belongs to a program"), "{detail}");
            }
        }
    }

    #[tokio::test]
    async fn an_empty_wallet_holds_nothing_to_send() {
        let harness = Harness::priced().await;
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::ok(&missing_account()));
        let error = harness.adapter.build_tx(&request(PEER, native(), 1)).await.unwrap_err();
        let ChainError::InsufficientFunds { available, .. } = error else { panic!("{error}") };
        assert_eq!(available, Amount::ZERO);
    }

    #[tokio::test]
    async fn bug_a_send_the_balance_already_shows_is_not_taken_from_it_again() {
        const PAID: u64 = 3_000_000_000;
        const LEFT: u64 = common::BALANCE_LAMPORTS - PAID - 10_000;
        let harness = Harness::priced().await;
        sent(&harness, &request(PEER, native(), PAID)).await;
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::ok(&wallet_account(LEFT)));
        let next = request(PEER, native(), LEFT / 2);
        let landed_at = |slot, level| Answer::ok(&statuses(&[Some((slot, level, false))]));

        for (slot, level) in [(common::SLOT + 1, "confirmed"), (common::SLOT, "processed")] {
            harness.node.always(Method::GetSignatureStatuses, landed_at(slot, level));
            let built = harness.adapter.build_tx(&next).await;
            assert!(
                matches!(built, Err(ChainError::InsufficientFunds { .. })),
                "{level} in slot {slot}, which the balance may not show: {built:?}"
            );
        }

        harness.node.always(Method::GetSignatureStatuses, landed_at(common::SLOT, "confirmed"));
        harness.adapter.build_tx(&next).await.expect("half of what is left");
    }

    #[tokio::test]
    async fn more_than_the_balance_is_refused_in_the_asset_it_falls_short_in() {
        let harness = Harness::priced().await;
        let error = harness
            .adapter
            .build_tx(&request(PEER, native(), common::BALANCE_LAMPORTS + 1))
            .await
            .expect_err("more than the balance");
        let ChainError::InsufficientFunds { asset, available, .. } = error else {
            panic!("{error}");
        };
        assert_eq!(asset, native());
        assert_eq!(available, Amount::from(common::BALANCE_LAMPORTS));
    }

    #[tokio::test]
    async fn an_amount_of_zero_or_beyond_sixty_four_bits_is_refused() {
        let harness = Harness::priced().await;
        let mut oversized = request(PEER, native(), 1);
        oversized.amount =
            SendAmount::Exact { value: Amount::from_base_units(u128::from(u64::MAX) + 1) };
        let error = harness.adapter.build_tx(&oversized).await.expect_err("too large");
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{error}");

        let zero = request(PEER, native(), 0);
        let error = harness.adapter.build_tx(&zero).await.expect_err("zero");
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{error}");
    }

    #[tokio::test]
    async fn a_sender_outside_the_watch_set_never_reaches_the_network() {
        let harness = Harness::priced().await;
        harness.node.forget_calls();
        let mut request = request(PEER, native(), 1_000);
        request.from_address_ids = vec![99];
        let error = harness.adapter.build_tx(&request).await.expect_err("an unwatched sender");
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{error}");
        assert!(harness.node.calls().is_empty(), "nothing was asked of the node");
    }

    #[tokio::test]
    async fn a_recipient_that_is_not_an_address_never_reaches_the_network() {
        let harness = Harness::priced().await;
        harness.node.forget_calls();
        let error = harness
            .adapter
            .build_tx(&request("not an address", native(), 1_000))
            .await
            .expect_err("bad");
        assert!(matches!(error, ChainError::InvalidAddress(_)), "{error}");
        assert!(harness.node.calls().is_empty());
    }

    #[tokio::test]
    async fn an_asset_from_another_chain_is_refused() {
        let harness = Harness::priced().await;
        let foreign = request(PEER, AssetId::Native(ChainId::Bitcoin), 1_000);
        let error = harness.adapter.build_tx(&foreign).await.expect_err("a foreign asset");
        assert!(matches!(error, ChainError::Unsupported(_)), "{error}");

        let token = request(PEER, AssetId::Token(TokenId::UsdcErc20.into()), 1_000);
        let error = harness.adapter.build_tx(&token).await.expect_err("a foreign token");
        assert!(matches!(error, ChainError::Unsupported(_)), "{error}");
    }
}

mod rent_and_warnings {
    use super::*;

    /// What the review says about a transfer, or why there is none.
    async fn verdict(harness: &Harness, amount: u64) -> Result<Option<String>, String> {
        match harness.adapter.build_tx(&request(PEER, native(), amount)).await {
            Ok(unsigned) => Ok(unsigned
                .preview
                .warnings
                .into_iter()
                .find(|warning| warning.kind == TxWarningKind::RentExemption)
                .map(|warning| warning.message)),
            Err(ChainError::InvalidInput { detail, .. }) => Err(detail),
            Err(error) => panic!("{error}"),
        }
    }

    #[tokio::test]
    async fn bug_a_transfer_below_the_rent_minimum_is_refused_unless_the_minimum_is_a_guess() {
        const LEFTOVER: u64 = common::BALANCE_LAMPORTS - common::BASE_FEE_LAMPORTS - 162 - 200;
        let new_account = "The recipient needs a new account. The network will reject 0.000001 SOL \
                           because it is below the 0.00089088 SOL rent minimum.";
        let leftover = "This leaves 0.0000002 SOL, below the 0.00089088 SOL rent minimum. The \
                        network will reject this transfer.";
        for (amount, has_recipient, text) in
            [(1_000, false, new_account), (LEFTOVER, true, leftover)]
        {
            let harness = Harness::priced().await;
            if !has_recipient {
                harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&missing_account()));
            }
            assert_eq!(verdict(&harness, amount).await, Err(text.to_owned()));

            let unread = Harness::priced().await;
            if !has_recipient {
                unread.node.at(Method::GetAccountInfo, PEER, Answer::ok(&missing_account()));
            }
            unread.node.always(Method::GetMinimumBalanceForRentExemption, Answer::Unreachable);
            assert_eq!(verdict(&unread, amount).await, Ok(Some(text.to_owned())));
        }
    }

    /// Agave's `transition_allowed` lets an account from before the minimum was enforced spend down.
    #[tokio::test]
    async fn an_account_below_the_rent_minimum_already_can_still_spend() {
        let harness = Harness::priced().await;
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::ok(&wallet_account(500_000)));
        assert_eq!(verdict(&harness, 100_000).await, Ok(None));
    }

    #[tokio::test]
    async fn bug_the_newest_rent_figure_counts_and_the_last_one_stands_in_for_a_failed_read() {
        let harness = Harness::priced().await;
        harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&missing_account()));
        verdict(&harness, 700_000).await.unwrap_err();
        let lowered = Answer::ok(&json!(650_240));
        harness.node.always(Method::GetMinimumBalanceForRentExemption, lowered);
        assert_eq!(verdict(&harness, 700_000).await, Ok(None));
        harness.node.always(Method::GetMinimumBalanceForRentExemption, Answer::Unreachable);
        assert_eq!(verdict(&harness, 700_000).await, Ok(None));
        verdict(&harness, 600_000).await.unwrap_err();

        stock_usdc(&harness.node, 50_000_000, true);
        let unsigned = harness.adapter.build_tx(&request(PEER, usdc(), 1_000_000)).await.unwrap();
        let rent = (128 + 165) * 5_080;
        assert_eq!(unsigned.preview.rent, Some(Amount::from_base_units(rent)));
        assert_eq!(harness.node.first_rent_sizes(), [0; 5], "one figure covers every size");
    }

    #[tokio::test]
    async fn a_recipient_above_the_minimum_is_not_warned_about() {
        let harness = Harness::priced().await;
        harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&missing_account()));
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 2_000_000)).await.unwrap();
        assert!(!warns(&unsigned.preview.warnings, TxWarningKind::RentExemption));
    }

    #[tokio::test]
    async fn a_recipient_owned_by_a_program_is_warned_about() {
        let harness = Harness::priced().await;
        harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&token_program_account()));
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 2_000_000)).await.unwrap();
        assert!(warns(&unsigned.preview.warnings, TxWarningKind::AmbiguousAddress));

        harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&system_account()));
        let ordinary = harness.adapter.build_tx(&request(PEER, native(), 2_000_000)).await.unwrap();
        assert_eq!(ordinary.preview.warnings, []);
    }

    #[tokio::test]
    async fn an_off_curve_recipient_is_warned_about() {
        let harness = Harness::priced().await;
        harness.node.at(Method::GetAccountInfo, common::DERIVED, Answer::ok(&system_account()));
        let unsigned =
            harness.adapter.build_tx(&request(common::DERIVED, native(), 2_000_000)).await.unwrap();
        assert!(warns(&unsigned.preview.warnings, TxWarningKind::AmbiguousAddress));
    }

    #[tokio::test]
    async fn a_rent_figure_that_could_not_be_read_is_declared_an_estimate() {
        let harness = Harness::priced().await;
        harness.node.always(
            Method::GetMinimumBalanceForRentExemption,
            Answer::refused(-32602, "invalid params"),
        );
        let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
        assert!(warns(&unsigned.preview.warnings, TxWarningKind::Estimated));
    }

    #[tokio::test]
    async fn a_compute_limit_that_could_not_be_measured_is_declared_an_estimate() {
        let failed =
            common::contextual(&json!({ "err": "AccountNotFound", "unitsConsumed": null }));
        for simulation in [failed, common::simulation(0), common::simulation(u64::MAX)] {
            let harness = Harness::priced().await;
            harness.node.always(Method::SimulateTransaction, Answer::ok(&simulation));
            let request = request(PEER, native(), 1_000);
            let quote = harness.adapter.quote_fee(&request).await.unwrap();
            let unsigned = harness.adapter.build_tx(&request).await.unwrap();
            assert_eq!(quote.fee, unsigned.preview.fee);
            assert_eq!(
                detail(&unsigned.preview.details, "Compute unit limit").as_deref(),
                Some("1000")
            );
            assert_eq!(
                detail(&unsigned.preview.details, "Compute unit limit source").as_deref(),
                Some("Fallback estimate")
            );
            assert!(warns(&unsigned.preview.warnings, TxWarningKind::Estimated));
            assert_eq!(harness.node.count(Method::SimulateTransaction), 2);
        }
    }

    #[tokio::test]
    async fn bug_a_simulation_that_fails_is_told_in_the_review_of_every_build() {
        const WARNING: &str = "A test run of this transfer failed, so the network may refuse it. If \
                               funds arrived just now, wait a moment and review it again.";
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        for asset in [native(), usdc()] {
            for wanted in [request(PEER, asset, 1_000_000), send_max(PEER, asset)] {
                let build = async || {
                    let unsigned = harness.adapter.build_tx(&wanted).await.expect("no refusal");
                    let warnings = unsigned.preview.warnings.into_iter();
                    warnings.filter(|warning| warning.message == WARNING).count()
                };
                harness
                    .node
                    .always(Method::SimulateTransaction, Answer::ok(&common::simulation(450)));
                assert_eq!(build().await, 0, "{asset:?}");
                let refused = json!({ "err": { "InstructionError": [2, { "Custom": 1 }] },
                    "unitsConsumed": 300, "logs": [] });
                harness
                    .node
                    .always(Method::SimulateTransaction, Answer::ok(&common::contextual(&refused)));
                assert_eq!(build().await, 1, "{asset:?}, after one that went well");
                harness.node.always(Method::SimulateTransaction, Answer::Unreachable);
                assert_eq!(build().await, 0, "{asset:?}, no answer is no failure");
            }
        }
    }

    /// `04` and four bytes, little endian. Without the instruction the network charges for 64 MiB.
    #[tokio::test]
    async fn a_transfer_asks_for_no_more_account_data_than_it_was_seen_to_load() {
        const EVERYTHING: u32 = 64 * 1024 * 1024;
        let limit_data = |bytes: u32| format!("04{}", hex::encode(bytes.to_le_bytes()));
        for (loaded, recipient_bytes, limit) in [
            (json!(270), 0, Some(32_768)),
            (json!(27_306), 0, Some(32_768)),
            (json!(27_307), 0, Some(65_536)),
            (json!(1_360_000), 0, Some(1_638_400)),
            (json!(EVERYTHING), 0, Some(EVERYTHING)),
            // The node that ran it had not seen how much the recipient holds.
            (json!(270), 40_000, Some(65_536)),
            (json!(0), 0, None),
            (json!(null), 40_000, None),
        ] {
            let harness = Harness::priced().await;
            let mut recipient = wallet_account(5_000_000);
            recipient["value"]["data"] = json!([BASE64.encode(vec![0; recipient_bytes]), "base64"]);
            harness.node.at(Method::GetAccountInfo, PEER, Answer::ok(&recipient));
            let ran =
                json!({ "err": null, "unitsConsumed": 600, "loadedAccountsDataSize": loaded });
            harness.node.always(Method::SimulateTransaction, Answer::ok(&common::contextual(&ran)));
            let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();

            let simulated = harness.node.first_params(Method::SimulateTransaction).remove(0);
            let simulated = BASE64.decode(simulated).unwrap();
            let simulated = common::instructions(&wincode::deserialize_exact(&simulated).unwrap());
            assert_eq!(simulated.len(), 4, "it runs with every instruction the transfer can have");
            assert_eq!(simulated[2].1, limit_data(EVERYTHING));

            let signed = harness.adapter.sign_tx(&unsigned, &[common::owner_key()]).unwrap();
            let sent = common::instructions(&common::wire(&signed));
            let limits: Vec<&String> =
                sent.iter().map(|(_, data)| data).filter(|data| data.starts_with("04")).collect();
            let expected: Vec<String> = limit.into_iter().map(limit_data).collect();
            assert_eq!(limits, expected.iter().collect::<Vec<_>>(), "{loaded}, {recipient_bytes}");
            assert_eq!(
                detail(&unsigned.preview.details, "Instruction 2")
                    .filter(|text| text.starts_with("Compute budget")),
                limit.map(|bytes| {
                    format!("Compute budget: limit loaded account data to {bytes} bytes")
                })
            );
        }
    }

    #[tokio::test]
    async fn a_measured_limit_carries_the_margin() {
        let harness = Harness::priced().await;
        for consumed in [450, 900] {
            harness
                .node
                .always(Method::SimulateTransaction, Answer::ok(&common::simulation(consumed)));
            let unsigned = harness.adapter.build_tx(&request(PEER, native(), 1_000)).await.unwrap();
            let details = &unsigned.preview.details;
            assert_eq!(
                detail(details, "Compute unit limit"),
                Some((consumed * 6 / 5).to_string()),
                "each build has a measurement of its own"
            );
            assert_eq!(
                detail(details, "Compute unit limit source").as_deref(),
                Some("Measured by simulation")
            );
            assert!(!warns(&unsigned.preview.warnings, TxWarningKind::Estimated));
        }
    }
}

mod token_transfers {
    use super::*;

    #[tokio::test]
    async fn tokens_build_sign_and_price_new_or_existing_accounts() {
        for token in [TokenId::UsdgSpl, TokenId::UsdsSpl, TokenId::PyusdSpl, TokenId::PaxgSpl] {
            for should_create in [false, true] {
                let harness = Harness::priced().await;
                common::stock_token(&harness.node, token, 10_000_000, should_create);
                let asset = AssetId::Token(token.into());
                let request = request(PEER, asset, 2_500_000);
                let unsigned = harness.adapter.build_tx(&request).await.unwrap();
                assert_eq!(unsigned.preview.asset, asset);
                assert_eq!(unsigned.preview.amount.base_units(), 2_500_000);
                let rent = detail(&unsigned.preview.details, "Token account rent");
                if should_create {
                    let expected = if token == TokenId::UsdsSpl { "2039280" } else { "2192400" };
                    assert!(rent.unwrap().contains(expected));
                } else {
                    assert!(rent.is_none());
                }
                let tx = signed(&harness, &request).await;
                let instructions = common::instructions(&tx);
                let (program, data) = instructions.last().unwrap();
                if token == TokenId::UsdsSpl {
                    assert_eq!(program, common::TOKEN_PROGRAM);
                    assert_eq!(data, "0ca02526000000000006");
                } else {
                    assert_eq!(*program, spl_token_2022_interface::ID.to_string());
                    assert_eq!(data, "1a01a025260000000000060000000000000000");
                }
            }
        }
    }

    #[tokio::test]
    async fn paxg_send_max_uses_its_entire_balance_and_rechecks_the_mint() {
        let harness = Harness::priced().await;
        let token = TokenId::PaxgSpl;
        common::stock_token(&harness.node, token, 1_234_567, true);
        let request = send_max(PEER, AssetId::Token(token.into()));
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        assert_eq!(unsigned.preview.amount.base_units(), 1_234_567);
        assert!(
            detail(&unsigned.preview.details, "Token account rent").unwrap().contains("2192400")
        );
        let tx = signed(&harness, &request).await;
        let instructions = common::instructions(&tx);
        let (program, data) = instructions.last().unwrap();
        assert_eq!(*program, spl_token_2022_interface::ID.to_string());
        assert_eq!(data, "1a0187d6120000000000060000000000000000");
        harness.node.at(Method::GetAccountInfo, token.contract(), Answer::ok(&missing_account()));
        assert!(matches!(
            harness.adapter.build_tx(&request).await,
            Err(ChainError::InvalidInput { .. })
        ));
        assert!(matches!(
            harness.adapter.quote_fee(&request).await,
            Err(ChainError::InvalidInput { .. })
        ));
    }

    #[tokio::test]
    async fn usdg_rechecks_its_mint_on_every_build() {
        let harness = Harness::priced().await;
        common::stock_token(&harness.node, TokenId::UsdgSpl, 10_000_000, false);
        let request = request(PEER, AssetId::Token(TokenId::UsdgSpl.into()), 1_000_000);
        harness.adapter.build_tx(&request).await.unwrap();
        harness.node.at(
            Method::GetAccountInfo,
            TokenId::UsdgSpl.contract(),
            Answer::ok(&missing_account()),
        );
        assert!(matches!(
            harness.adapter.build_tx(&request).await,
            Err(ChainError::InvalidInput { .. })
        ));
        assert!(matches!(
            harness.adapter.quote_fee(&request).await,
            Err(ChainError::InvalidInput { .. })
        ));
    }

    #[tokio::test]
    async fn usdg_requires_sol_for_the_larger_account_even_when_sending_all_tokens() {
        let harness = Harness::priced().await;
        common::stock_token(&harness.node, TokenId::UsdgSpl, 10_000_000, true);
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::ok(&wallet_account(2_100_000)));
        let error = harness
            .adapter
            .build_tx(&send_max(PEER, AssetId::Token(TokenId::UsdgSpl.into())))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ChainError::InsufficientFunds { asset: AssetId::Native(ChainId::Solana), .. }
        ));
    }

    #[tokio::test]
    async fn bug_a_token_send_the_balance_already_shows_is_not_taken_from_it_again() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        sent(&harness, &request(PEER, usdc(), 30_000_000)).await;
        let next = request(PEER, usdc(), 15_000_000);
        stock_usdc(&harness.node, 20_000_000, false);
        let built = harness.adapter.build_tx(&next).await;
        assert!(matches!(built, Err(ChainError::InsufficientFunds { .. })), "{built:?}");

        let landed = statuses(&[Some((common::SLOT, "confirmed", false))]);
        harness.node.always(Method::GetSignatureStatuses, Answer::ok(&landed));
        harness.adapter.build_tx(&next).await.expect("20 USDC are left");
    }

    #[tokio::test]
    async fn a_transfer_to_an_existing_account_does_not_create_one() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        let unsigned = harness.adapter.build_tx(&request(PEER, usdc(), 1_000_000)).await.unwrap();
        assert_eq!(unsigned.preview.asset, usdc());
        assert!(!warns(&unsigned.preview.warnings, TxWarningKind::AccountActivation));
        assert!(detail(&unsigned.preview.details, "Token account rent").is_none());
        assert_eq!(unsigned.preview.rent, None);
        assert_eq!(
            detail(&unsigned.preview.details, "Destination token account"),
            Some(token_account_address(PEER, TokenId::UsdcSpl))
        );
    }

    #[tokio::test]
    async fn a_transfer_to_a_new_account_creates_it_and_prices_the_deposit() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        let unsigned = harness.adapter.build_tx(&request(PEER, usdc(), 1_000_000)).await.unwrap();
        assert!(warns(&unsigned.preview.warnings, TxWarningKind::AccountActivation));
        let rent = detail(&unsigned.preview.details, "Token account rent").unwrap();
        assert!(rent.contains("2039280"), "{rent}");
        assert_eq!(unsigned.preview.rent, Some(Amount::from_base_units(2_039_280)));
        assert!(
            detail(&unsigned.preview.details, "Destination token account")
                .unwrap()
                .contains("created here")
        );
    }

    #[tokio::test]
    async fn a_destination_that_only_holds_lamports_is_still_created() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        harness.node.at(
            Method::GetAccountInfo,
            &token_account_address(PEER, TokenId::UsdcSpl),
            Answer::ok(&system_account()),
        );

        let unsigned = harness.adapter.build_tx(&request(PEER, usdc(), 1_000_000)).await.unwrap();
        assert!(warns(&unsigned.preview.warnings, TxWarningKind::AccountActivation));
        assert!(
            detail(&unsigned.preview.details, "Destination token account")
                .unwrap()
                .contains("created here")
        );

        let transaction = signed(&harness, &request(PEER, usdc(), 1_000_000)).await;
        assert_eq!(
            common::instructions(&transaction).len(),
            4,
            "limit, price, create, transferChecked"
        );
    }

    #[tokio::test]
    async fn a_recipient_that_is_itself_a_token_account_of_the_mint_is_credited_directly() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        harness.node.at(
            Method::GetAccountInfo,
            PEER,
            Answer::ok(&common::token_account(common::RECORDED, common::USDC_MINT, 7)),
        );

        let request = request(PEER, usdc(), 1_000_000);
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        assert_eq!(
            detail(&unsigned.preview.details, "Destination token account").as_deref(),
            Some(PEER)
        );
        assert!(
            detail(&unsigned.preview.details, "Token account rent").is_none(),
            "an account that exists is never created"
        );
        assert!(!warns(&unsigned.preview.warnings, TxWarningKind::AmbiguousAddress));

        let transaction = signed(&harness, &request).await;
        let instructions = common::instructions(&transaction);
        assert!(
            instructions.iter().all(|(program, _)| program != common::ASSOCIATED_TOKEN_PROGRAM),
            "no associated account is derived from a token account: {instructions:?}"
        );
        let transfer = instructions.len() - 1;
        assert_eq!(common::accounts_of(&transaction, transfer)[2], PEER);
    }

    #[tokio::test]
    async fn an_associated_account_the_recipient_does_not_own_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        harness.node.at(
            Method::GetAccountInfo,
            &token_account_address(PEER, TokenId::UsdcSpl),
            Answer::ok(&common::token_account(common::RECORDED, common::USDC_MINT, 0)),
        );

        let error = harness
            .adapter
            .build_tx(&request(PEER, usdc(), 1_000_000))
            .await
            .expect_err("it would credit someone else");
        assert!(
            matches!(error, ChainError::InvalidInput { detail: ref text, .. } if text.contains("belongs to another address")),
            "{error:?}"
        );
    }

    async fn refusal(harness: &Harness, to: &str, asset: AssetId) -> String {
        let built = harness.adapter.build_tx(&request(to, asset, 1_000)).await;
        let Err(ChainError::InvalidInput { detail: text, .. }) = built else {
            panic!("expected a refusal shown as written, got {built:?}");
        };
        let quoted = harness.adapter.quote_fee(&request(to, asset, 1_000)).await;
        assert!(quoted.is_err(), "expected the quote to refuse it too, got {quoted:?}");
        text
    }

    #[tokio::test]
    async fn a_frozen_source_account_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        let frozen = TokenState { is_frozen: true, ..TokenState::default() };
        harness.node.at(
            Method::GetAccountInfo,
            &token_account_address(OWNER, TokenId::UsdcSpl),
            Answer::ok(&common::token_account_in(OWNER, common::USDC_MINT, 50_000_000, frozen)),
        );
        assert_eq!(
            refusal(&harness, PEER, usdc()).await,
            "Your USDC token account is frozen, so it cannot send. Only the token's issuer can \
             unfreeze it."
        );
    }

    #[tokio::test]
    async fn a_frozen_recipient_account_is_refused_whether_associated_or_named() {
        let frozen = TokenState { is_frozen: true, ..TokenState::default() };
        let associated = token_account_address(PEER, TokenId::UsdcSpl);
        for (address, holder) in [(associated.as_str(), PEER), (PEER, common::RECORDED)] {
            let harness = Harness::priced().await;
            stock_usdc(&harness.node, 50_000_000, false);
            harness.node.at(
                Method::GetAccountInfo,
                address,
                Answer::ok(&common::token_account_in(holder, common::USDC_MINT, 0, frozen)),
            );
            assert_eq!(
                refusal(&harness, PEER, usdc()).await,
                "The recipient's USDC token account is frozen, so it cannot receive tokens.",
                "{address}"
            );
        }
    }

    #[tokio::test]
    async fn a_recipient_account_that_requires_a_memo_is_paid_only_with_a_comment() {
        let harness = Harness::priced().await;
        let token = TokenId::UsdgSpl;
        common::stock_token(&harness.node, token, 10_000_000, false);
        let memo = TokenState { is_memo_required: true, ..TokenState::default() };
        harness.node.at(
            Method::GetAccountInfo,
            &token_account_address(PEER, token),
            Answer::ok(&common::token_account_in(PEER, token.contract(), 0, memo)),
        );
        let asset = AssetId::Token(token.into());
        assert_eq!(
            refusal(&harness, PEER, asset).await,
            "The recipient's USDG token account only accepts transfers with a comment. Add a \
             comment and try again."
        );
        let mut commented = request(PEER, asset, 1_000);
        commented.comment = Some(String::from("rent"));
        harness.adapter.build_tx(&commented).await.unwrap();
    }

    #[tokio::test]
    async fn a_token_its_issuer_can_take_back_is_warned_about() {
        const WARNING: &str =
            "The issuer of this token can move or burn it in any account, including yours.";
        for (token, is_expected) in [
            (TokenId::PyusdSpl, true),
            (TokenId::UsdgSpl, true),
            (TokenId::PumpSpl, false),
            (TokenId::UsdcSpl, false),
        ] {
            let harness = Harness::priced().await;
            common::stock_token(&harness.node, token, 10_000_000, false);
            let wanted = request(PEER, AssetId::Token(token.into()), 1_000_000);
            let unsigned = harness.adapter.build_tx(&wanted).await.unwrap();
            let is_told = unsigned.preview.warnings.iter().any(|entry| entry.message == WARNING);
            assert_eq!(is_told, is_expected, "{token:?}: {:?}", unsigned.preview.warnings);
        }
    }

    #[tokio::test]
    async fn a_recipient_token_account_of_another_token_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        for mint in [TokenId::UsdtSpl.contract(), TokenId::PyusdSpl.contract()] {
            harness.node.at(
                Method::GetAccountInfo,
                PEER,
                Answer::ok(&common::token_account(common::RECORDED, mint, 0)),
            );
            assert_eq!(
                refusal(&harness, PEER, usdc()).await,
                "This address is a token account for a different token.",
                "{mint}"
            );
        }
    }

    #[tokio::test]
    async fn a_vault_that_holds_sol_is_sent_tokens_with_the_warning_a_sol_send_shows() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        harness.node.at(Method::GetAccountInfo, common::DERIVED, Answer::ok(&system_account()));
        let vault_account = token_account_address(common::DERIVED, TokenId::UsdcSpl);
        harness.node.at(Method::GetAccountInfo, &vault_account, Answer::ok(&missing_account()));
        let told = async |asset| {
            let wanted = request(common::DERIVED, asset, 2_000_000);
            let preview = harness.adapter.build_tx(&wanted).await.unwrap().preview;
            let warnings = preview.warnings.iter();
            let ambiguous: Vec<String> = warnings
                .filter(|warning| warning.kind == TxWarningKind::AmbiguousAddress)
                .map(|warning| warning.message.clone())
                .collect();
            (ambiguous, detail(&preview.details, "Destination token account"))
        };
        let (of_sol, _) = told(native()).await;
        let (of_tokens, destination) = told(usdc()).await;
        assert_eq!(of_tokens.len(), 1, "{of_tokens:?}");
        assert_eq!(of_tokens, of_sol);
        assert_eq!(destination, Some(format!("{vault_account}, created here")));
    }

    /// An associated token account nobody has opened has such an address too.
    #[tokio::test]
    async fn an_off_curve_recipient_that_does_not_exist_is_refused_until_it_holds_sol() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        harness.node.at(Method::GetAccountInfo, common::DERIVED, Answer::ok(&missing_account()));
        assert_eq!(
            refusal(&harness, common::DERIVED, usdc()).await,
            "This address has no private key and holds nothing yet. If it is a multisig vault, \
             send it some SOL first. Otherwise, paste the recipient's wallet address."
        );
    }

    #[tokio::test]
    async fn an_off_curve_recipient_that_a_program_owns_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        let mut account = system_account();
        account["value"]["owner"] = json!(common::RECORDED);
        harness.node.at(Method::GetAccountInfo, common::DERIVED, Answer::ok(&account));
        assert_eq!(
            refusal(&harness, common::DERIVED, usdc()).await,
            "This address belongs to a program, not a wallet. Paste the recipient's USDC \
             token account address instead."
        );
    }

    #[tokio::test]
    async fn a_token_account_named_as_the_recipient_is_no_vault() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        let named = common::token_account(PEER, common::USDC_MINT, 7);
        harness.node.at(Method::GetAccountInfo, common::DERIVED, Answer::ok(&named));
        let wanted = request(common::DERIVED, usdc(), 1_000_000);
        let preview = harness.adapter.build_tx(&wanted).await.unwrap().preview;
        assert!(!warns(&preview.warnings, TxWarningKind::AmbiguousAddress), "{preview:?}");
    }

    /// `spl-token transfer` refuses it too, without `--allow-non-system-account-recipient`.
    #[tokio::test]
    async fn bug_a_token_recipient_owned_by_a_program_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        let program = common::contextual(&serde_json::json!({
            "lamports": 1,
            "owner": "BPFLoaderUpgradeab1e11111111111111111111111",
            "data": ["AgAAACfxkLHTr5i4znFMROjK3/n4/EXLjl+sQgLv+BENl903", "base64"],
        }));
        harness.node.at(Method::GetAccountInfo, common::TOKEN_PROGRAM, Answer::ok(&program));

        assert_eq!(
            refusal(&harness, common::TOKEN_PROGRAM, usdc()).await,
            "This address belongs to a program, and tokens sent to it would be lost. Paste the \
             recipient's wallet or USDC token account address instead."
        );
    }

    #[tokio::test]
    async fn a_mint_named_as_the_recipient_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        let mint = common::contextual(&serde_json::json!({
            "lamports": 1,
            "owner": common::TOKEN_PROGRAM,
            "data": [BASE64.encode([0u8; 82]), "base64"],
        }));
        harness.node.at(Method::GetAccountInfo, common::USDC_MINT, Answer::ok(&mint));
        let text = refusal(&harness, common::USDC_MINT, usdc()).await;
        assert!(text.contains("not a wallet or a token account"), "{text}");
    }

    #[tokio::test]
    async fn the_rent_deposit_is_never_folded_into_the_fee() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        let unsigned = harness.adapter.build_tx(&request(PEER, usdc(), 1_000_000)).await.unwrap();
        assert!(unsigned.preview.fee.base_units() < 2_039_280, "{}", unsigned.preview.fee);
        let debited = detail(&unsigned.preview.details, "Total SOL debited").unwrap();
        assert!(
            debited.contains(&(2_039_280 + unsigned.preview.fee.base_units()).to_string()),
            "the deposit leaves the wallet on top of the fee: {debited}"
        );
    }

    #[tokio::test]
    async fn a_token_with_no_associated_account_is_refused_as_insufficient() {
        let harness = Harness::priced().await;
        let error =
            harness.adapter.build_tx(&request(PEER, usdc(), 1_000)).await.expect_err("none held");
        let ChainError::InsufficientFunds { asset, available, .. } = error else {
            panic!("{error}");
        };
        assert_eq!(asset, usdc());
        assert_eq!(available, Amount::ZERO);
        let associated = token_account_address(OWNER, TokenId::UsdcSpl);
        assert!(
            harness
                .node
                .calls_to(Method::GetAccountInfo)
                .iter()
                .any(|call| call.contains(&associated)),
            "the associated account was read by address"
        );
    }

    #[tokio::test]
    async fn more_tokens_than_the_spendable_account_holds_is_refused() {
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, false);
        let error = harness
            .adapter
            .build_tx(&request(PEER, usdc(), 60_000_000))
            .await
            .expect_err("too many");
        let ChainError::InsufficientFunds { asset, available, .. } = error else {
            panic!("{error}");
        };
        assert_eq!(asset, usdc());
        assert_eq!(available, Amount::from_base_units(50_000_000));
    }
}

mod construction {
    use super::*;

    #[tokio::test]
    async fn a_narrow_batch_width_reads_the_watch_set_one_address_at_a_time() {
        let max_batch = u32::try_from(ACCOUNTS_PER_OWNER + 1).unwrap();
        let config = SolanaConfig { max_batch, ..SolanaConfig::default() };
        let harness = Harness::with(config);
        harness.node.quiet();
        harness.watch(&[watched(7, OWNER), watched(8, common::RECORDED)]).await.unwrap();
        harness.node.forget_calls();
        harness.sync().await.unwrap();
        assert_eq!(
            harness.node.documents(),
            [1, ACCOUNTS_PER_OWNER, ACCOUNTS_PER_OWNER, 3],
            "the tip, one document per address, then a signature page for each owner with the \
             first block the node keeps"
        );
    }
}

mod comments {
    use super::*;

    const MEMO_PROGRAM: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";

    fn commented(to: &str, asset: AssetId, comment: &str) -> TxRequest {
        TxRequest { comment: Some(comment.to_owned()), ..request(to, asset, 1_000_000) }
    }

    /// Token-2022 looks for the memo in the instruction before the transfer.
    #[tokio::test]
    async fn a_comment_is_a_memo_right_before_the_transfer() {
        const COMMENT: &str = "Order 7, \u{e9}t\u{e9}";
        let harness = Harness::priced().await;
        stock_usdc(&harness.node, 50_000_000, true);
        for (asset, is_opening) in [(native(), false), (usdc(), true)] {
            let link = format!("solana:{PEER}?memo=Order+7%2C%20%C3%A9t%C3%A9");
            for wanted in [commented(PEER, asset, COMMENT), request(&link, asset, 1_000_000)] {
                let unsigned = harness.adapter.build_tx(&wanted).await.unwrap();
                assert_eq!(unsigned.preview.to, PEER);
                assert_eq!(unsigned.preview.comment.as_deref(), Some(COMMENT));
                assert_eq!(detail(&unsigned.preview.details, "Comment").as_deref(), Some(COMMENT));
                let signed = harness.adapter.sign_tx(&unsigned, &[common::owner_key()]).unwrap();
                let sent = common::wire(&signed);
                let rows = common::instructions(&sent);
                assert_eq!(rows.len(), if is_opening { 5 } else { 4 });
                let index = rows.len() - 2;
                assert_eq!(rows[index], (MEMO_PROGRAM.to_owned(), hex::encode(COMMENT)));
                assert!(common::accounts_of(&sent, index).is_empty(), "nobody signs the memo");
                assert_eq!(
                    detail(&unsigned.preview.details, &format!("Instruction {index}")),
                    Some(format!("Memo: {COMMENT:?}"))
                );
            }
        }
    }

    #[tokio::test]
    async fn an_empty_comment_is_none() {
        let harness = Harness::priced().await;
        let transaction = signed(&harness, &commented(PEER, native(), "")).await;
        assert_eq!(common::instructions(&transaction).len(), 3);
    }

    #[tokio::test]
    async fn a_comment_is_refused_beside_the_one_of_the_payment_request() {
        let harness = Harness::priced().await;
        let link = format!("solana:{PEER}?memo=order-7");
        let refused = harness.adapter.quote_fee(&commented(&link, native(), "mine")).await;
        let Err(ChainError::InvalidInput { detail, .. }) = refused else { panic!("{refused:?}") };
        assert_eq!(
            detail,
            "The payment request already includes a comment. Clear this field to use it."
        );
    }

    #[tokio::test]
    async fn a_comment_that_does_not_fit_is_refused_before_a_node_runs_it() {
        let harness = Harness::priced().await;
        harness.adapter.quote_fee(&commented(PEER, native(), &"a".repeat(900))).await.unwrap();
        harness.node.forget_calls();
        let too_long = commented(PEER, native(), &"a".repeat(1_100));
        let refused = harness.adapter.quote_fee(&too_long).await;
        let Err(ChainError::InvalidInput { detail, .. }) = refused else { panic!("{refused:?}") };
        assert!(detail.ends_with("The maximum is 1232 bytes. Shorten the comment."), "{detail}");
        assert_eq!(harness.node.count(Method::SimulateTransaction), 0);
    }

    /// The memo and its units are from Agave's `scheduler_cost_adjustment` tests.
    #[tokio::test]
    async fn a_limit_that_could_not_be_measured_has_room_for_the_comment() {
        let harness = Harness::priced().await;
        harness.node.always(Method::SimulateTransaction, Answer::Unreachable);
        let memo = "The quick brown fox jumped over the lazy dog. ".repeat(20) + "!";
        let unsigned = harness.adapter.build_tx(&commented(PEER, native(), &memo)).await.unwrap();
        let limit = detail(&unsigned.preview.details, "Compute unit limit").unwrap();
        assert!(limit.parse::<u32>().unwrap() >= 324_683 + 600, "{limit}");
    }
}
