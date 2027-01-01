use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, FeeSelection, TokenId, TxWarningKind,
    test_util::{MemoryCursorStore, assert_refused},
};
use jelly_tron::{
    Answered, Request, Route, TronAdapter, TronError, TronNode,
    test_util::{OWNER, RECIPIENT, USDT},
};
use tokio::task::yield_now;

use crate::common::{
    Answer, FRESH, FakeNode, Harness, TRX, USDT_ASSET, USDT_ORIGIN, account, base, clock_at_head,
    detail, fixture, funded, raw_data_hex, ready, request, send_max, warned, watched,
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
async fn a_recipient_that_cannot_use_what_it_gets_is_warned_about() {
    const CONTRACT: &str = r#"{"address":"41","type":"Contract"}"#;
    for (asset, recipient, account, warning) in [
        (TRX, USDT, CONTRACT, "This recipient is a token contract."),
        (USDT_ASSET, USDT, CONTRACT, "This recipient is a token contract."),
        (TRX, FRESH, CONTRACT, "This recipient is a smart contract."),
        (USDT_ASSET, FRESH, "{}", "does not activate"),
    ] {
        let fake =
            funded(100_000_000).on_matching(Route::Account, recipient, Answer::body(account));
        let harness = ready(&fake).await;
        let unsigned =
            harness.adapter.build_tx(&request(asset, recipient, 1_000_000)).await.unwrap();
        let [shown] = unsigned.preview.warnings.try_into().expect("one warning");
        assert!(shown.message.contains(warning), "{shown:?}");
    }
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
async fn bug_a_token_transfer_needs_no_more_trx_than_it_burns() {
    let harness = ready(&funded(13_026_599)).await;
    let error = harness
        .adapter
        .build_tx(&request(USDT_ASSET, RECIPIENT, 1_000_000))
        .await
        .expect_err("one sun short of the burn");
    let ChainError::InsufficientFunds { asset, needed, available } = error else {
        panic!("a burn the balance cannot cover is an insufficient-funds refusal");
    };
    assert_eq!(asset, TRX);
    assert_eq!(needed, Amount::from_base_units(13_026_600));
    assert_eq!(available, Amount::from_base_units(13_026_599));

    let harness = ready(&funded(13_026_600)).await;
    let unsigned =
        harness.adapter.build_tx(&request(USDT_ASSET, RECIPIENT, 1_000_000)).await.unwrap();
    assert_eq!(unsigned.preview.fee, Amount::from_base_units(13_026_600));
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

/// Answers a turn later, so requests sent together overlap.
#[derive(Debug)]
struct CountingNode {
    fake: Arc<FakeNode>,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
}

#[async_trait]
impl TronNode for CountingNode {
    async fn call(&self, request: &Request) -> Result<Answered, TronError> {
        let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(in_flight, Ordering::SeqCst);
        yield_now().await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.fake.call(request).await
    }

    async fn broadcast(
        &self,
        preferred: &Request,
        fallback: &Request,
    ) -> Result<Answered, TronError> {
        self.fake.broadcast(preferred, fallback).await
    }
}

#[tokio::test]
async fn a_quote_and_a_build_never_have_two_requests_in_flight() {
    let node = Arc::new(CountingNode {
        fake: funded(100_000_000),
        in_flight: AtomicUsize::new(0),
        most_in_flight: AtomicUsize::new(0),
    });
    let adapter = TronAdapter::new(
        Arc::<CountingNode>::clone(&node),
        Arc::new(MemoryCursorStore::new()),
        Arc::new(clock_at_head()),
        &[],
    );
    adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
    for asset in [TRX, USDT_ASSET] {
        let payment = request(asset, RECIPIENT, 1_000_000);
        adapter.quote_fee(&payment).await.unwrap();
        adapter.build_tx(&payment).await.unwrap();
    }
    assert_eq!(
        node.most_in_flight.load(Ordering::SeqCst),
        1,
        "once overlapping quotes fill an endpoint's slots, another host learns the addresses"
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

#[tokio::test]
async fn bug_a_send_names_a_block_that_an_endpoint_a_little_behind_has_too() {
    const NINETEEN_BACK: (&str, u64) = ("a63e 1122334455667788", 1_786_585_749_000);
    const HEAD: (&str, u64) = ("a651 af7c721ebc0c55d8", 1_786_585_806_000);
    let numbered = |number: u64, millis: u64| {
        Answer::body(&format!(
            r#"{{"blockID":"000000000515a63e1122334455667788{}",
                "block_header":{{"raw_data":{{"number":{number},"timestamp":{millis}}}}}}}"#,
            "00".repeat(16)
        ))
    };
    for (answer, (reference, millis)) in [
        (numbered(85_304_894, NINETEEN_BACK.1), NINETEEN_BACK),
        (numbered(85_304_894, HEAD.1 + 3_600_000), HEAD),
        (numbered(85_304_000, NINETEEN_BACK.1), HEAD),
        (Answer::body("{}"), HEAD),
        (Answer::Transport, HEAD),
    ] {
        let fake = funded(100_000_000).on_matching(Route::NowBlock, r#""85304894""#, answer);
        let harness = ready(&fake).await;
        let payment = request(TRX, RECIPIENT, 1_000_000);
        harness.adapter.quote_fee(&payment).await.unwrap();
        assert_eq!(fake.count(Route::NowBlock), 1, "a quote is never signed");

        let unsigned = harness.adapter.build_tx(&payment).await.unwrap();
        assert_eq!(detail(&unsigned.preview.details, "Reference block"), Some(reference));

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
        let expiration = [vec![0x40], varint(millis + 600_000)].concat();
        assert_eq!(raw_data[14..14 + expiration.len()], expiration, "ten minutes from the block");
        let timestamp = [vec![0x70], varint(millis)].concat();
        assert!(raw_data.ends_with(&timestamp), "dated like the block it names");
    }
}

#[tokio::test]
async fn bug_a_node_hours_off_is_refused_instead_of_dating_a_send_wrong() {
    let harness = ready(&funded(100_000_000)).await;
    let head_millis = 1_786_585_806_000;
    for now_millis in [head_millis + 6 * 3_600_000, head_millis - 23 * 3_600_000] {
        harness.clock.set_unix_millis(now_millis);
        let built = harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await;
        assert!(
            matches!(built, Err(ChainError::InvalidInput { .. })),
            "a ten-minute window counted from that head is over before it is signed, or lasts a \
             day: {built:?}"
        );
    }
}
