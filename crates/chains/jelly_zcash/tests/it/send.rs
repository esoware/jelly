use std::mem::take;

use jelly_core::{
    Amount, ChainAdapter as _, ChainError, Clock as _, Deadline, FeeLevel, FeeSelection,
    SendAmount, TxDetail, TxPayload, TxRequest, TxWarning, TxWarningKind, UnsignedTx,
    test_util::{FakeEventSink, assert_refused},
};
use jelly_keypair::Secp256k1Key;
use jelly_zcash::{ENTRY, Route, ZcashAdapter};
use serde_json::{Value, json};
use zcash_primitives::transaction::{Transaction, TxVersion};
use zcash_protocol::{TxId, consensus::BranchId};
use zcash_transparent::bundle::OutPoint;

use super::common::{
    HEIGHT, Node, OWNER, RECIPIENT, SCRIPT_HASH, TEX, UNIFIED, document, key, pay_to_owner_pubkey,
    request, transaction,
};

#[tokio::test]
async fn quotes_builds_signs_and_broadcasts_a_v5_transparent_payment() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let request = request();
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 10_000);
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 500_000);
    assert_eq!(unsigned.preview.fee, quote.fee);
    assert_eq!(unsigned.preview.warnings, []);
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    assert_eq!(decoded.version(), TxVersion::V5);
    assert_eq!(decoded.txid().to_string(), signed.txid.value());
    assert_eq!(u32::from(decoded.expiry_height()), HEIGHT + 41);
    assert!(decoded.sapling_bundle().is_none());
    assert!(decoded.orchard_bundle().is_none());
    let bundle = decoded.transparent_bundle().unwrap();
    assert_eq!(bundle.vin().len(), 1);
    assert_eq!(bundle.vout().len(), 2);
    assert_eq!(u64::from(bundle.vout()[0].value()), 500_000);
    assert_eq!(u64::from(bundle.vout()[1].value()), 490_000);
    assert_eq!(adapter.broadcast(&signed).await.unwrap(), signed.txid);
    assert_eq!(node.state.lock().submissions.len(), 1);
}

#[tokio::test]
async fn send_max_p2sh_and_dust_change_use_conventional_fees() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    request.to = String::from(SCRIPT_HASH);
    assert_eq!(
        adapter.quote_fee(&request).await.unwrap().max_amount.unwrap().base_units(),
        990_000
    );
    let unsigned = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    assert_eq!(decoded.transparent_bundle().unwrap().vout().len(), 1);
    assert_eq!(decoded.transparent_bundle().unwrap().vout()[0].script_pubkey().0.0.len(), 23);
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(989_700) };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.fee.base_units(), 10_300);
    assert!(
        unsigned
            .preview
            .warnings
            .iter()
            .any(|warning| warning.kind == TxWarningKind::DroppedChange)
    );
}

#[tokio::test]
async fn a_custom_fee_is_paid_as_given_between_the_zip_317_fee_and_ten_times_it() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.custom, Some(FeeSelection::Total { fee: Amount::from_base_units(10_000) }));
    let levels: Vec<(FeeLevel, u128)> =
        quote.levels.iter().map(|row| (row.level, row.fee.base_units())).collect();
    assert_eq!(levels, [(FeeLevel::Normal, 10_000)]);

    request.fee = FeeSelection::Total { fee: Amount::from_base_units(9_999) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The fee of 0.00009999 ZEC is below the ZIP 317 fee of 0.0001 ZEC for this payment.",
    );
    request.fee = FeeSelection::Total { fee: Amount::from_base_units(100_001) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The fee can be at most 0.001 ZEC for this payment. A higher fee confirms no sooner.",
    );

    request.fee = FeeSelection::Total { fee: Amount::from_base_units(25_000) };
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 25_000);
    assert_eq!(quote.levels[0].fee.base_units(), 10_000);
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.fee.base_units(), 25_000);
    assert!(
        unsigned
            .preview
            .details
            .iter()
            .any(|row| row.label == "ZIP 317 fee" && row.value == "0.0001 ZEC"),
        "{:?}",
        unsigned.preview.details
    );
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let bundle = decoded.transparent_bundle().unwrap();
    assert_eq!(u64::from(bundle.vout()[1].value()), 475_000, "the change pays the custom fee");
}

#[tokio::test]
async fn a_send_max_at_a_custom_fee_drops_no_change() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    request.fee = FeeSelection::Total { fee: Amount::from_base_units(20_000) };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 980_000);
    assert_eq!(unsigned.preview.fee.base_units(), 20_000);
    assert!(
        unsigned
            .preview
            .warnings
            .iter()
            .all(|warning| warning.kind != TxWarningKind::DroppedChange),
        "{:?}",
        unsigned.preview.warnings
    );
}

#[tokio::test]
async fn fee_scales_with_inputs_and_never_uses_coinbase_outputs() {
    let node = Node::new();
    let mut rows = Vec::new();
    for index in 0..3 {
        let tx = transaction(OutPoint::new([42; 32], index), OWNER, 10_000);
        let txid = tx.txid().to_string();
        node.state.lock().transactions.insert(txid.clone(), document(&tx, Some(HEIGHT)));
        rows.push(json!({"txid":txid,"vout":0,"value":"10000","confirmations":1}));
    }
    node.state.lock().coins = rows.into();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 15_000);
    assert_eq!(quote.max_amount.unwrap().base_units(), 15_000);
    let reward = transaction(OutPoint::NULL, OWNER, 1_000_000);
    let txid = reward.txid().to_string();
    node.state.lock().transactions.insert(txid.clone(), document(&reward, Some(1)));
    node.state.lock().coins =
        json!([{"txid":txid,"vout":0,"value":"1000000","confirmations":HEIGHT}]);
    node.outlast_kept_answers();
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "0.01 ZEC of the balance is of a kind Jelly cannot send, such as mining rewards. To move \
         it, restore this wallet in one that can shield coins.",
    );
    let spendable = json!({"txid":node.funding.txid().to_string(),"vout":0,"value":"1000000",
        "confirmations":1});
    node.state.lock().coins.as_array_mut().unwrap().push(spendable);
    node.outlast_kept_answers();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(500_000) };
    adapter.build_tx(&request).await.expect("the other coin pays");
}

#[tokio::test]
async fn a_pay_to_pubkey_output_listed_for_the_address_is_not_spent_and_does_not_block_a_send() {
    let node = Node::new();
    let parent = transaction(OutPoint::NULL, RECIPIENT, 20_000);
    let gift = pay_to_owner_pubkey(OutPoint::new(*parent.txid().as_ref(), 0), 10_000);
    let txid = gift.txid().to_string();
    {
        let mut state = node.state.lock();
        state.transactions.insert(txid.clone(), document(&gift, Some(HEIGHT)));
        let row = json!({"txid":txid,"vout":0,"value":"10000","confirmations":1});
        state.coins.as_array_mut().unwrap().push(row);
    }
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    let quote = adapter.quote_fee(&request).await;
    assert!(
        quote.as_ref().is_ok_and(|quote| {
            quote.max_amount == Some(Amount::from_base_units(1_000_000 - 10_000))
        }),
        "expected only the 1000000 zatoshi key-hash coin to be spent when Blockbook also lists a \
         pay-to-pubkey output for the address, got {quote:?}"
    );
    let unsigned = adapter.build_tx(&request).await.unwrap();
    let text = "This leaves out 0.0001 ZEC of a kind Jelly cannot send, such as mining rewards.";
    assert_eq!(unsigned.preview.warnings, [TxWarning::new(TxWarningKind::Note, text)]);
}

/// Lists coins of these values and confirmations for the owner.
fn seed_coins(node: &Node, coins: &[(u64, u32)]) {
    let mut state = node.state.lock();
    let mut rows = Vec::new();
    for (index, &(value_zat, confirmations)) in (0..).zip(coins) {
        let paid = transaction(OutPoint::new([44; 32], index), OWNER, value_zat);
        let txid = paid.txid().to_string();
        state.transactions.insert(txid.clone(), document(&paid, Some(HEIGHT - 20)));
        rows.push(json!({"txid":txid,"vout":0,"value":value_zat.to_string(),
            "confirmations":confirmations}));
    }
    state.coins = Value::Array(rows);
}

async fn signed_and_discarded(adapter: &ZcashAdapter, unsigned: &UnsignedTx) -> Transaction {
    let signed = adapter.sign_tx(unsigned, &[key()]).expect("the payment signs");
    adapter.pending_tracker().expect("a tracker").discard(unsigned).await.expect("a discard");
    Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).expect("a transaction")
}

fn paying(amount: SendAmount) -> TxRequest {
    TxRequest { amount, ..request() }
}

const fn exactly(zat: u128) -> SendAmount {
    SendAmount::Exact { value: Amount::from_base_units(zat) }
}

/// The values of the coins the next payment of `amount_zat` spends.
async fn spent(node: &Node, adapter: &ZcashAdapter, amount_zat: u128) -> Vec<u64> {
    let unsigned = adapter.build_tx(&paying(exactly(amount_zat))).await.expect("a payment builds");
    let signed = signed_and_discarded(adapter, &unsigned).await;
    let state = node.state.lock();
    let coins = state.coins.as_array().expect("the node lists coins");
    let value_of = |spent: &OutPoint| {
        let txid = TxId::from_bytes(*spent.hash()).to_string();
        let is_spent = |coin: &&Value| coin["txid"] == txid && coin["vout"] == spent.n();
        let coin = coins.iter().find(is_spent).expect("the node lists the coin");
        coin["value"].as_str().expect("a value").parse().expect("a number of zatoshis")
    };
    let bundle = signed.transparent_bundle().expect("the payment spends coins");
    bundle.vin().iter().map(|input| value_of(input.prevout())).collect()
}

#[tokio::test]
async fn bug_settled_coins_are_spent_before_fresh_ones() {
    let node = Node::new();
    seed_coins(&node, &[(1_100_000, 1), (1_000_000, 60), (600, 21)]);
    let adapter = node.adapter().await;
    assert_eq!(spent(&node, &adapter, 500_000).await, [1_000_000]);
    assert_eq!(
        spent(&node, &adapter, 1_500_000).await,
        [1_000_000, 1_100_000],
        "the 600 adds nothing"
    );
}

#[tokio::test]
async fn a_large_fresh_coin_pays_what_would_take_too_many_settled_ones() {
    let node = Node::new();
    let mut coins = vec![(5_500, 60); 601];
    coins.push((1_000_000, 1));
    seed_coins(&node, &coins);
    let unsigned = node.adapter().await.build_tx(&request()).await.unwrap();
    assert!(unsigned.preview.details.contains(&TxDetail::new("Inputs", "1")));
}

#[tokio::test]
async fn bug_a_payment_of_the_maximum_names_the_coins_it_leaves_out() {
    let node = Node::new();
    let mut coins = vec![(100_000, 21); 602];
    coins.push((300_000, 0));
    seed_coins(&node, &coins);
    let request = TxRequest { amount: SendAmount::Max, ..request() };
    let unsigned = node.adapter().await.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 600 * (100_000 - 5_000));
    let warnings: Vec<&str> =
        unsigned.preview.warnings.iter().map(|warning| warning.message.as_str()).collect();
    assert_eq!(
        warnings,
        [
            "This leaves out 0.003 ZEC that is not confirmed yet. Send it once it confirms.",
            "This leaves out 0.002 ZEC in coins that do not fit in one payment. Send the maximum \
             again.",
        ]
    );
}

#[tokio::test]
async fn bug_a_payment_of_the_maximum_spends_the_largest_coins_one_payment_can_hold() {
    let node = Node::new();
    let coins: Vec<(u64, u32)> = (0..607).map(|index| (100_000 + index, 21)).collect();
    seed_coins(&node, &coins);
    node.state.lock().height = 3_700_000;
    let adapter = node.adapter().await;
    let largest_zat: u64 = coins[7..].iter().map(|(value_zat, _)| value_zat).sum();

    let exact = adapter.build_tx(&paying(exactly(40_000_000))).await.unwrap();
    assert_eq!(exact.preview.amount.base_units(), 40_000_000);
    assert_refused(
        &adapter.build_tx(&paying(exactly(60_000_000))).await.unwrap_err(),
        "These addresses have too many inputs for one payment. Send a smaller amount first.",
    );

    let quote = adapter.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    // 600 inputs of 150 bytes, and an action covers 160.
    assert_eq!(quote.fee.base_units(), 563_000);
    assert_eq!(quote.max_amount.unwrap().base_units(), u128::from(largest_zat) - 563_000);
    let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
    let expected = "This leaves out 0.00700021 ZEC in coins that do not fit in one payment. Send \
                    the maximum again.";
    assert_eq!(unsigned.preview.warnings, [TxWarning::new(TxWarningKind::Note, expected)]);
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let restarted = node.adapter().await;
    let rest = restarted.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(rest.max_amount.unwrap().base_units(), 700_021 - 7_000);
}

#[tokio::test]
async fn sixteen_mainnet_coins_send_the_maximum_the_network_mined() {
    // Mainnet transaction 092379d65d9b33be1322b2833e20cb573f87e49f73a3537c172354453dcee3a4.
    let node = Node::new();
    let values_zat = [
        7_000, 1_505_490, 7_100, 7_200, 7_300, 7_400, 7_500, 7_600, 7_700, 7_800, 7_900, 8_000,
        8_001, 8_002, 8_003, 8_004,
    ];
    seed_coins(&node, &values_zat.map(|value_zat| (value_zat, 21)));
    let adapter = node.adapter().await;
    let quote = adapter.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(quote.fee.base_units(), 80_000);
    assert_eq!(quote.max_amount.unwrap().base_units(), 1_540_000);
}

#[tokio::test]
async fn coins_worth_no_more_than_the_fee_they_add_are_left_alone() {
    let node = Node::new();
    seed_coins(&node, &[1_000_000, 600, 600, 600, 600, 600].map(|value_zat| (value_zat, 21)));
    let adapter = node.adapter().await;
    // ZIP 317 charges for two actions at least, so a second coin costs nothing.
    for (amount, amount_zat, inputs, fee_zat, change_zat) in [
        (SendAmount::Max, 990_600, 2, 10_000, 0),
        (exactly(980_000), 980_000, 1, 10_000, 10_000),
        (exactly(990_000), 990_000, 1, 10_000, 0),
        (exactly(990_001), 990_001, 2, 10_000, 599),
    ] {
        let unsigned = adapter.build_tx(&paying(amount)).await.unwrap();
        assert_eq!(unsigned.preview.fee.base_units(), fee_zat, "{amount:?}");
        let signed = signed_and_discarded(&adapter, &unsigned).await;
        let bundle = signed.transparent_bundle().unwrap();
        assert_eq!(bundle.vin().len(), inputs, "{amount:?}");
        let paid_zat: Vec<u64> =
            bundle.vout().iter().map(|output| output.value().into_u64()).collect();
        let change = (change_zat > 0).then_some(change_zat);
        assert_eq!(paid_zat, Vec::from_iter([Some(amount_zat), change].into_iter().flatten()));
    }
    let refused = adapter.build_tx(&paying(exactly(993_000))).await.unwrap_err();
    assert!(
        matches!(&refused, ChainError::InsufficientFunds { needed, available, .. }
            if needed.base_units() == 1_003_000 && available.base_units() == 1_000_600),
        "{refused:?}"
    );

    // A third coin has to be worth more than the 5000 zatoshis it adds.
    for (third_zat, inputs) in [(5_000, 2), (5_001, 3)] {
        seed_coins(&node, &[(1_000_000, 21), (6_000, 21), (third_zat, 21)]);
        node.outlast_kept_answers();
        let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
        let signed = signed_and_discarded(&adapter, &unsigned).await;
        assert_eq!(signed.transparent_bundle().unwrap().vin().len(), inputs, "{third_zat}");
    }
}

#[tokio::test]
async fn a_small_coin_becomes_worth_spending_in_the_block_the_fee_drops() {
    let node = Node::new();
    seed_coins(&node, &[(100_000, 21), (50_000, 21), (3_000, 21)]);
    let adapter = node.adapter().await;
    // ZIP 2009 lowers the fee for blocks from 3590000 on.
    for (height, inputs, max_zat) in [(3_589_998, 2, 140_000), (3_589_999, 3, 150_000)] {
        node.state.lock().height = height;
        node.outlast_kept_answers();
        let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
        assert_eq!(unsigned.preview.amount.base_units(), max_zat, "{height}");
        let signed = signed_and_discarded(&adapter, &unsigned).await;
        assert_eq!(signed.transparent_bundle().unwrap().vin().len(), inputs, "{height}");
    }
}

#[tokio::test]
async fn a_payment_around_nu8_is_signed_for_the_upgrade_it_can_be_mined_in() {
    for (height, branch, expiry_height) in
        [(3_684_998, 0x7719_0ad9, 3_684_999), (3_684_999, 0x42e1_3092, 3_685_120)]
    {
        let node = Node::new();
        node.state.lock().height = height;
        let adapter = node.adapter().await;
        let unsigned = adapter.build_tx(&request()).await.unwrap();
        let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
        let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        assert_eq!(decoded.version(), TxVersion::V5);
        assert_eq!(u32::from(decoded.consensus_branch_id()), branch, "{height}");
        assert_eq!(u32::from(decoded.expiry_height()), expiry_height, "{height}");
    }
}

#[tokio::test]
async fn a_server_that_never_upgraded_to_nu8_signs_nothing() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.height = 3_684_999;
        state.branch = Some(String::from("77190ad9"));
    }
    let adapter = node.adapter().await;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This Zcash network upgrade is not supported. Update Jelly.",
    );
}

#[tokio::test]
async fn bug_a_payment_names_the_transparent_address_it_pays_beside_another_spelling() {
    for (to, receiver) in [(UNIFIED, "t1V9mnyk5Z5cTNMCkLbaDwSskgJZucTLdgW"), (TEX, RECIPIENT)] {
        let adapter = Node::new().adapter().await;
        let unsigned =
            adapter.build_tx(&TxRequest { to: to.to_owned(), ..request() }).await.unwrap();
        assert_eq!(unsigned.preview.to, to);
        let expected = format!(
            "This pays the transparent address {receiver}, which Activity shows instead. The \
             addresses and amount are public."
        );
        assert_eq!(unsigned.preview.warnings, [TxWarning::new(TxWarningKind::Note, expected)]);
        let signed = signed_and_discarded(&adapter, &unsigned).await;
        let paid = &signed.transparent_bundle().unwrap().vout()[0];
        assert_eq!(paid.script_pubkey().0.0, ENTRY.script_pubkey(receiver).unwrap());
    }
}

#[tokio::test]
async fn bug_a_coin_listed_without_its_confirmations_is_not_spent() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().coins[0].as_object_mut().unwrap().remove("confirmations");
    let quote = adapter.quote_fee(&request()).await;
    assert!(
        matches!(quote, Err(ChainError::Rpc(_))),
        "expected a coin that may still be in the mempool to be refused, got {quote:?}"
    );
}

#[tokio::test]
async fn an_amount_below_the_output_minimum_is_refused_without_asking_for_a_rebuild() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(1) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The amount of 0.00000001 ZEC is below the minimum output amount of 0.00000546 ZEC.",
    );
}

#[tokio::test]
async fn signing_refuses_a_changed_preview_payload_or_key() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let mut altered = unsigned.clone();
    altered.preview.amount = Amount::from_base_units(499_999);
    assert_refused(
        &adapter.sign_tx(&altered, &[key()]).unwrap_err(),
        "The Zcash payment no longer matches its preview.",
    );
    let wrong_key = Secp256k1Key::from_secret_bytes(&[9; 32]).unwrap().key_material();
    assert_refused(
        &adapter.sign_tx(&unsigned, &[wrong_key]).unwrap_err(),
        "The signing key does not own these Zcash inputs.",
    );
    altered = unsigned;
    altered.payload = TxPayload::new("built by another adapter");
    adapter.sign_tx(&altered, &[key()]).unwrap_err();
}

#[tokio::test]
async fn false_prevout_values_and_duplicate_outpoints_are_refused() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().coins[0]["value"] = "1000001".into();
    let error = adapter.quote_fee(&request()).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
    {
        let mut state = node.state.lock();
        state.coins[0]["value"] = "1000000".into();
        let duplicate = state.coins[0].clone();
        state.coins.as_array_mut().unwrap().push(duplicate);
    }
    let error = adapter.quote_fee(&request()).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
    node.state.lock().coins.as_array_mut().unwrap().pop();
    adapter.quote_fee(&request()).await.expect("neither answer was kept");
}

#[tokio::test]
async fn a_slightly_lagging_indexer_uses_its_own_tip_but_large_lag_is_refused() {
    let node = Node::new();
    node.state.lock().backend_lead_blocks = 3;
    let adapter = node.adapter().await;
    assert_eq!(adapter.quote_fee(&request()).await.unwrap().fee.base_units(), 10_000);
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let expiry = TxDetail::new("Expires after block", (HEIGHT + 41).to_string());
    assert!(unsigned.preview.details.contains(&expiry), "{:?}", unsigned.preview.details);
    node.state.lock().backend_lead_blocks = 11;
    node.outlast_kept_answers();
    assert_refused(
        &adapter.quote_fee(&request()).await.unwrap_err(),
        "The Zcash indexer is catching up. Try again shortly.",
    );
}

#[tokio::test]
async fn stale_nodes_unknown_upgrades_and_shielded_destinations_fail_closed() {
    let node = Node::new();
    let adapter = node.adapter().await;
    // Behind the clock, and ahead of it. A server that keeps counting up is not followed for good.
    for (block_age_secs, rising_blocks) in [(3_500, 1), (3_500, 0), (-3_500, 0)] {
        node.state.lock().block_age_secs = block_age_secs;
        node.state.lock().rising_blocks = rising_blocks;
        assert_refused(
            &adapter.build_tx(&request()).await.unwrap_err(),
            "The newest Zcash block does not match this computer's clock. Check the clock, or try \
             another endpoint.",
        );
    }
    node.state.lock().block_age_secs = 0;
    node.state.lock().branch = Some(String::from("ffffffff"));
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This Zcash network upgrade is not supported. Update Jelly.",
    );
    node.state.lock().branch = None;
    node.state.lock().is_synced = false;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "The Zcash endpoint is not synchronized. Try another endpoint.",
    );
    node.state.lock().is_synced = true;
    let mut request = request();
    request.to = String::from(
        "zs10lpewlejk9lvdnnx4jwf7vssstcag2whqxj8e6s38kdwu6xtsh85d25fhqcrt6fz9wpxvsw0nsl",
    );
    assert_refused(
        &adapter.build_tx(&request).await.unwrap_err(),
        "Jelly sends only to transparent Zcash addresses. Ask the recipient for one that starts \
         with t1, t3, or tex1.",
    );
}

#[tokio::test]
async fn a_send_from_many_coins_reads_their_transactions_in_pages() {
    // The six coins the payment spends are read, and the others are not.
    for (has_history_txs, single_reads) in [(true, 0), (false, 6)] {
        let node = Node::new();
        {
            let mut state = node.state.lock();
            let parent = *node.funding.transparent_bundle().unwrap().vin()[0].prevout().hash();
            let mut coins = Vec::new();
            for index in 0..40 {
                let value_zat = 100_000 + index;
                let paid = transaction(OutPoint::new(parent, 0), OWNER, value_zat);
                let txid = paid.txid().to_string();
                coins.push(json!({"txid":txid,"vout":0,"value":value_zat.to_string(),
                    "confirmations":21}));
                state.transactions.insert(txid.clone(), document(&paid, Some(HEIGHT - 20)));
                state.history.push(txid);
            }
            state.coins = Value::Array(coins);
            state.has_history_txs = has_history_txs;
        }
        let adapter = node.adapter().await;
        adapter.quote_fee(&request()).await.unwrap();
        assert_eq!(node.state.lock().single_reads, single_reads, "{has_history_txs}");
        adapter.quote_fee(&request()).await.unwrap();
        assert_eq!(node.state.lock().single_reads, single_reads, "a later quote reads none again");
    }
}

#[tokio::test]
async fn bug_a_payment_that_is_refused_looks_up_no_coin() {
    let node = Node::new();
    seed_coins(&node, &[(100_000, 21); 40]);
    let adapter = node.adapter().await;
    let fee = FeeSelection::Total { fee: Amount::from_base_units(10_000_000) };
    let fee_too_high = TxRequest { fee, ..request() };
    for refused in [paying(exactly(5_000_000)), paying(exactly(1)), fee_too_high] {
        adapter.quote_fee(&refused).await.unwrap_err();
        assert_eq!(node.state.lock().single_reads, 0, "{refused:?}");
    }
}

#[tokio::test]
async fn bug_a_custom_fee_can_reach_ten_times_the_zip_317_fee_once_revision_2_applies() {
    let node = Node::new();
    // ZIP 2009: from height 3590000 the marginal fee is 1000 and weight_ratio_cap is 10.
    node.state.lock().height = 3_590_000;
    let adapter = node.adapter().await;
    let mut request = request();
    assert_eq!(adapter.quote_fee(&request).await.unwrap().fee.base_units(), 2_000);
    request.fee = FeeSelection::Total { fee: Amount::from_base_units(20_000) };
    let quote = adapter.quote_fee(&request).await;
    assert!(
        quote.as_ref().is_ok_and(|quote| quote.fee.base_units() == 20_000),
        "expected a fee of ten times the conventional 2000 zatoshis, which a block template still \
         weighs in full, to be accepted, got {quote:?}"
    );
}

#[tokio::test]
async fn unconfirmed_change_is_spent_and_someone_elses_unconfirmed_payment_is_named_as_short() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().coins[0]["confirmations"] = 0.into();
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "0.01 ZEC of the balance comes from payments that are not confirmed yet. Send it once \
         they confirm.",
    );
    node.state.lock().coins[0]["confirmations"] = 1.into();
    node.outlast_kept_answers();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    adapter.quote_fee(&request()).await.expect_err("no endpoint lists the change yet");
    {
        let mut state = node.state.lock();
        let txid = signed.txid.value().to_owned();
        let sent = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        state.transactions.insert(txid.clone(), document(&sent, None));
        state.coins = json!([{"txid":txid,"vout":1,"value":"490000","confirmations":0}]);
    }
    let mut request = request();
    request.amount = SendAmount::Max;
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 480_000);
}

#[tokio::test]
async fn an_edit_and_the_review_reuse_what_a_quote_read_and_a_broadcast_reads_a_new_tip() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tip_reads = [Route::Status, Route::Block(HEIGHT)].map(|route| format!("{route:?}"));
    let coin_reads = [format!("{:?}", Route::Unspent(OWNER))];
    let reads = || take(&mut node.state.lock().reads);

    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    reads();
    adapter.quote_fee(&request()).await.unwrap();
    assert_eq!(reads(), coin_reads, "the pass left its tip");
    adapter.quote_fee(&paying(exactly(400_000))).await.unwrap();
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    assert!(reads().is_empty(), "nothing is asked twice");
    adapter.broadcast(&signed).await.unwrap();
    assert_eq!(reads(), tip_reads);
}

#[tokio::test]
async fn nothing_kept_outlasts_a_suspend_that_stopped_the_monotonic_clock() {
    let node = Node::new();
    let adapter = node.adapter().await;
    adapter.quote_fee(&request()).await.unwrap();
    node.state.lock().reads.clear();
    node.clock.set_unix_millis(node.clock.now_millis().unwrap() + 60_000);
    adapter.quote_fee(&request()).await.unwrap();
    let reads = [Route::Status, Route::Block(HEIGHT), Route::Unspent(OWNER)];
    assert_eq!(node.state.lock().reads, reads.map(|route| format!("{route:?}")));
}

#[tokio::test]
async fn a_payment_confirmed_between_two_passes_can_be_spent_right_after_the_second() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.coins[0]["confirmations"] = 0.into();
        state.balance = String::from("0");
        state.unconfirmed_balance = String::from("1000000");
    }
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    adapter.quote_fee(&request()).await.expect_err("the coin is not confirmed yet");
    {
        let mut state = node.state.lock();
        state.coins[0]["confirmations"] = 1.into();
        state.balance = String::from("1000000");
        state.unconfirmed_balance = String::from("0");
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    adapter.quote_fee(&request()).await.expect("the pass saw the balance change");
}

#[tokio::test]
async fn a_payment_is_not_built_on_a_tip_a_pass_turned_down() {
    let node = Node::new();
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.state.lock().height -= 1;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect_err("the endpoint is behind");
    node.state.lock().height += 1;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let expiry = TxDetail::new("Expires after block", (HEIGHT + 41).to_string());
    assert!(unsigned.preview.details.contains(&expiry), "{:?}", unsigned.preview.details);
}
