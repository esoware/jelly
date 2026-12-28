use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, ErrorCode, FeeLevel,
    FeeSelection, SendAmount, TokenId, TxId, TxPreview, TxRequest, TxWarning, TxWarningKind,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder},
};
use jelly_monero::{
    MoneroConfig,
    test_util::{account_balance, estimated_fee, refusal},
};
use monero_address::{MoneroAddress, Network, SubaddressIndex};
use monero_interface::{FeeRate, ScannableBlock};
use monero_wallet::extra::Extra;
use monero_wallet::transaction::{NotPruned, Transaction};

use crate::common::{
    ChainBuilder, FakeNode, Harness, PRIMARY_ID, RATES, account, base_chain, check_tx_key, config,
    fixture_adapter, owned_in, payment, recorded, recorded_block, recorded_height, row,
    stored_sends, stranger, watched,
};

#[tokio::test]
async fn a_build_previews_the_transaction_it_will_sign() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();

    assert_eq!(unsigned.chain(), ChainId::Monero);
    assert_eq!(unsigned.preview.amount, Amount::from_base_units(1_000));
    assert_eq!(unsigned.preview.asset, AssetId::Native(ChainId::Monero));
    assert_eq!(unsigned.preview.to, harness.primary);
    assert!(unsigned.preview.fee > Amount::ZERO);
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.kind == TxWarningKind::RemoteDecoys),
        "the preview has to say the ring came from a remote node"
    );
    for label in ["Ring size", "Inputs", "Outputs", "Change", "Priority", "Fee rate"] {
        assert!(row(&unsigned.preview.details, label).is_some(), "the preview is missing {label}");
    }
}

#[tokio::test]
async fn the_preview_tells_a_primary_address_a_subaddress_and_an_integrated_address_apart() {
    let harness = Harness::new().await;
    let primary = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    assert_eq!(row(&primary.preview.details, "Address type"), Some("Standard address"));

    let subaddress = payment(&harness.account.address(1, 4), 1_000);
    let paid = harness.adapter.build_tx(&subaddress).await.unwrap();
    assert_eq!(row(&paid.preview.details, "Address type"), Some("Subaddress"));

    let integrated = MoneroAddress::from_str(Network::Mainnet, &harness.primary)
        .unwrap()
        .with_payment_id([7; 8])
        .unwrap()
        .to_string();
    let paid = harness.adapter.build_tx(&payment(&integrated, 1_000)).await.unwrap();
    assert_eq!(row(&paid.preview.details, "Address type"), Some("Integrated address"));
    let warned = |preview: &TxPreview| {
        preview.warnings.iter().map(|warning| warning.kind).collect::<Vec<_>>()
    };
    assert_eq!(warned(&paid.preview), warned(&primary.preview), "it is as good as any other");
}

#[tokio::test]
async fn a_sweep_spends_everything_it_selected_and_leaves_no_change() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(None)).await.unwrap();
    let held = u128::from(harness.recorded.output_amount * 2);
    let spent = unsigned.preview.amount.base_units() + unsigned.preview.fee.base_units();
    assert_eq!(spent, held, "a sweep spends everything it selected");
    let change = row(&unsigned.preview.details, "Change").expect("a change row");
    assert!(change.starts_with("0 "), "{change}");
}

#[tokio::test]
async fn spending_more_than_the_wallet_holds_names_the_shortfall() {
    let harness = Harness::new().await;
    let error = harness
        .adapter
        .build_tx(&harness.request(Some(1_000_000_000)))
        .await
        .expect_err("insufficient funds");
    let ChainError::InsufficientFunds { asset, needed, available } = error else {
        panic!("expected a shortfall, got {error}");
    };
    assert_eq!(asset, AssetId::Native(ChainId::Monero));
    assert_eq!(needed, Amount::from_base_units(1_000_000_000));
    assert_eq!(available, Amount::from_base_units(20_000), "two outputs of 10_000 each");
}

#[tokio::test]
async fn a_wallet_with_nothing_to_spend_says_so_rather_than_building() {
    let recorded = recorded();
    let adapter = fixture_adapter(
        Arc::new(FakeNode::new(recorded_height(&recorded))),
        Arc::new(MemoryCursorStore::new()),
        Arc::new(FakeClock::default()),
        config(),
    )
    .await;
    let primary = account(&recorded).address(0, 0);

    let request = TxRequestBuilder::new(
        PRIMARY_ID,
        &primary,
        AssetId::Native(ChainId::Monero),
        Amount::from_base_units(10),
    )
    .build();
    let error = adapter.build_tx(&request).await.expect_err("nothing to spend");
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
}

#[tokio::test]
async fn a_request_this_adapter_cannot_serve_is_refused_by_the_quote_and_the_build() {
    let harness = Harness::new().await;

    let mut too_large = harness.request(Some(1));
    too_large.amount =
        SendAmount::Exact { value: Amount::from_base_units(u128::from(u64::MAX) + 1) };

    let mut unwatched = harness.request(Some(1_000));
    unwatched.from_address_ids = vec![99];

    let mut token = harness.request(Some(1_000));
    token.asset = AssetId::Token(TokenId::UsdtErc20.into());

    let mut foreign_fee = harness.request(Some(1_000));
    foreign_fee.fee = FeeSelection::Solana { priority_fee_lamports: "3".to_owned() };

    let mut bad_address = harness.request(Some(1_000));
    bad_address.to = "4not_a_real_address_at_all_but_long_enough".to_owned();

    let cases = [
        ("out of range", too_large, ErrorCode::InvalidInput),
        ("not watched", unwatched, ErrorCode::InvalidInput),
        ("no tokens", token, ErrorCode::Unsupported),
        ("another chain's fee", foreign_fee, ErrorCode::InvalidInput),
        ("garbage", bad_address, ErrorCode::InvalidAddress),
    ];
    for (what, request, expected) in cases {
        let built = harness.adapter.build_tx(&request).await.expect_err(what);
        let quoted = harness.adapter.quote_fee(&request).await.expect_err(what);
        assert_eq!(built.code(), expected, "{what}: {built}");
        assert_eq!(quoted.code(), expected, "{what}: {quoted}");
        assert!(!built.to_string().contains("not_a_real_address"), "{built}");
    }
}

#[tokio::test]
async fn one_output_distribution_serves_every_build_inside_its_window() {
    let harness = Harness::new().await;
    let before = harness.node.distribution_calls();
    harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    harness.adapter.build_tx(&harness.request(Some(1_100))).await.unwrap();
    assert_eq!(
        harness.node.distribution_calls() - before,
        1,
        "the distribution is megabytes; it is fetched once per window"
    );

    harness.clock.advance(Duration::from_secs(601));
    harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    assert_eq!(harness.node.distribution_calls() - before, 2);
}

#[tokio::test]
async fn a_build_with_every_coin_in_flight_reports_insufficient_funds() {
    let harness = Harness::new().await;
    harness.send(None).await;
    let error = harness
        .adapter
        .build_tx(&harness.request(Some(100)))
        .await
        .expect_err("everything is committed to the transaction in flight");
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error}");
    assert_eq!(account_balance(&harness.adapter, 0).spendable(), Amount::ZERO);
    assert!(account_balance(&harness.adapter, 0).reserved() > Amount::ZERO);
}

#[tokio::test]
async fn a_payment_only_the_input_cap_prevents_says_split_it_rather_than_short_of_funds() {
    let harness = Harness::with(MoneroConfig { max_inputs: 1, ..config() }).await;
    let held = account_balance(&harness.adapter, 0).spendable();
    assert_eq!(held, Amount::from_base_units(20_000), "two outputs of 10_000 each");

    // Two inputs cover 12_000 plus the slow fee, and one doesn't.
    let mut request = harness.request(Some(12_000));
    request.fee = FeeSelection::Level { level: FeeLevel::Slow };
    let error = harness.adapter.build_tx(&request).await.expect_err("one input cannot pay it");
    assert_eq!(error.code(), ErrorCode::InvalidInput, "{error}");
    assert!(error.to_string().contains("Split it into smaller payments"), "{error}");
}

const EARLIER_OUTPUTS: u64 = 1_000;

#[tokio::test]
async fn a_ring_is_chosen_against_a_chain_on_which_its_real_input_is_unlocked() {
    let recorded = recorded();
    let height = recorded_height(&recorded);
    let mut paid = recorded_block(&recorded);
    paid.output_index_for_first_ringct_output = Some(EARLIER_OUTPUTS);
    let chain = |tip: u64| {
        ChainBuilder::default().recorded(paid.clone()).run(height + 1, tip - height, 1).finish()
    };

    // Two blocks short of the ten-block lock.
    let locked_tip = height + 7;
    let fake = Arc::new(FakeNode::new(locked_tip));
    fake.serve(chain(locked_tip));
    for output in owned_in(&recorded, paid.clone(), &[]) {
        fake.register_real(&output);
    }
    fake.distribute(
        0,
        move |block| {
            if block < height { EARLIER_OUTPUTS } else { EARLIER_OUTPUTS + 2 }
        },
    );
    let clock = Arc::new(FakeClock::default());
    let adapter = fixture_adapter(
        Arc::<FakeNode>::clone(&fake),
        Arc::new(MemoryCursorStore::new()),
        Arc::<FakeClock>::clone(&clock),
        config(),
    )
    .await;
    let events = FakeEventSink::new();
    adapter.sync(clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();

    let request = payment(&account(&recorded).address(0, 0), 1_000);
    let refused = adapter.build_tx(&request).await;
    assert!(
        matches!(refused, Err(ChainError::InsufficientFunds { .. })),
        "the coins are still locked: {refused:?}"
    );

    let unlocked_tip = height + 15;
    fake.serve(chain(unlocked_tip));
    fake.set_tip(unlocked_tip);
    adapter.sync(clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
    assert!(account_balance(&adapter, 0).spendable() > Amount::ZERO, "the coins unlocked");

    let built = adapter.build_tx(&request).await.expect("the unlocked coins pay");
    let chosen_at: u64 = row(&built.preview.details, "Decoys chosen at height")
        .expect("the preview names the ring height")
        .parse()
        .expect("a height");
    let spendable_from = height + 9;
    assert!(
        chosen_at >= spendable_from,
        "expected the ring to be chosen at height {spendable_from} or later, where its real \
         input from block {height} is unlocked, but it was chosen at height {chosen_at}"
    );
}

#[tokio::test]
async fn a_retry_after_the_ring_node_dropped_chooses_its_ring_from_a_node_that_answers() {
    let harness = Harness::new().await;
    harness.node.time_out_rings_until_distribution(2);
    let request = harness.request(Some(1_000));

    let first = harness.adapter.build_tx(&request).await;
    assert!(first.is_err(), "the node that served the distribution timed out on the ring");

    harness.clock.advance(Duration::from_secs(5));
    let retried = harness.adapter.build_tx(&request).await;
    assert!(
        retried.is_ok(),
        "expected a retry to choose its ring from a node that answers, but it failed again \
         after {} distribution fetch(es): {:?}",
        harness.node.distribution_calls(),
        retried.err()
    );
}

const SUBADDRESS_ID: i64 = 8;

/// The primary address holds coins of 10,000 and about 3,500, and (0, 1) one of 5,000.
async fn two_funded_addresses() -> Harness {
    let harness = Harness::new().await;
    let subaddress = harness.account.address(0, 1);
    let rows =
        [watched(PRIMARY_ID, 0, 0, &harness.primary), watched(SUBADDRESS_ID, 0, 1, &subaddress)];
    harness.adapter.set_watch_set(&rows).await.expect("the watch set is taken");
    let request = slow(payment(&subaddress, 5_000));
    let unsigned = harness.adapter.build_tx(&request).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs");
    let paid = harness.tip + 1;
    let blocks = base_chain(harness.height).landed(paid, 1, &signed).run(paid + 1, 10, 1).finish();
    let is_paying = |block: &&ScannableBlock| block.block.number() as u64 == paid;
    let mined = blocks.iter().find(is_paying).expect("the paying block").clone();
    let index = SubaddressIndex::new(0, 1).expect("a subaddress");
    for output in owned_in(&harness.recorded, mined, &[index]) {
        harness.node.register_real(&output);
    }
    harness.node.serve(blocks);
    harness.node.set_tip(paid + 10);
    harness.sync().await;
    harness.clock.advance(Duration::from_secs(601));
    harness
}

fn slow(mut request: TxRequest) -> TxRequest {
    request.fee = FeeSelection::Level { level: FeeLevel::Slow };
    request
}

fn combines_addresses(preview: &TxPreview) -> bool {
    preview.warnings.iter().any(|warning| warning.message.contains("addresses in this account"))
}

#[tokio::test]
async fn bug_a_send_from_a_subaddress_spends_the_coins_of_that_subaddress() {
    let harness = two_funded_addresses().await;
    let to = stranger().address(0, 0);
    let from_subaddress = |amount| {
        let mut request = slow(payment(&to, amount));
        request.from_address_ids = vec![SUBADDRESS_ID];
        request
    };
    let mut sweep = from_subaddress(0);
    sweep.amount = SendAmount::Max;
    let quote = harness.adapter.quote_fee(&sweep).await.unwrap();
    let swept = harness.adapter.build_tx(&sweep).await.unwrap().preview;
    let spent = swept.amount.checked_add(swept.fee).unwrap();
    assert_eq!(
        spent,
        Amount::from_base_units(5_000),
        "expected Max to send the 5,000 the chosen address holds, and not the rest of the account"
    );
    assert_eq!(quote.max_amount, Amount::from_base_units(5_000).checked_sub(quote.fee));
    assert!(!combines_addresses(&swept), "{:?}", swept.warnings);

    let covered = harness.adapter.build_tx(&from_subaddress(1_000)).await.unwrap();
    assert_eq!(row(&covered.preview.details, "Inputs"), Some("1"));
    assert_eq!(
        row(&covered.preview.details, "Change").map(|change| change.starts_with("0.0000000024")),
        Some(true),
        "the coin of 5,000 pays, not the larger one of the primary address: {:?}",
        covered.preview.details
    );
    assert!(!combines_addresses(&covered.preview), "{:?}", covered.preview.warnings);

    let more = from_subaddress(6_000);
    let combined = harness.adapter.build_tx(&more).await.unwrap().preview;
    assert_eq!(row(&combined.details, "Inputs"), Some("2"));
    assert!(combines_addresses(&combined), "{:?}", combined.warnings);
    assert_eq!(
        harness.adapter.quote_fee(&more).await.unwrap().fee,
        estimated_fee(FeeRate::new(RATES[0], 1).unwrap(), 2)
    );
}

#[tokio::test]
async fn bug_a_payment_that_cannot_cover_its_fee_asks_no_node_for_a_ring() {
    let harness = Harness::new().await;
    let error =
        harness.adapter.build_tx(&harness.request(Some(19_000))).await.expect_err("too much");
    let ChainError::InsufficientFunds { needed, available, .. } = error else {
        panic!("expected a shortfall, got {error}");
    };
    // Two inputs weigh 2,215 at four piconero each.
    assert_eq!((needed, available), (Amount::from_base_units(27_860), Amount::from(20_000)));
    assert!(harness.node.ring_endpoints().is_empty(), "a ring was asked for");
    assert!(stored_sends(&*harness.cursors).await.unwrap().is_none(), "a ring was stored");
}

#[tokio::test]
async fn bug_a_payment_leaves_out_coins_worth_less_than_they_cost_to_spend() {
    let harness = two_funded_addresses().await;
    // At the fast rate an input costs 10,864, which no coin holds.
    let mut request = payment(&stranger().address(0, 0), 100);
    request.fee = FeeSelection::Level { level: FeeLevel::Fast };
    let asked = harness.node.ring_endpoints().len();
    let error = harness.adapter.build_tx(&request).await.expect_err("no coin is worth it");
    let ChainError::InsufficientFunds { needed, available, .. } = error else {
        panic!("expected a shortfall, got {error}");
    };
    let held = account_balance(&harness.adapter, 0).spendable();
    assert_eq!((needed, available), (Amount::from_base_units(100 + 24_576), held));

    // At 6 piconero an input costs 4,074, more than the change of 3,500 holds.
    request.amount = SendAmount::Exact { value: Amount::from_base_units(14_000) };
    request.fee = FeeSelection::Rate { rate: "6".to_owned() };
    let error = harness.adapter.build_tx(&request).await.expect_err("two coins fall short");
    let ChainError::InsufficientFunds { needed, .. } = error else {
        panic!("expected a shortfall, got {error}");
    };
    let two_inputs = estimated_fee(FeeRate::new(6, 1).unwrap(), 2);
    assert_eq!(needed, Amount::from_base_units(14_000).checked_add(two_inputs).unwrap());
    assert_eq!(harness.node.ring_endpoints().len(), asked, "a ring was asked for");
}

#[tokio::test]
async fn bug_a_maximum_that_leaves_coins_behind_says_how_many_and_how_much() {
    let left_out = |preview: &TxPreview| {
        let said = |warning: &&TxWarning| warning.message.contains("leaves out");
        preview.warnings.iter().find(said).map(|warning| warning.message.clone())
    };
    let capped = Harness::with(MoneroConfig { max_inputs: 1, ..config() }).await;
    let swept = capped.adapter.build_tx(&capped.request(None)).await.unwrap().preview;
    assert_eq!(
        left_out(&swept).as_deref(),
        Some(
            "One transaction can't spend every coin, so this leaves out 1 coin holding \
             0.00000001 XMR. Send the maximum again to move it."
        )
    );
    let paid = capped.adapter.build_tx(&capped.request(Some(1_000))).await.unwrap().preview;
    assert_eq!(left_out(&paid), None, "a payment leaves nothing behind that it meant to send");

    let exact = Harness::with(MoneroConfig { max_inputs: 2, ..config() }).await;
    let swept = exact.adapter.build_tx(&exact.request(None)).await.unwrap().preview;
    let warnings: Vec<_> = swept.warnings.iter().map(|warning| warning.kind).collect();
    assert_eq!(warnings, [TxWarningKind::RemoteDecoys], "nothing is left: {:?}", swept.warnings);
}

/// What monero's `tests/functional_tests/proofs.py` checks of `get_tx_key`.
#[tokio::test]
async fn the_key_of_a_payment_proves_its_amount_to_the_address_it_paid() {
    let (primary, subaddress) = (stranger().address(0, 0), stranger().address(0, 1));
    let integrated = MoneroAddress::from_str(Network::Mainnet, &primary)
        .unwrap()
        .with_payment_id([0x11; 8])
        .unwrap()
        .to_string();
    let mut another_key = "01".to_owned() + &"00".repeat(31);
    for (to, is_sweep) in
        [(&primary, false), (&subaddress, false), (&integrated, false), (&subaddress, true)]
    {
        let harness = Harness::new().await;
        let mut request = payment(to, 1_000);
        if is_sweep {
            request.amount = SendAmount::Max;
        }
        let unsigned = harness.adapter.build_tx(&request).await.unwrap();
        let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
        assert_eq!(harness.adapter.tx_key(&signed.txid), None, "nothing was paid yet");
        harness.adapter.broadcast(&signed).await.unwrap();
        let key = harness.adapter.tx_key(&signed.txid).expect("the wallet sent it");

        let paid = Amount::from(check_tx_key(&signed, &key, to));
        assert_eq!(paid, unsigned.preview.amount, "{to}");
        let elsewhere = stranger().address(1, 1);
        assert_eq!(check_tx_key(&signed, &key, &elsewhere), 0, "{to}");
        assert_eq!(check_tx_key(&signed, &another_key, to), 0, "{to}");
        // As in wallet2. A payment to a subaddress hides the change even from who has the key.
        let is_change_open = check_tx_key(&signed, &key, &harness.primary) > 0;
        assert_eq!(is_change_open, *to != subaddress, "{to}");
        another_key = key.to_string();

        let transaction = Transaction::<NotPruned>::read(&mut signed.raw.as_bytes()).unwrap();
        let extra = Extra::read(&mut transaction.prefix().extra.as_slice()).unwrap();
        let (_, additional_keys) = extra.keys().expect("the public key of the transaction");
        assert!(additional_keys.is_none(), "one key opens every output: {to}");
    }
}

#[tokio::test]
async fn a_payment_that_was_refused_or_sent_elsewhere_has_no_key() {
    let harness = Harness::new().await;
    harness.node.refuse_with(Some(refusal("fee_too_low")));
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.adapter.broadcast(&signed).await.expect_err("the node refuses it");
    assert_eq!(harness.adapter.tx_key(&signed.txid), None);
    for (chain, value) in [
        (ChainId::Monero, harness.recorded.tx_hash.as_str()),
        (ChainId::Monero, "not a transaction id"),
        (ChainId::Bitcoin, signed.txid.value()),
    ] {
        assert_eq!(harness.adapter.tx_key(&TxId::new(chain, value)), None, "{value}");
    }
}
