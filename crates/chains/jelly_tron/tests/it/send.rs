use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, FeeSelection, TokenId, TxWarningKind,
    test_util::assert_refused,
};
use jelly_tron::{
    Route,
    test_util::{OWNER, OWNER_KEY, RECIPIENT, USDT, raw_data_hex},
};

use crate::common::{
    Answer, FRESH, FakeNode, Harness, TRX, USDT_ASSET, USDT_ORIGIN, account, base, detail, fixture,
    funded, head_after, key_material, quiet_history, ready, request, send_max, set_clock_after,
    warned,
};

#[tokio::test]
async fn a_trx_preview_describes_the_bytes_that_were_built() {
    let harness = ready(&funded(100_000_000)).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();

    assert_eq!(unsigned.chain(), ChainId::Tron);
    assert_eq!(unsigned.preview.asset, TRX);
    assert_eq!(unsigned.preview.from, [OWNER]);
    assert_eq!(unsigned.preview.to, RECIPIENT);
    assert_eq!(unsigned.preview.amount, Amount::from_base_units(1_000_000));
    assert_eq!(unsigned.preview.fee, Amount::ZERO);

    let rows = &unsigned.preview.details;
    assert_eq!(detail(rows, "Contract").unwrap(), "TRX transfer");
    assert!(detail(rows, "Expires").unwrap().contains("10 minutes"));
    assert!(detail(rows, "Bandwidth").unwrap().contains("points"));
    assert!(detail(rows, "Prices").unwrap().contains("reported by the node"));
    assert!(detail(rows, "Fee limit").is_none(), "a native transfer has no fee limit");
    assert_eq!(unsigned.preview.warnings, [], "it is an ordinary payment");
}

#[tokio::test]
async fn a_token_preview_shows_the_contract_and_the_call_data() {
    let harness = ready(&funded(100_000_000)).await;
    let unsigned =
        harness.adapter.build_tx(&request(USDT_ASSET, RECIPIENT, 5_000_000)).await.unwrap();

    assert_eq!(unsigned.preview.asset, USDT_ASSET);
    assert_eq!(unsigned.preview.amount, Amount::from_base_units(5_000_000));
    assert_eq!(unsigned.preview.fee, Amount::from_base_units(13_026_600));

    let rows = &unsigned.preview.details;
    assert_eq!(detail(rows, "Token contract").unwrap(), USDT);
    assert_eq!(detail(rows, "Call data bytes").unwrap(), "68", "a selector and two argument words");
    assert!(detail(rows, "Contract surcharge").unwrap().ends_with("can rise before it confirms"));
    assert_eq!(unsigned.preview.warnings, [], "it is an ordinary payment");
}

#[tokio::test]
async fn a_token_sent_to_an_address_without_an_account_says_that_it_needs_trx() {
    let fake = funded(100_000_000).on_matching(Route::Account, FRESH, Answer::body("{}"));
    let harness = ready(&fake).await;
    let request = request(USDT_ASSET, FRESH, 1_000_000);
    let quoted = fake.count(Route::Account);
    harness.adapter.quote_fee(&request).await.unwrap();
    assert_eq!(fake.count(Route::Account), quoted + 1, "a quote reads only the sender");
    let warnings = harness.adapter.build_tx(&request).await.unwrap().preview.warnings;
    let [ref note] = warnings[..] else { panic!("{warnings:?}") };
    assert_eq!(note.kind, TxWarningKind::Note);
    assert!(note.message.contains("does not activate"), "{}", note.message);
}

#[tokio::test]
async fn bug_a_send_to_a_contract_warns_that_the_funds_can_be_lost() {
    const TOKEN: &str = "This recipient is a token contract. Funds sent here may be unrecoverable.";
    const CONTRACT: &str = "This recipient is a smart contract. TRX sent straight to it may be \
                            unrecoverable.";
    // java-tron's `AccountType`, which leaves out its default.
    let account_of = |kind: &str| {
        Answer::body(&format!(r#"{{"address":"{FRESH}","balance":1,"create_time":1{kind}}}"#))
    };
    for (asset, recipient, kind, warning) in [
        (TRX, USDT, r#","type":"Contract""#, Some(TOKEN)),
        (USDT_ASSET, USDT, "", Some(TOKEN)),
        (TRX, FRESH, r#","type":"Contract""#, Some(CONTRACT)),
        (TRX, FRESH, r#","type":"AssetIssue""#, None),
        (TRX, FRESH, "", None),
        (USDT_ASSET, FRESH, "", None),
    ] {
        let fake = funded(100_000_000).on_matching(Route::Account, recipient, account_of(kind));
        let harness = ready(&fake).await;
        let unsigned =
            harness.adapter.build_tx(&request(asset, recipient, 1_000_000)).await.unwrap();
        let warnings = unsigned.preview.warnings;
        let shown: Vec<&str> = warnings
            .iter()
            .map(|warning| warning.message.as_str())
            .filter(|message| message.contains("unrecoverable"))
            .collect();
        assert_eq!(shown, Vec::from_iter(warning), "{asset:?} to {recipient}{kind}");
    }
}

#[tokio::test]
async fn bug_a_send_built_while_an_earlier_one_can_still_land_warns_about_it() {
    let fake = quiet_history(&funded(100_000_000)).on(Route::BroadcastHex, Answer::Lost);
    let harness = ready(&fake).await;
    let everything = send_max(USDT_ASSET, RECIPIENT);
    let is_warned = async || {
        let unsigned = harness.adapter.build_tx(&everything).await.unwrap();
        let warnings = unsigned.preview.warnings;
        let count = warnings.iter().filter(|warning| warning.message.contains("earlier")).count();
        count == 1
    };
    let first = harness.adapter.build_tx(&everything).await.unwrap();
    let signed = harness.adapter.sign_tx(&first, &[key_material(OWNER_KEY)]).unwrap();
    assert!(!is_warned().await, "one that was never sent takes nothing");

    harness.adapter.broadcast(&signed).await.expect_err("nobody knows whether it arrived");
    assert!(is_warned().await, "the balance reads the same, and the first can still land");

    fake.always(Route::NowBlock, head_after(601));
    set_clock_after(&harness.clock, 601);
    assert!(!is_warned().await, "it can no longer land");
}

#[tokio::test]
async fn a_fresh_recipient_raises_the_activation_warning_and_its_charge() {
    let fake = funded(100_000_000).on_matching(Route::Account, FRESH, Answer::body("{}"));
    let harness = ready(&fake).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, FRESH, 1_000_000)).await.unwrap();

    assert!(warned(&unsigned.preview, TxWarningKind::AccountActivation));
    assert_eq!(unsigned.preview.fee, Amount::from_base_units(1_100_000));
}

#[tokio::test]
async fn send_max_for_a_token_sends_the_whole_token_balance() {
    let harness = ready(&funded(100_000_000)).await;
    let unsigned = harness.adapter.build_tx(&send_max(USDT_ASSET, RECIPIENT)).await.unwrap();
    // constant_balance_of.json reports 0x71e934ebe base units.
    assert_eq!(unsigned.preview.amount, Amount::from_base_units(30_577_741_502));
}

#[tokio::test]
async fn a_balance_below_the_request_is_refused() {
    let harness = ready(&funded(100_000_000)).await;
    let error = harness
        .adapter
        .build_tx(&request(TRX, RECIPIENT, 200_000_000))
        .await
        .expect_err("100 TRX cannot send 200");
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error:?}");
}

#[tokio::test]
async fn a_token_transfer_with_no_trx_to_burn_is_refused() {
    let harness = ready(&funded(0)).await;
    let error = harness
        .adapter
        .build_tx(&request(USDT_ASSET, RECIPIENT, 1_000_000))
        .await
        .expect_err("the energy has to be paid in TRX");
    let ChainError::InsufficientFunds { asset, .. } = error else {
        panic!("a token transfer that cannot pay its energy is an insufficient-funds refusal");
    };
    assert_eq!(asset, TRX, "the shortfall is in TRX, not in the token");
}

#[tokio::test]
async fn a_token_transfer_needs_the_trx_its_padded_energy_burns_not_just_the_point_burn() {
    let harness = ready(&funded(14_000_000)).await;
    let error = harness
        .adapter
        .build_tx(&request(USDT_ASSET, RECIPIENT, 1_000_000))
        .await
        .expect_err("enough for the measurement, not for the margin");
    let ChainError::InsufficientFunds { asset, needed, available } = error else {
        panic!("a padded burn the balance cannot cover is an insufficient-funds refusal");
    };
    assert_eq!(asset, TRX);
    assert_eq!(needed, Amount::from_base_units(15_632_300));
    assert_eq!(available, Amount::from_base_units(14_000_000));

    let harness = ready(&funded(15_632_300)).await;
    let unsigned =
        harness.adapter.build_tx(&request(USDT_ASSET, RECIPIENT, 1_000_000)).await.unwrap();
    assert_eq!(
        unsigned.preview.fee,
        Amount::from_base_units(13_026_600),
        "the fee shown is still what the measurement burns"
    );
}

#[tokio::test]
async fn a_token_transfer_above_the_token_balance_is_refused_in_the_token() {
    let harness = ready(&funded(100_000_000)).await;
    let error = harness
        .adapter
        .build_tx(&request(USDT_ASSET, RECIPIENT, 99_999_999_999))
        .await
        .expect_err("above the holding");
    let ChainError::InsufficientFunds { asset, available, .. } = error else {
        panic!("an amount above the holding is an insufficient-funds refusal");
    };
    assert_eq!(asset, USDT_ASSET);
    assert_eq!(available, Amount::from_base_units(30_577_741_502));
}

#[tokio::test]
async fn an_amount_of_zero_is_refused_whichever_asset_it_is() {
    let harness = ready(&funded(100_000_000)).await;
    for asset in [TRX, USDT_ASSET] {
        let error =
            harness.adapter.build_tx(&request(asset, RECIPIENT, 0)).await.expect_err("zero");
        assert!(matches!(error, ChainError::InvalidInput { .. }), "{error:?}");
    }
}

#[tokio::test]
async fn a_fee_selection_from_another_chain_is_refused() {
    let harness = ready(&funded(100_000_000)).await;
    let mut elsewhere = request(TRX, RECIPIENT, 1_000_000);
    elsewhere.fee = FeeSelection::Rate { rate: String::from("5") };
    let error = harness.adapter.build_tx(&elsewhere).await.expect_err("not a tron selection");
    assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
}

#[tokio::test]
async fn an_asset_from_another_chain_is_refused() {
    let harness = ready(&funded(100_000_000)).await;
    for asset in [AssetId::Token(TokenId::UsdtErc20.into()), AssetId::Native(ChainId::Ethereum)] {
        let error = harness
            .adapter
            .build_tx(&request(asset, RECIPIENT, 1))
            .await
            .expect_err("not a tron asset");
        assert!(matches!(error, ChainError::Unsupported(_)), "{error:?}");
    }
}

#[tokio::test]
async fn an_address_the_engine_has_not_pushed_cannot_spend() {
    let harness = Harness::new(&funded(100_000_000));
    let error = harness
        .adapter
        .build_tx(&request(TRX, RECIPIENT, 1))
        .await
        .expect_err("the watch set is empty");
    assert!(error.to_string().contains("no longer available in this wallet"), "{error}");
}

#[tokio::test]
async fn a_recipient_that_is_not_a_tron_address_is_refused_before_a_block_is_read() {
    let harness = ready(&funded(100_000_000)).await;
    harness.fake.forget_calls();
    let error = harness
        .adapter
        .build_tx(&request(TRX, "0x9d8a62f656a8d1615c1294fd71e9cfb3e4855a4f", 1))
        .await
        .expect_err("a bare twenty byte address");
    assert!(matches!(error, ChainError::InvalidAddress(_)), "{error:?}");
    assert_eq!(harness.fake.count(Route::NowBlock), 0, "no build starts for a bad recipient");
}

#[tokio::test]
async fn the_governance_parameters_are_read_once_per_reuse_window() {
    let harness = ready(&funded(100_000_000)).await;
    for _ in 0..3u8 {
        harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    }
    assert_eq!(
        harness.fake.count(Route::ChainParameters),
        1,
        "the prices are per network, not per quote"
    );
}

#[tokio::test]
async fn a_token_contracts_terms_are_read_once_and_its_deployers_energy_every_time() {
    let harness = ready(&funded(100_000_000)).await;
    for _ in 0..3u8 {
        harness.adapter.build_tx(&request(USDT_ASSET, RECIPIENT, 5_000_000)).await.unwrap();
    }
    assert_eq!(harness.fake.count(Route::Contract), 1);
    let deployer_reads = harness
        .fake
        .calls()
        .iter()
        .filter(|call| {
            call.route == Route::AccountResource
                && call.body.as_deref().is_some_and(|body| body.contains(USDT_ORIGIN))
        })
        .count();
    assert_eq!(deployer_reads, 3, "the deployer's energy changes with every call to it");
}

#[tokio::test]
async fn a_quote_says_when_it_is_running_on_the_compiled_figures() {
    let fake = funded(100_000_000)
        .always(Route::ChainParameters, Answer::body(r#"{"chainParameter":[]}"#));
    let harness = ready(&fake).await;
    let unsigned = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    assert!(detail(&unsigned.preview.details, "Prices").unwrap().contains("Jelly's defaults"));
    assert!(warned(&unsigned.preview, TxWarningKind::Estimated));
}

#[tokio::test]
async fn a_trx_transfer_to_the_sending_address_is_refused_before_anything_is_signed() {
    let harness = ready(&funded(100_000_000)).await;
    let built = harness
        .adapter
        .build_tx(&request(TRX, OWNER, 1_000_000))
        .await
        .map(|unsigned| (unsigned.preview.to, unsigned.preview.fee));
    assert!(
        matches!(built, Err(ChainError::InvalidInput { .. })),
        "a TRX transfer from {OWNER} to itself is refused as invalid input before anything is \
         signed, because the network always refuses it: {built:?}"
    );
}

#[tokio::test]
async fn bug_a_token_transfer_the_contract_reverts_is_refused_with_a_reason_to_act_on() {
    const NOT_RUN: &str = r#"{"result":{"code":"OTHER_ERROR","message":"6f7574206f662074696d65"}}"#;
    for (measured, is_the_contracts_answer) in
        [(fixture!("constant_reverted"), true), (NOT_RUN, false)]
    {
        let fake = FakeNode::new();
        let fake = base(&fake)
            .on_matching(Route::Account, OWNER, account(OWNER, 100_000_000))
            .on_matching(Route::Account, RECIPIENT, account(RECIPIENT, 1))
            .on_matching(
                Route::ConstantContract,
                "balanceOf(address)",
                Answer::body(fixture!("constant_balance_of")),
            )
            .on_matching(
                Route::ConstantContract,
                "transfer(address,uint256)",
                Answer::body(measured),
            );
        let harness = ready(&fake).await;
        let payment = request(USDT_ASSET, RECIPIENT, 5_000_000);
        let error = harness.adapter.build_tx(&payment).await.expect_err("the measurement failed");
        if is_the_contracts_answer {
            let text = "The network expects this transfer to fail, so Jelly will not send it. The \
                        token may be paused or may block one of the addresses.";
            assert_refused(&error, text);
        } else {
            assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
        }
    }
}

#[tokio::test]
async fn bug_a_send_its_key_can_no_longer_authorize_is_refused_before_anything_is_signed() {
    let shared = format!(
        r#"{{"address":"{OWNER}","balance":100000000,"create_time":1542274980000,
            "owner_permission":{{"permission_name":"owner","threshold":2,"keys":[
              {{"address":"{OWNER}","weight":1}},{{"address":"{RECIPIENT}","weight":1}}]}}}}"#
    );
    let fake = funded(100_000_000)
        .always(Route::Account, account(RECIPIENT, 5_000_000))
        .on_matching(Route::Account, OWNER, Answer::body(&shared));
    let harness = ready(&fake).await;
    let built = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await;
    assert!(
        matches!(built, Err(ChainError::InvalidInput { .. })),
        "the network refuses a transfer only this key signs, so none is built: {built:?}"
    );
}

/// The block 19 back is `85304894`, whose low 16 bits are `a63e`.
fn block_19_back(number: u64) -> Answer {
    Answer::body(&format!(
        r#"{{"blockID":"000000000515a63e1122334455667788{}",
            "block_header":{{"raw_data":{{"number":{number},"timestamp":1786585749000}}}}}}"#,
        "00".repeat(16)
    ))
}

#[tokio::test]
async fn bug_a_send_names_a_block_that_an_endpoint_a_little_behind_has_too() {
    for (answer, reference, last_millis) in [
        (block_19_back(85_304_894), "a63e 1122334455667788", 1_786_585_749_000_i64),
        (block_19_back(85_304_000), "a651 af7c721ebc0c55d8", 1_786_585_806_000),
        (Answer::body("{}"), "a651 af7c721ebc0c55d8", 1_786_585_806_000),
        (Answer::Transport, "a651 af7c721ebc0c55d8", 1_786_585_806_000),
    ] {
        let fake = funded(100_000_000).on_matching(Route::NowBlock, "id_or_num", answer);
        let harness = ready(&fake).await;
        let payment = request(TRX, RECIPIENT, 1_000_000);
        harness.adapter.quote_fee(&payment).await.unwrap();
        assert_eq!(fake.count(Route::NowBlock), 1, "a quote is never signed");

        let unsigned = harness.adapter.build_tx(&payment).await.unwrap();
        let asked = fake.last_body(Route::NowBlock).unwrap();
        assert!(asked.contains(r#""id_or_num":"85304894""#), "{asked}");
        let rows = &unsigned.preview.details;
        assert_eq!(detail(rows, "Reference block"), Some(reference));
        assert_eq!(detail(rows, "Expires"), Some("10 minutes after building"));

        // The expiration is field 8 of `raw_data` and the timestamp field 14, both varints.
        let raw_data = hex::decode(raw_data_hex(&unsigned)).unwrap();
        let varint = |mut value: u64| {
            let mut bytes = Vec::new();
            while value >= 0x80 {
                bytes.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
                value >>= 7;
            }
            bytes.push(u8::try_from(value).unwrap());
            bytes
        };
        let expiration = [vec![0x40], varint(1_786_586_406_000)].concat();
        assert_eq!(raw_data[14..14 + expiration.len()], expiration, "ten minutes from the head");
        let timestamp = [vec![0x70], varint(last_millis.unsigned_abs())].concat();
        assert!(raw_data.ends_with(&timestamp), "dated like the block it names");
    }
}

/// java-tron takes an expiration up to a day out, so such a head would keep a send alive as long.
#[tokio::test]
async fn bug_a_head_ahead_of_the_clock_is_no_block_to_build_a_send_on() {
    for (ahead_secs, is_built) in [(299, true), (301, false), (23 * 3_600, false)] {
        let fake = funded(100_000_000).always(Route::NowBlock, head_after(ahead_secs));
        let harness = ready(&fake).await;
        let built = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await;
        assert_eq!(built.is_ok(), is_built, "{ahead_secs}: {built:?}");
        assert!(matches!(built, Ok(_) | Err(ChainError::InvalidInput { .. })), "{built:?}");
    }
}

#[tokio::test]
async fn bug_a_node_hours_behind_is_refused_instead_of_dating_a_send_in_the_past() {
    let harness = ready(&funded(100_000_000)).await;
    let head_millis = 1_786_585_806_000;
    harness.clock.set_unix_millis(head_millis + 6 * 3_600_000);
    let built = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await;
    assert!(
        matches!(built, Err(ChainError::InvalidInput { .. })),
        "a ten-minute window counted from a six-hour-old head is over before it is signed: \
         {built:?}"
    );
}
