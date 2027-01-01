use jelly_core::{
    Amount, ChainAdapter as _, ChainError, FeeLevel, FeeSelection, SendAmount, TxRequest,
    TxWarningKind, test_util::assert_refused,
};
use jelly_xrp::ENTRY;

use super::common::{
    BUSY, LSF_DEPOSIT_AUTH, LSF_DISABLE_MASTER, LSF_REQUIRE_DEST_TAG, Node, RECIPIENT, request,
};

#[tokio::test]
async fn send_max_leaves_the_live_base_and_owner_reserve() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 10);
    assert_eq!(quote.max_amount.unwrap().base_units(), 8_600_000);
    let tx = adapter.build_tx(&request).await.unwrap();
    assert_eq!(tx.preview.amount, quote.max_amount.unwrap());
    assert!(
        tx.preview
            .details
            .iter()
            .any(|row| row.label == "Account reserve" && row.value == "1.4 XRP")
    );
}

#[tokio::test]
async fn a_custom_fee_is_paid_as_given_between_the_queue_minimum_and_the_ceiling() {
    let node = Node::new();
    node.state.lock().fee = String::from("12");
    let adapter = node.adapter().await;
    let mut request = request();
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 12);
    assert_eq!(quote.custom, Some(FeeSelection::Total { fee: Amount::from_base_units(12) }));
    let levels: Vec<(FeeLevel, u128)> =
        quote.levels.iter().map(|row| (row.level, row.fee.base_units())).collect();
    assert_eq!(levels, [(FeeLevel::Normal, 12)]);

    request.fee = FeeSelection::Total { fee: Amount::from_base_units(9) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The fee of 0.000009 XRP is below the network minimum of 0.00001 XRP.",
    );
    request.fee = FeeSelection::Total { fee: Amount::from_base_units(100_001) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The fee can be at most 0.1 XRP.",
    );

    request.fee = FeeSelection::Total { fee: Amount::from_base_units(10) };
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 10, "below the open ledger's cost it waits in the queue");
    assert_eq!(quote.levels[0].fee.base_units(), 12);
    let tx = adapter.build_tx(&request).await.unwrap();
    assert_eq!(tx.preview.fee.base_units(), 10);
}

#[tokio::test]
async fn reserve_changes_are_read_not_hardcoded() {
    let node = Node::new();
    node.state.lock().reserve_base = 2_000_000;
    node.state.lock().reserve_inc = 500_000;
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    assert_eq!(
        adapter.quote_fee(&request).await.unwrap().max_amount.unwrap().base_units(),
        7_000_000
    );
}

#[tokio::test]
async fn exact_payments_cannot_spend_the_reserve() {
    let adapter = Node::new().adapter().await;
    let mut request = request();
    for drops in [8_600_001, 10_000_000] {
        request.amount = SendAmount::Exact { value: Amount::from_base_units(drops) };
        assert_refused(
            &adapter.build_tx(&request).await.unwrap_err(),
            "This XRP account must keep a reserve of 1.4 XRP. You can send at most 8.6 XRP.",
        );
    }
}

#[tokio::test]
async fn a_payment_the_reserve_keeps_back_names_it_and_a_short_balance_is_the_real_one() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let refused = async |amount: SendAmount| {
        adapter.build_tx(&TxRequest { amount, ..request() }).await.unwrap_err()
    };
    let exact = |drops| SendAmount::Exact { value: Amount::from_base_units(drops) };
    let kept_back = "This XRP account must keep a reserve of 1.4 XRP. You can send at most ";
    assert_refused(&refused(exact(9_999_990)).await, &format!("{kept_back}8.6 XRP."));
    adapter.quote_fee(&TxRequest { amount: exact(8_600_000), ..request() }).await.unwrap();

    let shortfall = |error: ChainError| {
        let ChainError::InsufficientFunds { needed, available, .. } = error else {
            panic!("expected a shortfall, got {error:?}");
        };
        (needed.base_units(), available.base_units())
    };
    assert_eq!(shortfall(refused(exact(10_000_001)).await), (10_000_011, 10_000_000));

    for balance_drops in [1_400_000, 10] {
        node.state.lock().balance_drops = balance_drops;
        for amount in [SendAmount::Max, exact(10)] {
            assert_refused(&refused(amount).await, &format!("{kept_back}0 XRP."));
        }
    }
}

#[tokio::test]
async fn activation_requires_the_live_base_reserve() {
    let node = Node::new();
    node.state.lock().recipient.is_funded = false;
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(999_999) };
    assert_refused(
        &adapter.build_tx(&request).await.unwrap_err(),
        "The payment is below the reserve needed to activate the recipient's XRP account.",
    );
    request.amount = SendAmount::Exact { value: Amount::from_base_units(1_000_000) };
    let tx = adapter.build_tx(&request).await.unwrap();
    assert!(tx.preview.warnings.iter().any(|warning| warning.message.contains("activates")));
}

#[tokio::test]
async fn required_tags_include_zero_and_are_visible_before_signing() {
    let node = Node::new();
    node.state.lock().recipient.flags = LSF_REQUIRE_DEST_TAG;
    let adapter = node.adapter().await;
    let mut request = request();
    assert_refused(
        &adapter.build_tx(&request).await.unwrap_err(),
        "This recipient requires a destination tag.",
    );
    request.destination_tag = Some(0);
    let tx = adapter.build_tx(&request).await.unwrap();
    assert!(
        tx.preview.details.iter().any(|row| row.label == "Destination tag" && row.value == "0")
    );
    assert_eq!(tx.preview.destination_tag, Some(0));
    assert_eq!(tx.preview.warnings, []);
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    request.destination_tag = Some(u32::MAX);
    adapter.build_tx(&request).await.unwrap();
}

#[tokio::test]
async fn x_addresses_keep_tags_and_refuse_conflicts() {
    let adapter = Node::new().adapter().await;
    let mut request = request();
    request.to = ENTRY.validate_address(&format!("xrpl:{RECIPIENT}?dt=123")).unwrap().into_value();
    request.destination_tag = Some(456);
    assert_refused(
        &adapter.build_tx(&request).await.unwrap_err(),
        "The address and destination tag do not match.",
    );
    request.destination_tag = None;
    let tx = adapter.build_tx(&request).await.unwrap();
    assert_eq!(tx.preview.to, RECIPIENT);
    assert!(
        tx.preview.details.iter().any(|row| row.label == "Destination tag" && row.value == "123")
    );
    assert_eq!(tx.preview.destination_tag, Some(123));
}

#[tokio::test]
async fn disabled_master_keys_and_unauthorized_deposits_are_refused() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().sender.flags = LSF_DISABLE_MASTER;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This XRP account has disabled its master key and cannot send from Jelly.",
    );
    node.state.lock().sender.flags = 0;
    node.state.lock().recipient.flags = LSF_DEPOSIT_AUTH;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This recipient has not authorized deposits from your XRP account.",
    );
    node.state.lock().recipient.is_authorized = true;
    adapter.build_tx(&request()).await.unwrap();
}

#[tokio::test]
async fn bug_a_payment_of_up_to_the_base_reserve_can_refill_an_empty_deposit_auth_account() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.recipient.flags = LSF_DEPOSIT_AUTH;
        state.recipient.balance_drops = 999_990;
    }
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(1_000_000) };
    // The base reserve exception: xrpl.org/docs/concepts/accounts/depositauth.
    let built = adapter.build_tx(&request).await;
    assert!(
        built.is_ok(),
        "expected a payment of the base reserve to an account holding less than it to need no \
         authorization, got {built:?}"
    );
}

#[tokio::test]
async fn an_amm_account_is_not_refilled_like_an_empty_deposit_auth_account() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.recipient.flags = LSF_DEPOSIT_AUTH;
        state.recipient.balance_drops = 0;
        state.recipient.amm_id = Some("AB".repeat(32));
    }
    let mut request = request();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(1_000_000) };
    assert_refused(
        &node.adapter().await.build_tx(&request).await.unwrap_err(),
        "This recipient has not authorized deposits from your XRP account.",
    );
}

#[tokio::test]
async fn bug_a_payment_to_the_zero_account_is_refused_before_it_is_signed() {
    let node = Node::new();
    node.state.lock().recipient.is_funded = false;
    let adapter = node.adapter().await;
    let mut request = request();
    // 20 zero bytes, which rippled answers with temDST_NEEDED.
    request.to = String::from("rrrrrrrrrrrrrrrrrrrrrhoLvTp");
    assert_refused(
        &adapter.build_tx(&request).await.unwrap_err(),
        "The XRP Ledger accepts no payments to this address.",
    );
}

#[tokio::test]
async fn unvalidated_accounts_and_excessive_or_malformed_fees_are_refused() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().is_validated = false;
    assert!(matches!(adapter.build_tx(&request()).await.unwrap_err(), ChainError::Rpc(_)));
    node.state.lock().is_validated = true;
    node.state.lock().fee = String::from("100001");
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "The XRP network fee is unusually high. Try again later.",
    );
    for fee in ["1e3", "-1", "18446744073709551616"] {
        node.state.lock().fee = fee.to_owned();
        assert!(matches!(adapter.build_tx(&request()).await.unwrap_err(), ChainError::Rpc(_)));
    }
}

#[tokio::test]
async fn an_unfunded_account_is_named_before_a_fee_the_server_got_wrong() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.sender.is_funded = false;
        state.fee = String::from("-1");
    }
    assert_refused(
        &node.adapter().await.quote_fee(&request()).await.unwrap_err(),
        "Fund this XRP account before sending.",
    );
}

#[tokio::test]
async fn one_account_cannot_build_two_competing_payments() {
    let adapter = Node::new().adapter().await;
    let request = request();
    let (first, second) = tokio::join!(adapter.build_tx(&request), adapter.build_tx(&request));
    let (tx, refusal) = match (first, second) {
        (Ok(tx), Err(refusal)) | (Err(refusal), Ok(tx)) => (tx, refusal),
        (first, second) => panic!("expected exactly one payment, got {first:?} and {second:?}"),
    };
    assert_refused(&refusal, BUSY);
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    adapter.build_tx(&request).await.unwrap();
}

#[tokio::test]
async fn bug_a_clock_that_is_off_is_not_blamed_on_the_node() {
    // The computer's clock ahead, and behind.
    for lag_secs in [600, -600] {
        let node = Node::new();
        let adapter = node.adapter().await;
        node.state.lock().lag_secs = lag_secs;
        assert_refused(
            &adapter.build_tx(&request()).await.unwrap_err(),
            "The newest XRP ledger does not match this computer's clock. Check the clock, or try \
             another endpoint.",
        );
    }
}

#[tokio::test]
async fn an_ordinary_payment_only_asks_about_a_missing_tag() {
    let adapter = Node::new().adapter().await;
    let tagged = TxRequest { destination_tag: Some(42), ..request() };
    for (request, expected) in [(request(), &[TxWarningKind::MissingMemo][..]), (tagged, &[])] {
        let tx = adapter.build_tx(&request).await.unwrap();
        let kinds: Vec<TxWarningKind> =
            tx.preview.warnings.iter().map(|warning| warning.kind).collect();
        assert_eq!(kinds, expected, "{:?}", tx.preview.warnings);
        adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    }
}
