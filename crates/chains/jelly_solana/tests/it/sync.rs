use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Deadline, TokenId, TxDetection,
    TxDirection, TxOutcome,
};
use jelly_solana::{Method, SolanaConfig};
use serde_json::json;

use crate::common::{
    self, ACCOUNTS_PER_OWNER, Answer, Harness, OWNER, PEER, RECORDED, TX_NATIVE_TRANSFER,
    TX_SPL_TRANSFER, TX_USDC_TRANSFER, TX_USDT_TRANSFER_NEW_ACCOUNT, native, token_account_address,
    usdc, watched,
};

fn paged() -> SolanaConfig {
    SolanaConfig { signature_page_size: 4, page_budget: 2, ..SolanaConfig::default() }
}

mod balances {
    use super::*;

    #[tokio::test]
    async fn a_pass_reports_every_asset_of_every_address() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.watch(&[watched(7, OWNER), watched(8, RECORDED)]).await.unwrap();
        let progress = harness.sync().await.unwrap();

        assert_eq!(progress.chain, ChainId::Solana);
        assert_eq!(progress.tip_height, Some(common::SLOT));
        assert!(progress.is_history_complete);

        let balances = harness.balances();
        assert_eq!(
            balances.len(),
            2 * ACCOUNTS_PER_OWNER,
            "two addresses, every asset each: {balances:?}"
        );
        for id in [7, 8] {
            assert!(balances.contains(&(id, native(), Amount::from(common::BALANCE_LAMPORTS))));
            assert!(balances.contains(&(id, usdc(), Amount::ZERO)));
            assert!(balances.contains(&(
                id,
                AssetId::Token(TokenId::UsdtSpl.into()),
                Amount::ZERO
            )));
        }
    }

    #[tokio::test]
    async fn a_pass_over_two_addresses_costs_three_documents() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.watch(&[watched(7, OWNER), watched(8, RECORDED)]).await.unwrap();
        harness.node.forget_calls();
        harness.sync().await.unwrap();
        assert_eq!(
            harness.node.documents(),
            vec![1, 2 * ACCOUNTS_PER_OWNER, 3],
            "the tip, a balance read for each owner and each of its token accounts, then one \
             signature page for each owner and the first block the node keeps"
        );
    }

    #[tokio::test]
    async fn a_recorded_balance_reads_back_exactly() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::raw(common::WALLET_BODY));
        harness.watch_owner().await.unwrap();
        harness.sync().await.unwrap();
        assert!(
            harness.balances().contains(&(
                7,
                native(),
                Amount::from_base_units(8_690_003_444_321_948)
            )),
            "the recorded figure"
        );
    }

    #[tokio::test]
    async fn a_token_balance_is_read_from_the_associated_account() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.node.at(
            Method::GetAccountInfo,
            &token_account_address(RECORDED, TokenId::UsdcSpl),
            Answer::raw(common::TOKEN_ACCOUNT_USDC),
        );
        harness.watch(&[watched(8, RECORDED)]).await.unwrap();
        harness.sync().await.unwrap();
        assert!(
            harness.balances().contains(&(8, usdc(), Amount::from_base_units(1_095_076_785))),
            "the recorded figure"
        );
    }

    #[tokio::test]
    async fn a_paxg_balance_is_read_from_its_token_2022_account() {
        let harness = Harness::new();
        harness.node.quiet();
        let token = TokenId::PaxgSpl;
        let account = token_account_address(OWNER, token);
        harness.node.at(
            Method::GetAccountInfo,
            &account,
            Answer::ok(&common::token_account(OWNER, token.contract(), 1_234_567)),
        );
        harness.watch_owner().await.unwrap();
        harness.sync().await.unwrap();
        assert!(harness.balances().contains(&(
            7,
            AssetId::Token(token.into()),
            Amount::from_base_units(1_234_567),
        )));
    }
}

mod records {
    use super::*;

    #[tokio::test]
    async fn a_recorded_native_transfer_becomes_one_outgoing_record() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(RECORDED, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(8, RECORDED)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.asset, native());
        assert_eq!(record.address_id, 8);
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(record.outcome, TxOutcome::Success);
        assert_eq!(record.detection, TxDetection::Full);
        assert_eq!(record.amount, Amount::from_base_units(1_000_000_000_000_000));
        assert_eq!(record.fee, Some(Amount::from_base_units(11_360)));
        assert_eq!(record.counterparty.as_deref(), Some(PEER));
        assert_eq!(record.height.value(), Some(438_915_421));
    }

    #[tokio::test]
    async fn the_recipient_of_a_recorded_transfer_sees_it_as_incoming() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.amount, Amount::from_base_units(1_000_000_000_000_000));
        assert_eq!(record.fee, None, "only the fee payer paid it");
    }

    #[tokio::test]
    async fn a_recorded_usdc_transfer_becomes_one_token_record() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_USDC_TRANSFER));
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.asset, usdc());
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.detection, TxDetection::Full);
        assert_eq!(record.amount, Amount::from_base_units(17_313_300));
    }

    #[tokio::test]
    async fn a_transfer_of_an_uncarried_token_leaves_only_the_fee() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(RECORDED, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_SPL_TRANSFER));
        harness.watch(&[watched(8, RECORDED)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.asset, native());
        assert_eq!(record.amount, Amount::ZERO);
        assert_eq!(record.fee, Some(Amount::from_base_units(5_333)));
        assert_eq!(record.detection, TxDetection::BalanceDelta);
    }

    #[tokio::test]
    async fn a_token_send_that_opens_the_recipients_account_is_one_record_with_its_rent() {
        const SENDER: &str = "AvxmrCrmPxWVeQ7DWUmc6WsJnSU6CMzZsDNevxuMxnKX";
        const RECIPIENT: &str = "2ARtzy35wXV1nvsoWqb5YHqYiYxrSLiZnfZ56q4Qf6CM";
        let prefunding = TX_USDT_TRANSFER_NEW_ACCOUNT
            .replace(r#""type": "createAccount""#, r#""type": "createAccountAllowPrefund""#);
        assert_ne!(prefunding, TX_USDT_TRANSFER_NEW_ACCOUNT, "the fixture opens an account");
        for transaction in [TX_USDT_TRANSFER_NEW_ACCOUNT, &prefunding] {
            let harness = Harness::with(paged());
            harness.node.quiet();
            harness.node.always(Method::GetAccountInfo, Answer::ok(&common::missing_account()));
            harness.node.seed_signatures(SENDER, 1);
            harness.node.always(Method::GetTransaction, Answer::raw(transaction));
            harness.watch(&[watched(8, SENDER), watched(9, RECIPIENT)]).await.unwrap();
            harness.sync().await.unwrap();

            let records = harness.records();
            assert_eq!(
                records.len(),
                2,
                "a USDT record for each side and no SOL record: {records:?}"
            );
            let usdt = AssetId::Token(TokenId::UsdtSpl.into());
            let sent = records.iter().find(|record| record.address_id == 8).expect("the send");
            assert_eq!((sent.asset, sent.direction), (usdt, TxDirection::Outgoing));
            assert_eq!(sent.amount, Amount::from_base_units(1_131_686));
            assert_eq!(sent.counterparty.as_deref(), Some(RECIPIENT));
            assert_eq!(sent.detection, TxDetection::Full);
            assert_eq!(sent.fee, Some(Amount::from_base_units(10_013)));
            assert_eq!(sent.rent, Some(Amount::from_base_units(1_488_440)));
            let received =
                records.iter().find(|record| record.address_id == 9).expect("the receipt");
            assert_eq!((received.asset, received.direction), (usdt, TxDirection::Incoming));
            assert_eq!(received.amount, Amount::from_base_units(1_131_686));
            assert_eq!(received.fee, None, "the sender paid the fee");
            assert_eq!(received.rent, Some(Amount::ZERO), "and the rent");
        }
    }

    #[tokio::test]
    async fn one_transaction_is_fetched_once_and_reported_for_every_side() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(RECORDED, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(8, RECORDED), watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(harness.node.count(Method::GetTransaction), 1, "fetched once");
        let directions: Vec<TxDirection> = records.iter().map(|record| record.direction).collect();
        assert!(directions.contains(&TxDirection::Outgoing), "{directions:?}");
        assert!(directions.contains(&TxDirection::Incoming), "{directions:?}");
    }

    #[tokio::test]
    async fn incoming_paxg_history_is_found_through_its_associated_token_account() {
        let token = TokenId::PaxgSpl;
        let destination = token_account_address(PEER, token);
        let transaction = TX_USDC_TRANSFER
            .replace(TokenId::UsdcSpl.contract(), token.contract())
            .replace(common::TOKEN_PROGRAM, &spl_token_2022_interface::ID.to_string())
            .replace("spl-token", "spl-token-2022")
            .replace("2ocS3orPq3jyszjsJ4NozKWyhdotr3csDjAizmkj65aH", &destination);
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(&destination, 1);
        let held = common::token_account(PEER, token.contract(), 17_313_300);
        harness.node.at(Method::GetAccountInfo, &destination, Answer::ok(&held));
        harness.node.always(Method::GetTransaction, Answer::raw(&transaction));
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.asset == AssetId::Token(token.into())
                && record.direction == TxDirection::Incoming
                && record.detection == TxDetection::Full
                && record.amount == Amount::from_base_units(17_313_300)),
            "{records:?}"
        );
    }

    #[tokio::test]
    async fn a_transaction_carrying_a_memo_is_recorded_with_it() {
        let mut transaction: serde_json::Value = serde_json::from_str(TX_NATIVE_TRANSFER).unwrap();
        transaction["transaction"]["message"]["instructions"].as_array_mut().unwrap().push(json!({
            "parsed": "invoice 42",
            "program": "spl-memo",
            "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
            "stackHeight": 1
        }));
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 1);
        harness.node.always(Method::GetTransaction, Answer::ok(&transaction));
        harness.watch(&[watched(9, PEER)]).await.unwrap();

        harness.sync().await.expect("a pass over a transaction with a memo");
        let records = harness.records();
        let received = records.iter().find(|record| record.direction == TxDirection::Incoming);
        assert_eq!(received.unwrap().reference.as_deref(), Some("invoice 42"), "{records:?}");
    }

    #[tokio::test]
    async fn a_transaction_whose_metadata_lists_are_null_is_recorded() {
        let mut transaction: serde_json::Value = serde_json::from_str(TX_NATIVE_TRANSFER).unwrap();
        for list in ["innerInstructions", "preTokenBalances", "postTokenBalances"] {
            transaction["meta"][list] = serde_json::Value::Null;
        }
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 1);
        harness.node.always(Method::GetTransaction, Answer::ok(&transaction));
        harness.watch(&[watched(9, PEER)]).await.unwrap();

        harness.sync().await.expect("a pass over a transaction with null metadata lists");
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.direction == TxDirection::Incoming
                && record.reference.as_deref() == Some("")),
            "{records:?}"
        );
    }

    #[tokio::test]
    async fn a_transaction_not_yet_served_at_the_tip_is_recorded_once_an_endpoint_serves_it() {
        let mut transaction: serde_json::Value = serde_json::from_str(TX_NATIVE_TRANSFER).unwrap();
        transaction["slot"] = json!(common::SLOT);
        let signature = transaction["transaction"]["signatures"][0].as_str().unwrap().to_owned();
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.at(
            Method::GetSignaturesForAddress,
            RECORDED,
            Answer::ok(&json!([{
                "signature": signature,
                "slot": common::SLOT,
                "err": null,
                "blockTime": 1_786_581_185,
                "confirmationStatus": "finalized",
            }])),
        );
        harness.node.at(Method::GetTransaction, &signature, Answer::ok(&serde_json::Value::Null));
        harness.watch(&[watched(8, RECORDED)]).await.unwrap();
        harness.sync().await.unwrap();

        harness.node.at(Method::GetTransaction, &signature, Answer::ok(&transaction));
        harness.sync().await.unwrap();
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.txid.value() == signature && record.address_id == 8),
            "expected a record for {signature} once an endpoint serves it, got {records:?}"
        );
    }

    #[tokio::test]
    async fn a_pruned_transaction_is_skipped() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 1);
        harness.node.always(Method::GetTransaction, Answer::ok(&json!(serde_json::Value::Null)));
        harness.watch_owner().await.unwrap();
        harness.sync().await.unwrap();
        assert!(harness.records().is_empty());
    }
}

mod version_one {
    use jelly_core::TxRecord;

    use super::*;
    use crate::common::{TX_V1_FAILED, TX_V1_NATIVE_TRANSFER, TX_V1_USDC_TRANSFER};

    const NATIVE_SENDER: &str = "4k8mxqdkh8sNK2gt8pR5ofjk3zgVV5x5Uf7zNgVkuVGX";
    const NATIVE_RECIPIENT: &str = "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY";
    /// Signed the USDC transfer and left the fee to [`FEE_PAYER`].
    const USDC_SENDER: &str = "7r39Edt7kKogwCrifgKGm9raJ39XTuthdmGxVXv5gRMW";
    /// The transfer names only this owner's token account.
    const USDC_RECIPIENT: &str = "43DbAvKxhXh1oSxkJSqGosNw3HpBnmsWiak6tB5wpecN";
    const USDC_RECIPIENT_ACCOUNT: &str = "ee5rfA35bixErvFunMw5pBym5N7rrQKPCf6LJodNVgg";
    const FEE_PAYER: &str = "JB2qSwkrCUxUuxat5uEKcAJC8hreFJvxgfWQQ8WQqJmi";
    const FAILED_PAYER: &str = "UpDAs5c2KjEFzoX9xEgjvEWfZdgaXJCLj6b9bea3VgF";
    const FAILED_PEER: &str = "HR8y1evkXdkaFzsJTUVpL54FDMRqgTAyDZKSSB5DSESK";

    fn serving(transaction: &str) -> Harness {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.always(Method::GetAccountInfo, Answer::ok(&common::missing_account()));
        harness.node.always(Method::GetTransaction, Answer::raw(transaction));
        harness
    }

    fn only(records: &[TxRecord], address_id: i64) -> &TxRecord {
        let found: Vec<&TxRecord> =
            records.iter().filter(|record| record.address_id == address_id).collect();
        assert_eq!(found.len(), 1, "one record for address {address_id}: {records:?}");
        found[0]
    }

    #[tokio::test]
    async fn a_native_transfer_reads_from_both_sides() {
        let harness = serving(TX_V1_NATIVE_TRANSFER);
        harness.node.seed_signatures(NATIVE_SENDER, 1);
        harness.watch(&[watched(7, NATIVE_SENDER), watched(8, NATIVE_RECIPIENT)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 2, "{records:?}");
        let sent = only(&records, 7);
        assert_eq!(sent.asset, native());
        assert_eq!(sent.direction, TxDirection::Outgoing);
        assert_eq!(sent.outcome, TxOutcome::Success);
        assert_eq!(sent.detection, TxDetection::Full);
        assert_eq!(sent.amount, Amount::from_base_units(5_065));
        assert_eq!(sent.fee, Some(Amount::from_base_units(5_000)), "no priority fee was set");
        assert_eq!(sent.counterparty.as_deref(), Some(NATIVE_RECIPIENT));
        assert_eq!(sent.height.value(), Some(456_882_235));
        assert_eq!(sent.timestamp, Some(1_791_990_408));

        let received = only(&records, 8);
        assert_eq!(received.asset, native());
        assert_eq!(received.direction, TxDirection::Incoming);
        assert_eq!(received.outcome, TxOutcome::Success);
        assert_eq!(received.detection, TxDetection::Full);
        assert_eq!(received.amount, Amount::from_base_units(5_065));
        assert_eq!(received.fee, None, "only the fee payer paid it");
        assert_eq!(received.counterparty.as_deref(), Some(NATIVE_SENDER));
    }

    /// Two signatures at 5,000 lamports each plus a 502-lamport priority fee, all charged to a
    /// fee payer that moved no USDC.
    #[tokio::test]
    async fn a_usdc_transfer_with_a_separate_fee_payer_reads_for_every_party() {
        assert_eq!(
            token_account_address(USDC_RECIPIENT, TokenId::UsdcSpl),
            USDC_RECIPIENT_ACCOUNT,
            "the transfer credits the recipient's associated account"
        );
        let harness = serving(TX_V1_USDC_TRANSFER);
        harness.node.seed_signatures(USDC_RECIPIENT_ACCOUNT, 1);
        let held = common::token_account(USDC_RECIPIENT, common::USDC_MINT, 46_743_270);
        harness.node.at(Method::GetAccountInfo, USDC_RECIPIENT_ACCOUNT, Answer::ok(&held));
        harness
            .watch(&[watched(7, USDC_SENDER), watched(8, USDC_RECIPIENT), watched(9, FEE_PAYER)])
            .await
            .unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 3, "{records:?}");
        let sent = only(&records, 7);
        assert_eq!(sent.asset, usdc());
        assert_eq!(sent.direction, TxDirection::Outgoing);
        assert_eq!(sent.outcome, TxOutcome::Success);
        assert_eq!(sent.detection, TxDetection::Full);
        assert_eq!(sent.amount, Amount::from_base_units(46_743_270));
        assert_eq!(sent.fee, None, "a signer that is not the fee payer paid nothing");
        assert_eq!(sent.counterparty.as_deref(), Some(USDC_RECIPIENT));
        assert_eq!(sent.height.value(), Some(456_882_643));

        let received = only(&records, 8);
        assert_eq!(received.asset, usdc());
        assert_eq!(received.direction, TxDirection::Incoming);
        assert_eq!(received.detection, TxDetection::Full);
        assert_eq!(received.amount, Amount::from_base_units(46_743_270));
        assert_eq!(received.fee, None);
        assert_eq!(received.counterparty.as_deref(), Some(USDC_SENDER));

        let paid = only(&records, 9);
        assert_eq!(paid.asset, native());
        assert_eq!(paid.direction, TxDirection::Outgoing);
        assert_eq!(paid.outcome, TxOutcome::Success);
        assert_eq!(paid.amount, Amount::ZERO);
        assert_eq!(paid.fee, Some(Amount::from_base_units(10_502)));
    }

    #[tokio::test]
    async fn a_failed_transaction_costs_its_fee_payer_the_fee_with_its_priority_fee() {
        let harness = serving(TX_V1_FAILED);
        harness.node.seed_signatures(FAILED_PAYER, 1);
        harness.watch(&[watched(7, FAILED_PAYER), watched(8, FAILED_PEER)]).await.unwrap();
        harness.sync().await.unwrap();

        let records = harness.records();
        assert_eq!(records.len(), 1, "a failed transaction moved nothing of the peer's");
        let paid = only(&records, 7);
        assert_eq!(paid.asset, native());
        assert_eq!(paid.outcome, TxOutcome::Failed);
        assert_eq!(paid.amount, Amount::ZERO);
        assert_eq!(paid.fee, Some(Amount::from_base_units(5_010)));
        assert_eq!(paid.height.value(), Some(456_882_036));
    }

    #[tokio::test]
    async fn a_transaction_newer_than_the_cap_fails_the_pass_and_is_asked_for_again() {
        let newer = TX_V1_NATIVE_TRANSFER.replace(r#""version": 1"#, r#""version": 2"#);
        assert_ne!(newer, TX_V1_NATIVE_TRANSFER, "the fixture names its version");
        let harness = serving(&newer);
        harness.node.seed_signatures(NATIVE_SENDER, 1);
        harness.watch(&[watched(7, NATIVE_SENDER)]).await.unwrap();

        let error = harness.sync().await.unwrap_err();
        assert!(matches!(error, ChainError::Rpc(_)), "{error}");
        assert!(error.to_string().contains("-32015"), "{error}");
        assert!(harness.records().is_empty());
        assert_eq!(harness.cursors.advance_count(), 0, "the walk did not move past it");

        harness.node.always(Method::GetTransaction, Answer::raw(TX_V1_NATIVE_TRANSFER));
        harness.sync().await.unwrap();
        let records = harness.records();
        assert_eq!(only(&records, 7).amount, Amount::from_base_units(5_065));
    }
}

mod walking {
    use std::sync::Arc;
    use std::time::Duration;

    use jelly_core::test_util::MemoryCursorStore;

    use super::*;

    #[tokio::test]
    async fn repeated_passes_cover_a_history_longer_than_one_pass() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 30);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch_owner().await.unwrap();

        let mut seen: Vec<String> = Vec::new();
        for _ in 0..20 {
            let progress = harness.sync().await.unwrap();
            seen.extend(harness.node.first_params(Method::GetTransaction));
            harness.node.forget_calls();
            harness.drain();
            if progress.is_history_complete {
                break;
            }
        }
        assert_eq!(seen.len(), 30, "no signature is fetched twice: {seen:?}");
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 30, "every signature exactly once: {seen:?}");
    }

    #[tokio::test]
    async fn an_address_with_no_history_at_its_first_pass_records_what_arrives_later() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();
        harness.drain();

        harness.node.seed_signatures(PEER, 1);
        harness.sync().await.unwrap();
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.direction == TxDirection::Incoming),
            "the transfer that arrived after the first pass: {records:?}"
        );
    }

    #[tokio::test]
    async fn a_saved_frontier_missing_from_the_node_does_not_block_history() {
        let held = token_account_address(OWNER, TokenId::UsdcSpl);
        for account in [OWNER.to_owned(), held.clone()] {
            let original = Harness::with(paged());
            original.node.quiet();
            original.node.seed_signatures(&account, 2);
            original.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
            original.watch_owner().await.unwrap();
            original.sync().await.unwrap();

            let restarted = Harness::over(paged(), Arc::clone(&original.cursors));
            restarted.node.quiet();
            restarted.node.at(
                Method::GetAccountInfo,
                &held,
                Answer::ok(&common::token_account(OWNER, common::USDC_MINT, 1)),
            );
            restarted.node.prepend_signatures(&account, 11);
            restarted.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
            restarted.watch_owner().await.unwrap();

            let first =
                restarted.sync().await.expect("the missing frontier does not fail the pass");
            assert!(!first.is_history_complete, "catch-up exceeds the page budget");
            let last = restarted.sync().await.expect("catch-up resumes across passes");
            assert!(last.is_history_complete);
            let fetched = restarted.node.first_params(Method::GetTransaction);
            let expected: Vec<String> = (0..11).map(|index| format!("new{index:05}")).collect();
            assert_eq!(fetched, expected);
            for call in restarted.node.calls_to(Method::GetSignaturesForAddress) {
                assert!(!call.contains("until"), "{}", call.params);
            }

            restarted.node.forget_calls();
            let writes = restarted.cursors.advance_count();
            restarted.sync().await.unwrap();
            assert_eq!(restarted.node.count(Method::GetTransaction), 0);
            assert_eq!(restarted.cursors.advance_count(), writes);
        }
    }

    #[tokio::test]
    async fn local_frontiers_stop_at_page_boundaries_across_passes() {
        for count in [3, 4, 8, 11] {
            let harness = Harness::with(paged());
            harness.node.quiet();
            harness.node.seed_signatures(OWNER, 2);
            harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
            harness.watch_owner().await.unwrap();
            harness.sync().await.unwrap();
            harness.node.forget_calls();
            harness.node.prepend_signatures(OWNER, count);

            let mut progress = harness.sync().await.unwrap();
            for _ in 0..3 {
                if progress.is_history_complete {
                    break;
                }
                progress = harness.sync().await.unwrap();
            }
            assert!(progress.is_history_complete);
            let fetched = harness.node.first_params(Method::GetTransaction);
            let expected: Vec<String> = (0..count).map(|index| format!("new{index:05}")).collect();
            assert_eq!(fetched, expected, "only new history is fetched");
            for call in harness.node.calls_to(Method::GetSignaturesForAddress) {
                assert!(!call.contains("until"), "{}", call.params);
            }
        }
    }

    #[tokio::test]
    async fn a_quiet_pass_writes_no_cursor() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 2);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch_owner().await.unwrap();
        harness.sync().await.unwrap();
        let after_first = harness.cursors.advance_count();
        assert!(after_first > 0, "the first pass established a cursor");

        harness.node.forget_calls();
        harness.sync().await.unwrap();
        assert_eq!(harness.node.count(Method::GetTransaction), 0, "no history is fetched again");
        assert_eq!(
            harness.cursors.advance_count(),
            after_first,
            "nothing changed, nothing written"
        );
    }

    #[tokio::test]
    async fn a_token_account_is_walked_only_once_the_owner_holds_it() {
        let account = token_account_address(OWNER, TokenId::UsdcSpl);
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch_owner().await.unwrap();
        let walked = || harness.node.first_params(Method::GetSignaturesForAddress);

        for _ in 0..2 {
            harness.node.forget_calls();
            assert!(harness.sync().await.unwrap().is_history_complete);
            assert_eq!(walked(), vec![OWNER.to_owned()], "no token account was ever open");
        }

        harness.node.at(
            Method::GetAccountInfo,
            &account,
            Answer::ok(&common::token_account(OWNER, common::USDC_MINT, 1)),
        );
        harness.node.seed_signatures(&account, 1);
        harness.node.forget_calls();
        harness.sync().await.unwrap();
        assert_eq!(walked(), vec![OWNER.to_owned(), account.clone(), account]);
        assert_eq!(harness.node.count(Method::GetTransaction), 1, "the held account's transfer");
    }

    /// The owner's own row names the account, though it moved nothing in it.
    #[tokio::test]
    async fn a_token_account_closed_before_the_first_pass_is_walked_once_the_owners_history_names_it()
     {
        let account = token_account_address(PEER, TokenId::UsdcSpl);
        let mut closing: serde_json::Value = serde_json::from_str(TX_NATIVE_TRANSFER).unwrap();
        let keys = &mut closing["transaction"]["message"]["accountKeys"];
        keys.as_array_mut().unwrap().push(json!({ "pubkey": account }));
        let harness = receiving(&account).await;
        harness.node.prune(PEER, Answer::ok(&closing));
        harness.node.seed_signatures(PEER, 1);
        harness.node.prune(&account, Answer::ok(&closing));
        harness.node.prepend_signatures(&account, 1);
        assert!(!harness.sync().await.unwrap().is_history_complete, "there is more to read");
        let mut is_complete = false;
        for _ in 0..4 {
            is_complete = harness.sync().await.unwrap().is_history_complete;
        }
        assert!(is_complete);
        assert_eq!(harness.node.archive_listed(), ["sig00000", "new00000"]);
    }

    #[tokio::test]
    async fn an_owners_transaction_nobody_keeps_may_have_opened_any_token_account() {
        let harness = receiving("another account").await;
        harness.node.seed_signatures(PEER, 1);
        harness.node.always(Method::GetTransaction, Answer::ok(&serde_json::Value::Null));
        for _ in 0..3 {
            harness.sync().await.unwrap();
            harness.clock.advance(Duration::from_secs(60));
        }
        harness.node.forget_calls();
        harness.sync().await.unwrap();
        let walked = harness.node.first_params(Method::GetSignaturesForAddress);
        assert_eq!(walked.len(), ACCOUNTS_PER_OWNER, "{walked:?}");
    }

    const OTHER: &str = "4k8mxqdkh8sNK2gt8pR5ofjk3zgVV5x5Uf7zNgVkuVGX";

    fn usdc_balances(harness: &Harness) -> Vec<Amount> {
        let balances = harness.balances().into_iter();
        balances.filter(|(_, asset, _)| *asset == usdc()).map(|(_, _, balance)| balance).collect()
    }

    #[tokio::test]
    async fn bug_a_token_held_outside_the_associated_account_is_counted_and_walked() {
        let transfer =
            TX_USDC_TRANSFER.replace("2ocS3orPq3jyszjsJ4NozKWyhdotr3csDjAizmkj65aH", OTHER);
        // Before Solana 1.x recorded owners, only the instruction that opened an account named one.
        let mut ownerless: serde_json::Value = serde_json::from_str(TX_NATIVE_TRANSFER).unwrap();
        let instructions = &mut ownerless["transaction"]["message"]["instructions"];
        instructions.as_array_mut().unwrap().push(json!({
            "program": "spl-token",
            "programId": common::TOKEN_PROGRAM,
            "parsed": { "type": "initializeAccount", "info": {
                "account": OTHER,
                "mint": common::USDC_MINT,
                "owner": PEER,
                "rentSysvar": "SysvarRent111111111111111111111111111111111",
            } },
        }));
        for naming in [transfer.clone(), ownerless.to_string()] {
            let cursors = Arc::new(MemoryCursorStore::new());
            let first = Harness::over(paged(), Arc::clone(&cursors));
            first.node.quiet();
            first.node.seed_signatures(PEER, 1);
            first.node.always(Method::GetTransaction, Answer::raw(&naming));
            let associated = token_account_address(PEER, TokenId::UsdcSpl);
            for (account, amount) in [(associated.as_str(), 5), (OTHER, 100)] {
                let held = common::token_account(PEER, common::USDC_MINT, amount);
                first.node.at(Method::GetAccountInfo, account, Answer::ok(&held));
            }
            first.watch(&[watched(9, PEER)]).await.unwrap();
            assert!(!first.sync().await.unwrap().is_history_complete, "its history is unread");
            assert_eq!(usdc_balances(&first), [Amount::from(5_u64)], "not known yet");

            let harness = Harness::over(paged(), cursors);
            harness.node.quiet();
            harness.node.seed_signatures(PEER, 1);
            harness.node.prepend_signatures(OTHER, 1);
            harness.node.always(Method::GetTransaction, Answer::raw(&transfer));
            let held = common::token_account(PEER, common::USDC_MINT, 100);
            harness.node.at(Method::GetAccountInfo, OTHER, Answer::ok(&held));
            harness.watch(&[watched(9, PEER)]).await.unwrap();
            assert!(harness.sync().await.unwrap().is_history_complete);
            let recorded = recorded(&harness);
            assert!(recorded.contains(&String::from("new00000")), "{recorded:?}");
            harness.sync().await.unwrap();
            assert_eq!(usdc_balances(&harness), [Amount::from(100_u64)]);

            let sold = common::token_account(OWNER, common::USDC_MINT, 100);
            harness.node.at(Method::GetAccountInfo, OTHER, Answer::ok(&sold));
            harness.node.forget_calls();
            assert!(harness.sync().await.unwrap().is_history_complete);
            assert_eq!(usdc_balances(&harness), [Amount::ZERO], "somebody else's now");
            let walked = harness.node.first_params(Method::GetSignaturesForAddress);
            assert!(!walked.contains(&OTHER.to_owned()), "{walked:?}");
        }
    }

    #[tokio::test]
    async fn bug_what_a_token_account_received_before_it_was_closed_is_still_recorded() {
        let account = token_account_address(PEER, TokenId::UsdcSpl);
        let transfer =
            TX_USDC_TRANSFER.replace("2ocS3orPq3jyszjsJ4NozKWyhdotr3csDjAizmkj65aH", &account);
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.always(Method::GetTransaction, Answer::raw(&transfer));
        harness.node.at(
            Method::GetAccountInfo,
            &account,
            Answer::ok(&common::token_account(PEER, common::USDC_MINT, 1)),
        );
        harness.node.seed_signatures(&account, 1);
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        assert!(harness.sync().await.unwrap().is_history_complete);
        harness.drain();

        harness.node.prepend_signatures(&account, 1);
        harness.node.at(Method::GetAccountInfo, &account, Answer::ok(&common::missing_account()));
        harness.sync().await.unwrap();
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.txid.value() == "new00000"
                && record.direction == TxDirection::Incoming),
            "USDC that arrived before the owner closed the account is recorded: {records:?}"
        );
    }

    async fn receiving(account: &str) -> Harness {
        let transfer =
            TX_USDC_TRANSFER.replace("2ocS3orPq3jyszjsJ4NozKWyhdotr3csDjAizmkj65aH", account);
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.always(Method::GetTransaction, Answer::raw(&transfer));
        harness.watch(&[watched(9, PEER)]).await.expect("the address is watched");
        harness
    }

    fn recorded(harness: &Harness) -> Vec<String> {
        harness.records().iter().map(|record| record.txid.value().to_owned()).collect()
    }

    #[tokio::test]
    async fn a_closed_token_account_is_walked_until_everything_before_it_closed_is_rooted() {
        let account = token_account_address(PEER, TokenId::UsdcSpl);
        let harness = receiving(&account).await;
        let held = common::token_account(PEER, common::USDC_MINT, 1);
        harness.node.at(Method::GetAccountInfo, &account, Answer::ok(&held));
        harness.sync().await.unwrap();

        harness.node.at(Method::GetAccountInfo, &account, Answer::ok(&common::missing_account()));
        harness.sync().await.unwrap();
        assert!(recorded(&harness).is_empty());

        harness.node.seed_signatures(&account, 1);
        harness.sync().await.unwrap();
        assert_eq!(recorded(&harness), ["sig00000"], "rooted after the account closed");

        harness.node.set_slot(common::SLOT + 2_000);
        harness.sync().await.unwrap();
        harness.node.forget_calls();
        harness.sync().await.unwrap();
        let walked = harness.node.calls_to(Method::GetSignaturesForAddress);
        assert_eq!(walked.len(), 1, "only the owner is left: {walked:?}");
    }

    #[tokio::test]
    async fn a_token_account_opened_and_closed_between_passes_is_walked() {
        let account = token_account_address(PEER, TokenId::UsdcSpl);
        let harness = receiving(&account).await;
        harness.sync().await.unwrap();

        harness.node.seed_signatures(PEER, 1);
        harness.node.seed_signatures(&account, 1).prepend_signatures(&account, 1);
        harness.sync().await.unwrap();
        assert_eq!(recorded(&harness), ["sig00000"], "what the owner signed");
        harness.sync().await.unwrap();
        let later = recorded(&harness);
        assert!(later.iter().any(|txid| txid == "new00000"), "{later:?}");
    }

    #[tokio::test]
    async fn every_transaction_is_fetched_in_a_request_of_its_own() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 3);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch_owner().await.unwrap();
        harness.node.forget_calls();
        harness.sync().await.unwrap();

        assert_eq!(harness.node.count(Method::GetTransaction), 3);
        assert_eq!(
            harness.node.documents(),
            vec![1, ACCOUNTS_PER_OWNER, 2, 2, 1, 1, 1],
            "the tip, the balances, the owner's signature page with the first block the node \
             keeps, the empty page below it, then one request per transaction"
        );
    }

    #[tokio::test]
    async fn history_is_read_at_finalized_and_state_at_confirmed() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch_owner().await.unwrap();
        harness.sync().await.unwrap();

        for call in harness.node.calls_to(Method::GetSignaturesForAddress) {
            assert!(call.contains("finalized"), "{}", call.params);
        }
        for call in harness.node.calls_to(Method::GetTransaction) {
            assert!(call.contains("finalized"), "{}", call.params);
            let params: serde_json::Value = serde_json::from_str(&call.params).unwrap();
            assert_eq!(
                params[1]["maxSupportedTransactionVersion"],
                json!(1),
                "a version 1 transaction is asked for and a newer one is not: {}",
                call.params
            );
        }
        for call in harness.node.calls_to(Method::GetAccountInfo) {
            assert!(call.contains("confirmed"), "{}", call.params);
        }
    }

    #[tokio::test]
    async fn progress_reports_the_addresses_that_have_finished_their_history() {
        let config =
            SolanaConfig { signature_page_size: 2, page_budget: 1, ..SolanaConfig::default() };
        let harness = Harness::with(config);
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 10);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(7, OWNER), watched(8, RECORDED)]).await.unwrap();

        let first = harness.sync().await.unwrap();
        assert!(!first.is_history_complete, "the other has not, so this wallet is not synced");

        let mut last = first;
        for _ in 0..20 {
            last = harness.sync().await.unwrap();
            harness.drain();
            if last.is_history_complete {
                break;
            }
        }
        assert!(last.is_history_complete, "now every history is covered");
    }
}

/// Measured on mainnet. The preferred public node keeps under three days of ledger, lists an
/// older signature as if it never happened, and answers `null` for its transaction.
mod pruned {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::time::Duration;

    use jelly_core::{
        Clock as _, CursorBytes, CursorScope, CursorStore as _, ScanStream,
        test_util::MemoryCursorStore,
    };

    use super::*;

    async fn pruned(transaction: Answer) -> Harness {
        pruned_with(paged(), 6, transaction).await
    }

    async fn pruned_with(config: SolanaConfig, signatures: usize, transaction: Answer) -> Harness {
        let harness = Harness::with(config);
        harness.node.quiet();
        harness.node.seed_signatures(PEER, signatures);
        harness.node.prune(PEER, transaction);
        harness.watch(&[watched(9, PEER)]).await.expect("the address is watched");
        harness
    }

    #[tokio::test]
    async fn history_past_the_nodes_ledger_comes_from_an_archive() {
        let harness = pruned(Answer::raw(TX_NATIVE_TRANSFER)).await;
        let mut recorded = 0;
        for _ in 0..10 {
            let before = harness.node.archive_calls();
            let progress = harness.sync().await.unwrap();
            assert!(harness.node.archive_calls() - before <= 6, "one page read, five transactions");
            recorded += harness.records().len();
            if progress.is_history_complete {
                break;
            }
        }
        assert_eq!(recorded, 6);

        let asked = harness.node.archive_calls();
        harness.sync().await.unwrap();
        assert_eq!(harness.node.archive_calls(), asked, "a history read through needs no archive");
        let methods = harness.node.archive_methods();
        assert!(
            !methods.contains(&Method::GetFirstAvailableBlock),
            "an archive keeps slot zero, so no batch asks: {methods:?}"
        );
    }

    /// Agave answers -32020 for it, with its long-term storage and without.
    #[tokio::test]
    async fn bug_a_made_up_signature_does_not_end_a_history() {
        const FALSE_ANCHOR: &str = r#"{"version":3,"scan":{"newest":{"signature":"sig00000",
            "slot":12},"throughSlot":438900000,"backfillBefore":"made-up",
            "shouldAskArchive":true,"backfillComplete":false}}"#;
        let cursors = Arc::new(MemoryCursorStore::new());
        cursors
            .advance(
                CursorScope::Address(9),
                ScanStream::SolanaSignatures,
                CursorBytes::copied(FALSE_ANCHOR.as_bytes()),
            )
            .await
            .unwrap();
        let harness = Harness::over(paged(), cursors);
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 12).prepend_signatures(OWNER, 2);
        harness.node.prune(PEER, Answer::raw(TX_NATIVE_TRANSFER));
        harness.node.prune(OWNER, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(9, PEER), watched(7, OWNER)]).await.unwrap();

        for _ in 0..10 {
            harness.sync().await.unwrap();
        }
        let listed = harness.node.archive_listed();
        assert!(listed.contains(&"new00001".to_owned()), "the other address goes on: {listed:?}");
        assert!(!listed.contains(&"sig00000".to_owned()), "one answer proves nothing: {listed:?}");

        let mut recorded = BTreeSet::new();
        let started = harness.clock.elapsed_millis();
        for _ in 0..40 {
            let progress = harness.sync().await.unwrap();
            let records = harness.records();
            recorded.extend(records.iter().map(|record| record.txid.value().to_owned()));
            if progress.is_history_complete {
                break;
            }
            harness.clock.advance(Duration::from_secs(8));
        }
        let missing: Vec<String> = (0..12)
            .map(|index| format!("sig{index:05}"))
            .filter(|signature| !recorded.contains(signature))
            .collect();
        assert!(missing.is_empty(), "never recorded: {missing:?}");
        let waited = Duration::from_millis(harness.clock.elapsed_millis() - started);
        assert!(waited >= Duration::from_secs(120), "three answers, a minute apart: {waited:?}");
    }

    /// One of the nodes behind an archive's name can be behind the others.
    #[tokio::test]
    async fn an_anchor_the_archive_lacked_twice_keeps_its_place() {
        let config = SolanaConfig { signature_page_size: 10, ..paged() };
        let harness = pruned_with(config, 12, Answer::raw(TX_NATIVE_TRANSFER)).await;
        harness.sync().await.unwrap();
        harness.node.lose_anchor(PEER, "sig00004", true);
        for _ in 0..2 {
            harness.sync().await.unwrap();
            harness.clock.advance(Duration::from_secs(60));
        }
        harness.node.lose_anchor(PEER, "sig00004", false);
        for _ in 0..10 {
            if harness.sync().await.unwrap().is_history_complete {
                break;
            }
        }
        let expected: Vec<String> = (0..12).map(|index| format!("sig{index:05}")).collect();
        assert_eq!(harness.node.archive_listed(), expected, "no archive page is read twice");
    }

    #[tokio::test]
    async fn bug_one_wrong_tip_does_not_write_off_history_no_node_has_listed() {
        const ANOTHER_NETWORKS_TIP: u64 = 536_000_000;
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 1);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.node.set_slot(ANOTHER_NETWORKS_TIP);
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();
        harness.drain();

        harness.node.set_slot(common::SLOT);
        harness.node.prepend_signatures(PEER, 1);
        harness.node.prune(PEER, Answer::raw(TX_NATIVE_TRANSFER));
        for _ in 0..3 {
            harness.sync().await.unwrap();
        }
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.txid.value() == "new00000"),
            "a payment the node pruned before any pass listed it is read from an archive, whatever \
             one tip said: {records:?}"
        );
    }

    #[tokio::test]
    async fn an_archive_lists_each_signature_once_and_no_more_than_a_pass_reads() {
        let config = SolanaConfig { signature_page_size: 10, ..paged() };
        let harness = pruned_with(config, 12, Answer::raw(TX_NATIVE_TRANSFER)).await;
        let mut recorded = 0;
        for _ in 0..20 {
            let before = harness.node.archive_listed().len();
            let progress = harness.sync().await.unwrap();
            let listed = harness.node.archive_listed().len() - before;
            assert!(
                listed <= 5,
                "a pass reads five archived transactions, and {listed} were listed"
            );
            recorded += harness.records().len();
            if progress.is_history_complete {
                break;
            }
        }
        assert_eq!(recorded, 12);
        let expected: Vec<String> = (0..12).map(|index| format!("sig{index:05}")).collect();
        assert_eq!(harness.node.archive_listed(), expected, "no archive page is read twice");
    }

    #[tokio::test]
    async fn an_archive_that_does_not_answer_is_asked_again_later_and_costs_no_balance() {
        let harness = pruned(Answer::Unreachable).await;
        for _ in 0..3 {
            let progress = harness.sync().await.unwrap();
            assert!(!progress.is_history_complete, "older history is still unread");
            assert_eq!(harness.balances().len(), ACCOUNTS_PER_OWNER);
        }
        assert_eq!(harness.node.archive_calls(), 1, "one refusal pauses the asking");

        harness.node.prune(PEER, Answer::raw(TX_NATIVE_TRANSFER));
        harness.clock.advance(Duration::from_secs(60));
        harness.sync().await.unwrap();
        assert!(!harness.records().is_empty(), "the archive is asked again a minute later");
    }

    #[tokio::test]
    async fn a_transaction_an_archive_has_not_rooted_yet_is_asked_for_again() {
        let harness = pruned(Answer::ok(&serde_json::Value::Null)).await;
        harness.node.land_newest_at_tip(PEER);
        let progress = harness.sync().await.unwrap();
        assert!(harness.records().is_empty());
        assert!(!progress.is_history_complete, "the transaction is still to be read");

        harness.node.archive_answers(Answer::raw(TX_NATIVE_TRANSFER));
        harness.clock.advance(Duration::from_secs(60));
        let mut recorded = 0;
        for _ in 0..10 {
            let progress = harness.sync().await.unwrap();
            recorded += harness.records().len();
            if progress.is_history_complete {
                break;
            }
        }
        assert_eq!(recorded, 6, "every transaction, the one first asked for too early included");
    }

    #[tokio::test]
    async fn bug_a_transaction_the_archive_lacked_once_is_asked_for_again() {
        let harness = pruned(Answer::raw(TX_NATIVE_TRANSFER)).await;
        harness.node.archive_lacks("sig00000", true);
        for _ in 0..5 {
            harness.sync().await.unwrap();
        }
        assert!(harness.records().is_empty(), "nothing below it is passed off as read");

        harness.node.archive_lacks("sig00000", false);
        let mut recorded = Vec::new();
        for _ in 0..10 {
            harness.clock.advance(Duration::from_secs(60));
            let progress = harness.sync().await.unwrap();
            let records = harness.records();
            recorded.extend(records.iter().map(|record| record.txid.value().to_owned()));
            if progress.is_history_complete {
                break;
            }
        }
        let expected: Vec<String> = (0..6).map(|index| format!("sig{index:05}")).collect();
        assert_eq!(recorded, expected);
    }

    #[tokio::test]
    async fn a_transaction_the_archive_keeps_lacking_is_given_up_after_some_minutes() {
        let harness = pruned(Answer::raw(TX_NATIVE_TRANSFER)).await;
        harness.node.archive_lacks("sig00000", true);
        let started = harness.clock.elapsed_millis();
        let mut recorded = 0;
        for _ in 0..60 {
            let progress = harness.sync().await.unwrap();
            recorded += harness.records().len();
            if progress.is_history_complete {
                break;
            }
            harness.clock.advance(Duration::from_secs(8));
        }
        assert_eq!(recorded, 5, "every other transaction");
        let waited = Duration::from_millis(harness.clock.elapsed_millis() - started);
        assert!(waited >= Duration::from_secs(120), "{waited:?}");
        let asked = harness.node.first_params(Method::GetTransaction);
        let asked = asked.iter().filter(|signature| *signature == "sig00000").count();
        assert!(asked < 10, "asked {asked} times");
    }

    #[tokio::test]
    async fn a_listed_transaction_no_node_serves_does_not_hold_back_newer_history() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.node.at(Method::GetTransaction, "sig00001", Answer::ok(&serde_json::Value::Null));
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        harness.sync().await.unwrap();

        harness.node.archive_answers(Answer::Unreachable);
        harness.node.seed_signatures(PEER, 2);
        harness.sync().await.unwrap();
        assert_eq!(harness.records().len(), 1, "the newest of the two is served");
        harness.drain();

        harness.node.prepend_signatures(PEER, 1);
        let progress = harness.sync().await.unwrap();
        assert_eq!(harness.records().len(), 1, "a transaction that arrived later");
        assert!(!progress.is_history_complete, "one transaction is still unread");
        harness.drain();

        harness.node.archive_answers(Answer::raw(TX_NATIVE_TRANSFER));
        harness.clock.advance(Duration::from_secs(60));
        harness.sync().await.unwrap();
        assert_eq!(harness.records().len(), 1, "the archive had it");
        assert!(harness.sync().await.unwrap().is_history_complete, "and nothing below it");
        assert_eq!(harness.node.archive_listed(), ["sig00001"], "only the gap");
    }
}

mod budget {
    use std::collections::BTreeSet;
    use std::iter;
    use std::slice::from_ref;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use jelly_core::{
        Clock as _, CursorScope, CursorStore as _, ScanStream, WatchedAddress,
        test_util::{FakeClock, FakeEventSink, MemoryCursorStore, balances, records},
    };
    use jelly_solana::{Answered, BroadcastReply, RpcCall, SolanaAdapter, SolanaError, SolanaNode};
    use solana_pubkey::Pubkey;
    use tokio::sync::Notify;
    use tokio::task::yield_now;
    use tokio::time::sleep;

    use super::*;
    use crate::common::FakeNode;

    #[derive(Debug)]
    struct SlowNode {
        inner: Arc<FakeNode>,
        clock: Arc<FakeClock>,
        delay: Duration,
        is_slow: fn(Method) -> bool,
    }

    impl SlowNode {
        async fn wait_for(&self, calls: &[RpcCall]) {
            for _ in calls.iter().filter(|call| (self.is_slow)(call.method())) {
                sleep(self.delay).await;
                self.clock.advance(self.delay);
            }
        }
    }

    #[async_trait]
    impl SolanaNode for SlowNode {
        async fn call(&self, call: &RpcCall) -> Result<Answered, SolanaError> {
            self.wait_for(from_ref(call)).await;
            self.inner.call(call).await
        }

        async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
            self.wait_for(calls).await;
            self.inner.batch(calls).await
        }

        async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
            self.wait_for(calls).await;
            self.inner.archive(calls).await
        }

        async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, SolanaError> {
            self.inner.broadcast(call).await
        }
    }

    fn slow_adapter(signatures: usize) -> (SolanaAdapter, Arc<FakeClock>, Arc<MemoryCursorStore>) {
        let node = FakeNode::new();
        node.quiet();
        node.seed_signatures(OWNER, signatures);
        node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        let is_slow = |method| method == Method::GetTransaction;
        adapter_over(node, SolanaConfig::default(), Duration::from_secs(1), is_slow)
    }

    fn adapter_over(
        inner: Arc<FakeNode>,
        config: SolanaConfig,
        delay: Duration,
        is_slow: fn(Method) -> bool,
    ) -> (SolanaAdapter, Arc<FakeClock>, Arc<MemoryCursorStore>) {
        let clock = Arc::new(FakeClock::default());
        let cursors = Arc::new(MemoryCursorStore::new());
        let slow = Arc::new(SlowNode { inner, clock: Arc::clone(&clock), delay, is_slow });
        let adapter = SolanaAdapter::builder(
            slow,
            Arc::<MemoryCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&clock),
        )
        .config(config)
        .build();
        (adapter, clock, cursors)
    }

    fn crowd(count: u8) -> Vec<WatchedAddress> {
        let one =
            |id: u8| watched(100 + i64::from(id), &Pubkey::new_from_array([id; 32]).to_string());
        (1..=count).map(one).collect()
    }

    /// At the pace the pool keeps with one endpoint, 200 ms a call, and the engine's budget for a pass.
    /// The endpoint refuses batches, so the balances of one address cost thirteen calls.
    #[tokio::test(start_paused = true)]
    async fn bug_a_wallet_of_sixty_addresses_settles_payments_and_reads_histories_without_batches()
    {
        let node = FakeNode::new();
        node.priced();
        for entry in crowd(58) {
            for token in common::SOLANA_TOKEN_IDS {
                let account = token_account_address(entry.address.value(), token);
                node.at(Method::GetAccountInfo, &account, Answer::ok(&common::missing_account()));
            }
        }
        node.seed_signatures(PEER, 1);
        node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        let pace = Duration::from_millis(200);
        let (adapter, clock, _) =
            adapter_over(Arc::clone(&node), SolanaConfig::default(), pace, |_| true);
        let mut wallet = crowd(58);
        wallet.extend([watched(9, PEER), watched(7, OWNER)]);
        adapter.set_watch_set(&wallet).await.unwrap();
        let unsigned = adapter.build_tx(&common::request(PEER, native(), 1_000)).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[common::owner_key()]).unwrap();
        node.always(Method::SendTransaction, Answer::ok(&json!(signed.txid.value())));
        adapter.broadcast(&signed).await.unwrap();
        let landed = common::statuses(&[Some((common::SLOT, "finalized", false))]);
        node.always(Method::GetSignatureStatuses, Answer::ok(&landed));
        node.forget_calls();

        let events = FakeEventSink::new();
        let mut shown = BTreeSet::new();
        let mut recorded = BTreeSet::new();
        for pass in 1..=6 {
            let deadline = clock.deadline_in(Duration::from_secs(120));
            let progress = adapter.sync(deadline, &events).await.expect("a pass");
            let seen = events.drain();
            shown.extend(balances(&seen).into_iter().map(|(address_id, ..)| address_id));
            recorded.extend(records(&seen).into_iter().map(|record| record.txid));
            if pass == 1 {
                let calls = node.calls();
                let first = |method| calls.iter().position(|call| call.method == method);
                assert!(first(Method::GetSignatureStatuses) < first(Method::GetAccountInfo));
                assert!(recorded.contains(&signed.txid), "the payment settles");
                assert_eq!(adapter.in_flight(), 0);
                assert!(!progress.is_history_complete, "most addresses are still to be read");
            }
            assert!(node.count(Method::GetSignaturesForAddress) > 0, "pass {pass} lists none");
            if progress.is_history_complete {
                break;
            }
            clock.advance(Duration::from_secs(8));
        }
        assert_eq!(shown.len(), wallet.len(), "every balance");
        let listed = node.first_params(Method::GetSignaturesForAddress);
        for entry in &wallet {
            assert!(listed.iter().any(|address| address == entry.address.value()), "{entry:?}");
        }
        assert_eq!(recorded.len(), 2, "the payment and the one history there is: {recorded:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_account_whose_balance_no_pass_has_read_yet_does_not_count_as_closed() {
        let cursors = Arc::new(MemoryCursorStore::new());
        let before = Harness::over(SolanaConfig::default(), Arc::clone(&cursors));
        before.node.priced();
        common::stock_usdc(&before.node, 50_000_000, false);
        before.watch_owner().await.unwrap();
        before.sync().await.unwrap();
        let stored = async || {
            let scan = cursors.load_scan(CursorScope::Address(7), ScanStream::SolanaSignatures);
            let blob = scan.await.unwrap().expect("a stored scan");
            blob.with_bytes(|bytes| String::from_utf8(bytes.to_vec())).unwrap()
        };
        assert!(stored().await.contains(r#""open""#), "{}", stored().await);

        let node = Arc::clone(&before.node);
        node.always(Method::GetAccountInfo, Answer::ok(&common::missing_account()));
        let clock = Arc::new(FakeClock::default());
        let delay = Duration::from_millis(200);
        let slow = SlowNode { inner: node, clock: Arc::clone(&clock), delay, is_slow: |_| true };
        let store = Arc::<MemoryCursorStore>::clone(&cursors);
        let adapter =
            SolanaAdapter::builder(Arc::new(slow), store, Arc::<FakeClock>::clone(&clock)).build();
        let mut wallet = crowd(20);
        wallet.push(watched(7, OWNER));
        adapter.set_watch_set(&wallet).await.unwrap();
        let events = FakeEventSink::new();
        adapter.sync(clock.deadline_in(Duration::from_secs(60)), &events).await.unwrap();
        let shown = balances(&events.drain());
        assert!(shown.iter().all(|(address_id, ..)| *address_id != 7), "the pass ends before it");
        assert!(stored().await.contains(r#""open""#), "{}", stored().await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pass_whose_deadline_falls_during_a_fetch_returns_the_walk_it_made() {
        // The sixty-first fetch is next at the first deadline and in flight at the second.
        for budget_millis in [60_000, 60_500] {
            let (adapter, clock, cursors) = slow_adapter(400);
            adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
            let events = FakeEventSink::new();

            let deadline = clock.deadline_in(Duration::from_millis(budget_millis));
            let progress = adapter
                .sync(deadline, &events)
                .await
                .expect("a pass that ran out of time stops with what it has");
            assert!(!progress.is_history_complete, "the history is not covered yet");
            assert!(cursors.advance_count() > 0, "the walk the pass made is kept for the next one");
        }
    }

    #[tokio::test]
    async fn bug_a_pass_a_failed_read_cuts_short_keeps_the_walk_it_made() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 4);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.node.at(Method::GetTransaction, "sig00003", Answer::Unreachable);
        harness.watch_owner().await.unwrap();
        for _ in 0..2 {
            let _outcome = harness.sync().await;
        }
        let fetched = harness.node.first_params(Method::GetTransaction);
        assert_eq!(
            fetched,
            ["sig00000", "sig00001", "sig00002", "sig00003", "sig00003"],
            "the second pass asks only for the transaction the first could not read"
        );
    }

    #[tokio::test]
    async fn bug_a_transaction_that_cannot_be_read_holds_back_no_other_address() {
        let cases: [(&[&str], &[&str]); 2] = [
            (&["new00000"], &["new00000", "sig00000", "sig00001", "sig00002"]),
            (&["new00000", "sig00001"], &["new00000", "sig00000", "sig00001"]),
        ];
        for (unreadable, expected) in cases {
            let harness = Harness::with(paged());
            harness.node.quiet();
            harness.node.seed_signatures(OWNER, 3).prepend_signatures(PEER, 3);
            harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
            for signature in unreadable {
                let answer = Answer::refused(-32015, "Transaction version (2) is not supported");
                harness.node.at(Method::GetTransaction, signature, answer);
            }
            harness.watch(&[watched(7, OWNER), watched(9, PEER)]).await.unwrap();
            harness.sync().await.expect_err("a history is not read");
            let fetched = harness.node.first_params(Method::GetTransaction);
            assert_eq!(fetched, expected, "a second walk's failure may be an outage");
        }
    }

    #[tokio::test]
    async fn bug_a_rate_limit_partway_through_a_history_keeps_the_pages_already_read() {
        let harness = Harness::with(paged());
        harness.node.quiet();
        harness.node.seed_signatures(PEER, 5);
        harness.node.limit_to_one_page(PEER);
        harness.node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        harness.watch(&[watched(9, PEER)]).await.unwrap();
        for _ in 0..3 {
            let _outcome = harness.sync().await;
        }
        let records = harness.records();
        assert!(
            records.iter().any(|record| record.txid.value() == "sig00000"),
            "every pass read the first page, but none recorded its payments: {records:?}"
        );
    }

    /// The official endpoint allows 50 calls of `getAccountInfo` in ten seconds.
    #[tokio::test]
    async fn bug_balances_read_before_a_refused_batch_are_still_reported() {
        let max_batch = u32::try_from(ACCOUNTS_PER_OWNER).unwrap();
        let harness = Harness::with(SolanaConfig { max_batch, ..SolanaConfig::default() });
        harness.node.quiet();
        harness.node.at(Method::GetAccountInfo, PEER, Answer::Unreachable);
        harness.watch(&[watched(7, OWNER), watched(8, PEER)]).await.unwrap();
        let _outcome = harness.sync().await;
        let balances = harness.balances();
        assert!(
            balances.contains(&(7, native(), Amount::from(common::BALANCE_LAMPORTS))),
            "the first address's balances were read before the second's were refused: {balances:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_wallet_with_thirty_addresses_still_records_its_history_one_call_at_a_time() {
        /// How far apart `jelly_net` spaces the calls to one endpoint.
        const CALL_INTERVAL: Duration = Duration::from_millis(200);
        /// The engine's budget for a pass.
        const PASS_BUDGET: Duration = Duration::from_secs(120);
        let node = FakeNode::new();
        node.quiet();
        node.always(Method::GetAccountInfo, Answer::ok(&common::missing_account()));
        node.seed_signatures(PEER, 1);
        node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        let (adapter, clock, _) =
            adapter_over(node, SolanaConfig::default(), CALL_INTERVAL, |_| true);
        let others = (2..=30u8)
            .map(|seed| watched(i64::from(seed), &Pubkey::new_from_array([seed; 32]).to_string()));
        let addresses: Vec<_> = iter::once(watched(1, PEER)).chain(others).collect();
        adapter.set_watch_set(&addresses).await.unwrap();

        let events = FakeEventSink::new();
        for _ in 0..5 {
            let _outcome = adapter.sync(clock.deadline_in(PASS_BUDGET), &events).await;
        }
        assert!(
            !events.records().is_empty(),
            "a payment on the first address's first page is recorded within five whole passes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bug_an_endpoint_too_slow_to_list_every_account_in_a_pass_gets_to_the_last_one() {
        let node = FakeNode::new();
        node.quiet();
        node.seed_signatures(PEER, 1);
        node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        let config = SolanaConfig { max_batch: 1, ..SolanaConfig::default() };
        let is_slow = |method| method == Method::GetSignaturesForAddress;
        let (adapter, clock, _) = adapter_over(node, config, Duration::from_secs(20), is_slow);
        let addresses = [watched(7, OWNER), watched(8, RECORDED), watched(9, PEER)];
        adapter.set_watch_set(&addresses).await.unwrap();

        let events = FakeEventSink::new();
        let mut is_complete = false;
        for _ in 0..3 * ACCOUNTS_PER_OWNER {
            let deadline = clock.deadline_in(Duration::from_secs(60));
            is_complete = adapter.sync(deadline, &events).await.unwrap().is_history_complete;
        }
        assert!(!events.records().is_empty(), "no pass asked about the last address");
        assert!(is_complete, "every account was read, though not all by one pass");
    }

    /// Two pages fit in a pass, and every account has one of its own.
    #[tokio::test(start_paused = true)]
    async fn bug_a_long_history_on_a_slow_endpoint_is_read_without_holding_up_the_others() {
        let node = FakeNode::new();
        node.quiet();
        node.seed_signatures(OWNER, 9).prepend_signatures(PEER, 1);
        node.always(Method::GetTransaction, Answer::raw(TX_NATIVE_TRANSFER));
        let config = SolanaConfig { max_batch: 1, signature_page_size: 2, ..paged() };
        let is_slow = |method| method == Method::GetSignaturesForAddress;
        let (adapter, clock, _) =
            adapter_over(Arc::clone(&node), config, Duration::from_secs(20), is_slow);
        adapter.set_watch_set(&[watched(7, OWNER), watched(9, PEER)]).await.unwrap();

        let events = FakeEventSink::new();
        let mut is_complete = false;
        for _ in 0..8 * ACCOUNTS_PER_OWNER {
            let deadline = clock.deadline_in(Duration::from_secs(60));
            is_complete = adapter.sync(deadline, &events).await.unwrap().is_history_complete;
        }
        let read = node.first_params(Method::GetTransaction);
        assert!(read.contains(&String::from("sig00008")), "{read:?}");
        assert!(read.iter().take(5).any(|signature| signature == "new00000"), "{read:?}");
        assert!(is_complete);
    }

    #[tokio::test]
    async fn a_deadline_that_has_already_passed_stops_after_the_balances() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.node.seed_signatures(OWNER, 4);
        harness.watch_owner().await.unwrap();
        harness.node.forget_calls();
        harness.adapter.sync(Deadline::EXPIRED, &harness.events).await.unwrap();
        assert_eq!(harness.node.count(Method::GetSignaturesForAddress), 0);
        assert!(!harness.balances().is_empty(), "the balance sheet is still reported");
    }

    #[tokio::test]
    async fn a_read_no_endpoint_could_answer_fails_the_pass() {
        let harness = Harness::new();
        harness.node.quiet();
        harness.node.at(Method::GetAccountInfo, OWNER, Answer::Unreachable);
        harness.watch_owner().await.unwrap();
        let error = harness.sync().await.unwrap_err();
        assert!(matches!(error, ChainError::EndpointsDown { .. }), "{error}");
    }

    /// Holds the first balance read until released, so a test can inspect a pass midway.
    #[derive(Debug)]
    struct HeldBalances {
        inner: Arc<FakeNode>,
        is_armed: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    #[async_trait]
    impl SolanaNode for HeldBalances {
        async fn call(&self, call: &RpcCall) -> Result<Answered, SolanaError> {
            self.inner.call(call).await
        }

        async fn batch(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
            let is_balance_read =
                calls.first().is_some_and(|call| call.method() == Method::GetAccountInfo);
            if is_balance_read && self.is_armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.batch(calls).await
        }

        async fn archive(&self, calls: &[RpcCall]) -> Result<Answered, SolanaError> {
            self.inner.archive(calls).await
        }

        async fn broadcast(&self, call: &RpcCall) -> Result<BroadcastReply, SolanaError> {
            self.inner.broadcast(call).await
        }
    }

    #[tokio::test]
    async fn a_second_pass_waits_for_the_first_to_finish_before_it_starts() {
        let node = FakeNode::new();
        node.quiet();
        let held = Arc::new(HeldBalances {
            inner: Arc::clone(&node),
            is_armed: AtomicBool::new(true),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let clock = Arc::new(FakeClock::default());
        let adapter = SolanaAdapter::builder(
            Arc::<HeldBalances>::clone(&held),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
        )
        .build();
        adapter.set_watch_set(&[watched(7, OWNER)]).await.unwrap();
        let events = FakeEventSink::new();
        let deadline = clock.deadline_in(Duration::from_secs(60));

        let observe = async {
            held.entered.notified().await;
            yield_now().await;
            let tips_while_held = node.count(Method::GetEpochInfo);
            held.release.notify_one();
            tips_while_held
        };
        let (first, second, tips_while_held) =
            tokio::join!(adapter.sync(deadline, &events), adapter.sync(deadline, &events), observe);
        first.unwrap();
        second.unwrap();
        assert_eq!(tips_while_held, 1, "the second pass started while the first was running");
        assert_eq!(node.count(Method::GetEpochInfo), 2, "each call still runs a pass of its own");
    }
}
