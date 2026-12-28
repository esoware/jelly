use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter as _, ChainError, Deadline, FeeLevel, FeeSelection, SendAmount, TxPayload,
    TxRequest, TxWarningKind, UnsignedTx,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, assert_refused},
};
use jelly_keypair::Secp256k1Key;
use jelly_zcash::{ENTRY, Route, ZcashAdapter, ZcashError, ZcashNode};
use serde_json::{Value, json};
use zcash_primitives::transaction::{Transaction, TxVersion};
use zcash_protocol::{TxId, consensus::BranchId};
use zcash_transparent::bundle::OutPoint;

use super::common::{
    HEIGHT, Node, OWNER, RECIPIENT, SCRIPT_HASH, document, key, pay_to_owner_pubkey, request,
    transaction, watched,
};

const REWARDS_ONLY: &str = "0.01 ZEC of the balance is mining rewards, which Jelly cannot send. To \
                            move them, restore this wallet in one that can shield coins.";

const CLOCK_OR_ENDPOINT: &str = "The newest Zcash block your endpoints report does not match this \
                                 computer's clock. Check the clock, or try another endpoint.";

#[tokio::test]
async fn quotes_builds_signs_and_broadcasts_a_v5_transparent_payment() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let request = request();
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 2_000);
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 500_000);
    assert_eq!(unsigned.preview.fee, quote.fee);
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    assert_eq!(decoded.version(), TxVersion::V5);
    assert_eq!(decoded.txid().to_string(), signed.txid.value());
    assert_eq!(u32::from(decoded.expiry_height()), HEIGHT + 121);
    assert!(decoded.sapling_bundle().is_none());
    assert!(decoded.orchard_bundle().is_none());
    let bundle = decoded.transparent_bundle().unwrap();
    assert_eq!(bundle.vin().len(), 1);
    assert_eq!(bundle.vout().len(), 2);
    assert_eq!(u64::from(bundle.vout()[0].value()), 500_000);
    assert_eq!(u64::from(bundle.vout()[1].value()), 498_000);
    adapter.broadcast(&signed).await.unwrap();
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
        998_000
    );
    let unsigned = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    assert_eq!(decoded.transparent_bundle().unwrap().vout().len(), 1);
    assert_eq!(decoded.transparent_bundle().unwrap().vout()[0].script_pubkey().0.0.len(), 23);
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(997_700) };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.fee.base_units(), 2_300);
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
    assert_eq!(quote.custom, Some(FeeSelection::Total { fee: Amount::from_base_units(2_000) }));
    let levels: Vec<(FeeLevel, u128)> =
        quote.levels.iter().map(|row| (row.level, row.fee.base_units())).collect();
    assert_eq!(levels, [(FeeLevel::Normal, 2_000)]);

    request.fee = FeeSelection::Total { fee: Amount::from_base_units(1_999) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The fee of 0.00001999 ZEC is below the ZIP 317 fee of 0.00002 ZEC for this payment.",
    );
    request.fee = FeeSelection::Total { fee: Amount::from_base_units(20_001) };
    assert_refused(
        &adapter.quote_fee(&request).await.unwrap_err(),
        "The fee can be at most 0.0002 ZEC for this payment. A higher fee confirms no sooner.",
    );

    request.fee = FeeSelection::Total { fee: Amount::from_base_units(20_000) };
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 20_000);
    assert_eq!(quote.levels[0].fee.base_units(), 2_000);
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.fee.base_units(), 20_000);
    assert!(
        unsigned
            .preview
            .details
            .iter()
            .any(|row| row.label == "ZIP 317 fee" && row.value == "0.00002 ZEC"),
        "{:?}",
        unsigned.preview.details
    );
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let bundle = decoded.transparent_bundle().unwrap();
    assert_eq!(u64::from(bundle.vout()[1].value()), 480_000, "the change pays the custom fee");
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
    assert_eq!(quote.fee.base_units(), 3_000);
    assert_eq!(quote.max_amount.unwrap().base_units(), 27_000);
    let reward = transaction(OutPoint::NULL, OWNER, 1_000_000);
    let txid = reward.txid().to_string();
    node.state.lock().transactions.insert(txid.clone(), document(&reward, Some(1)));
    node.state.lock().coins =
        json!([{"txid":txid,"vout":0,"value":"1000000","confirmations":HEIGHT}]);
    assert_refused(&adapter.quote_fee(&request).await.unwrap_err(), REWARDS_ONLY);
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
            quote.max_amount == Some(Amount::from_base_units(1_000_000 - 2_000))
        }),
        "expected only the 1000000 zatoshi key-hash coin to be spent when Blockbook also lists a \
         pay-to-pubkey output for the address, got {quote:?}"
    );
}

/// Mines `tx`, or leaves it in the mempool, and lists its first output for the owner.
fn listed(node: &Node, tx: &Transaction, value_zat: u64, confirmations: u32) -> Value {
    let txid = tx.txid().to_string();
    let height = (confirmations > 0).then(|| HEIGHT + 1 - confirmations);
    node.state.lock().transactions.insert(txid.clone(), document(tx, height));
    json!({"txid":txid,"vout":0,"value":value_zat.to_string(),"confirmations":confirmations})
}

#[tokio::test]
async fn bug_a_payment_names_every_kind_of_coin_it_cannot_spend() {
    let node = Node::new();
    let gift = pay_to_owner_pubkey(OutPoint::new([46; 32], 0), 10_000);
    let gift = listed(&node, &gift, 10_000, 1);
    node.state.lock().coins.as_array_mut().unwrap().push(gift.clone());
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
    let warning = "This leaves out 0.0001 ZEC in pay-to-pubkey outputs, an old type that Jelly \
                   cannot spend.";
    let warnings = &unsigned.preview.warnings;
    assert!(warnings.iter().any(|entry| entry.message == warning), "{warnings:?}");
    adapter.pending_tracker().unwrap().discard(&unsigned).await.unwrap();
    let named = "0.0001 ZEC of the balance is in pay-to-pubkey outputs, an old type that Jelly \
                 cannot spend.";
    let refused = adapter.build_tx(&paying(exactly(1_000_000))).await.unwrap_err();
    assert_refused(&refused, named);

    // With nothing else to spend, the wallet is not told that it holds nothing.
    node.state.lock().coins = json!([gift.clone()]);
    for amount in [SendAmount::Max, exactly(50_000_000)] {
        assert_refused(&adapter.build_tx(&paying(amount)).await.unwrap_err(), named);
    }

    let reward = transaction(OutPoint::NULL, OWNER, 30_000);
    let reward = listed(&node, &reward, 30_000, 201);
    let incoming = transaction(OutPoint::new([45; 32], 0), OWNER, 20_000);
    let incoming = listed(&node, &incoming, 20_000, 0);
    node.state.lock().coins = json!([gift, reward, incoming]);
    let refused = adapter.build_tx(&paying(exactly(10_000))).await.unwrap_err();
    let waiting = "0.0002 ZEC of the balance comes from payments that are not confirmed yet. Send \
                   it once they confirm.";
    assert_refused(&refused, waiting);
    let refused = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap_err();
    assert_refused(&refused, waiting);
    let refused = adapter.build_tx(&paying(exactly(40_000))).await.unwrap_err();
    assert_refused(
        &refused,
        &format!(
            "{waiting} 0.0003 ZEC of the balance is mining rewards, which Jelly cannot send. To \
             move them, restore this wallet in one that can shield coins. {named}"
        ),
    );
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
async fn a_payment_to_a_unified_address_names_the_transparent_receiver_it_pays() {
    let unified = "u1l8xunezsvhq8fgzfl7404m450nwnd76zshscn6nfys7vyz2ywyh4cc5daaq0c7q2su5lqfh23sp7fk\
                   f3kt27ve5948mzpfdvckzaect2jtte308mkwlycj2u0eac077wu70vqcetkxf";
    let node = Node::new();
    let adapter = node.adapter().await;
    let request = TxRequest { to: unified.to_owned(), ..request() };
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.to, unified);
    let receiver = "t1V9mnyk5Z5cTNMCkLbaDwSskgJZucTLdgW";
    assert_eq!(
        unsigned.preview.warnings[0].message,
        format!(
            "Jelly pays the transparent receiver of this unified address, {receiver}. The addresses \
             and amount are public."
        )
    );
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    let decoded = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
    let paid = &decoded.transparent_bundle().unwrap().vout()[0];
    assert_eq!(paid.script_pubkey().0.0, ENTRY.script_pubkey(receiver).unwrap());
    adapter.broadcast(&signed).await.unwrap();
}

#[tokio::test]
async fn signing_refuses_a_changed_preview_a_foreign_payload_or_another_key() {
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
    assert_refused(
        &adapter.sign_tx(&altered, &[key()]).unwrap_err(),
        "The Zcash payment is not valid. Build it again.",
    );
}

#[tokio::test]
async fn a_false_coin_value_is_corrected_and_a_duplicate_outpoint_is_refused() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().coins[0]["value"] = "1000001".into();
    let quote = adapter.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(quote.max_amount.unwrap().base_units(), 998_000);
    {
        let mut state = node.state.lock();
        state.coins[0]["value"] = "1000000".into();
        let duplicate = state.coins[0].clone();
        state.coins.as_array_mut().unwrap().push(duplicate);
    }
    let error = adapter.quote_fee(&request()).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
}

#[tokio::test]
async fn a_slightly_lagging_indexer_uses_its_own_tip_but_large_lag_is_refused() {
    let node = Node::new();
    node.state.lock().backend_lead_blocks = 3;
    let adapter = node.adapter().await;
    assert_eq!(adapter.quote_fee(&request()).await.unwrap().fee.base_units(), 2_000);
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = signed_and_discarded(&adapter, &unsigned).await;
    assert_eq!(u32::from(signed.expiry_height()), HEIGHT + 121, "120 blocks after the next");
    node.state.lock().backend_lead_blocks = 11;
    assert_refused(
        &adapter.quote_fee(&request()).await.unwrap_err(),
        "The Zcash indexer is catching up. Try again shortly.",
    );
}

#[tokio::test]
async fn stale_nodes_unknown_upgrades_and_shielded_destinations_fail_closed() {
    let node = Node::new();
    let adapter = node.adapter().await;
    // Behind the clock, and ahead of it.
    for block_age_secs in [3_500, -3_500] {
        node.state.lock().block_age_secs = block_age_secs;
        assert_refused(&adapter.build_tx(&request()).await.unwrap_err(), CLOCK_OR_ENDPOINT);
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
    for (destination, message) in [
        (
            "zs10lpewlejk9lvdnnx4jwf7vssstcag2whqxj8e6s38kdwu6xtsh85d25fhqcrt6fz9wpxvsw0nsl",
            "Jelly sends only to transparent Zcash addresses. Ask the recipient for one that \
             starts with t1, t3, or tex1.",
        ),
        (
            "zcash:?address.1=ignored",
            "This Zcash payment request needs something Jelly cannot send. Ask the recipient for \
             a plain address.",
        ),
    ] {
        let mut request = request();
        request.to = destination.to_owned();
        assert_refused(&adapter.build_tx(&request).await.unwrap_err(), message);
    }
}

/// Reports a higher block at every look, and always serves an old one.
#[derive(Debug)]
struct RisingNode {
    node: Arc<Node>,
    reads: AtomicUsize,
}

#[async_trait]
impl ZcashNode for RisingNode {
    async fn get(&self, route: Route<'_>) -> Result<Value, ZcashError> {
        let reads = self.reads.fetch_add(1, Ordering::SeqCst);
        assert!(reads < 100, "the signing tip is still being looked for");
        if matches!(route, Route::Status) {
            self.node.state.lock().height += 1;
        }
        self.node.get(route).await
    }

    async fn broadcast(&self, raw_hex: &str) -> Result<String, ZcashError> {
        self.node.broadcast(raw_hex).await
    }
}

#[tokio::test]
async fn bug_a_server_that_keeps_counting_up_does_not_hold_up_a_send_for_good() {
    let node = Node::new();
    node.state.lock().block_age_secs = 3_500;
    let rising = RisingNode { node: Arc::clone(&node), reads: AtomicUsize::new(0) };
    let cursors = Arc::<MemoryCursorStore>::clone(&node.cursors);
    let adapter =
        ZcashAdapter::new(Arc::new(rising), cursors, Arc::<FakeClock>::clone(&node.clock));
    adapter.set_watch_set(&[watched()]).await.unwrap();
    assert_refused(&adapter.quote_fee(&request()).await.unwrap_err(), CLOCK_OR_ENDPOINT);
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
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    {
        let mut state = node.state.lock();
        let txid = signed.txid.value().to_owned();
        let sent = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        state.transactions.insert(txid.clone(), document(&sent, None));
        state.coins = json!([{"txid":txid,"vout":1,"value":"498000","confirmations":0}]);
    }
    let mut request = request();
    request.amount = SendAmount::Max;
    let unsigned = adapter.build_tx(&request).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 496_000);
}

/// Before ZIP 2009 cut the marginal fee from 5000 zatoshis to 1000.
const FIVE_THOUSAND_ZAT_HEIGHT: u32 = 3_589_000;

/// Coins of these values, each paid to the owner by a transaction of its own.
fn seed_coins(node: &Node, values_zat: &[u64]) {
    let mut state = node.state.lock();
    let mut coins = Vec::new();
    for (index, &value_zat) in (0..).zip(values_zat) {
        let paid = transaction(OutPoint::new([44; 32], index), OWNER, value_zat);
        let txid = paid.txid().to_string();
        state.transactions.insert(txid.clone(), document(&paid, Some(HEIGHT - 20)));
        coins.push(json!({"txid":txid,"vout":0,"value":value_zat.to_string(),"confirmations":21}));
    }
    state.coins = Value::Array(coins);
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
async fn a_small_coin_becomes_worth_spending_in_the_block_the_fee_drops() {
    let node = Node::new();
    seed_coins(&node, &[100_000, 50_000, 3_000]);
    let adapter = node.adapter().await;
    // ZIP 2009 lowers the fee for blocks from 3590000 on.
    for (height, inputs, max_zat) in [(3_589_998, 2, 140_000), (3_589_999, 3, 150_000)] {
        node.state.lock().height = height;
        let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
        assert_eq!(unsigned.preview.amount.base_units(), max_zat, "{height}");
        let signed = signed_and_discarded(&adapter, &unsigned).await;
        assert_eq!(signed.transparent_bundle().unwrap().vin().len(), inputs, "{height}");
    }
}

#[tokio::test]
async fn sixteen_mainnet_coins_send_the_maximum_the_network_mined() {
    // Mainnet transaction 092379d65d9b33be1322b2833e20cb573f87e49f73a3537c172354453dcee3a4.
    let node = Node::new();
    seed_coins(
        &node,
        &[
            7_000, 1_505_490, 7_100, 7_200, 7_300, 7_400, 7_500, 7_600, 7_700, 7_800, 7_900, 8_000,
            8_001, 8_002, 8_003, 8_004,
        ],
    );
    node.state.lock().height = FIVE_THOUSAND_ZAT_HEIGHT;
    let adapter = node.adapter().await;
    let quote = adapter.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(quote.fee.base_units(), 80_000);
    assert_eq!(quote.max_amount.unwrap().base_units(), 1_540_000);
}

#[tokio::test]
async fn coins_worth_no_more_than_the_fee_they_add_are_left_alone() {
    let node = Node::new();
    seed_coins(&node, &[1_000_000, 600, 600, 600, 600, 600]);
    node.state.lock().height = FIVE_THOUSAND_ZAT_HEIGHT;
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
        seed_coins(&node, &[1_000_000, 6_000, third_zat]);
        let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
        let signed = signed_and_discarded(&adapter, &unsigned).await;
        assert_eq!(signed.transparent_bundle().unwrap().vin().len(), inputs, "{third_zat}");
    }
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
    seed_coins(&node, &[1_000_000, 1_100_000, 600]);
    node.state.lock().coins[0]["confirmations"] = 60.into();
    node.state.lock().coins[1]["confirmations"] = 1.into();
    let adapter = node.adapter().await;
    assert_eq!(spent(&node, &adapter, 500_000).await, [1_000_000]);
    assert_eq!(
        spent(&node, &adapter, 1_500_000).await,
        [1_000_000, 1_100_000],
        "the 600 adds nothing"
    );
}

#[tokio::test]
async fn bug_unconfirmed_change_is_spent_last() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    seed_coins(&node, &[200_000]);
    {
        let mut state = node.state.lock();
        let txid = signed.txid.value().to_owned();
        let sent = Transaction::read(signed.raw.as_bytes(), BranchId::Sprout).unwrap();
        state.transactions.insert(txid.clone(), document(&sent, None));
        state.coins[0]["confirmations"] = 1.into();
        let change = json!({"txid":txid,"vout":1,"value":"498000","confirmations":0});
        state.coins.as_array_mut().unwrap().push(change);
    }
    assert_eq!(spent(&node, &adapter, 100_000).await, [200_000]);
    assert_eq!(spent(&node, &adapter, 300_000).await, [200_000, 498_000]);
}

#[tokio::test]
async fn bug_a_payment_reads_only_the_transactions_of_the_coins_it_spends() {
    let node = Node::new();
    seed_coins(&node, &[1_000_000; 20]);
    node.state.lock().has_history_txs = false;
    let adapter = node.adapter().await;
    assert_eq!(spent(&node, &adapter, 1_500_000).await, [1_000_000, 1_000_000]);
    assert_eq!(node.state.lock().single_reads, 2);
}

#[tokio::test]
async fn mining_rewards_a_sync_found_are_named_and_never_read_for_a_payment() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        for value_zat in 2_000_000..2_000_120 {
            let reward = transaction(OutPoint::NULL, OWNER, value_zat);
            let txid = reward.txid().to_string();
            state.transactions.insert(txid.clone(), document(&reward, Some(HEIGHT - 200)));
            state.coins.as_array_mut().unwrap().push(json!({"txid":txid,"vout":0,
                "value":value_zat.to_string(),"confirmations":201}));
            state.history.push(txid);
        }
    }
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    // A restart leaves only the stored history to tell them from other coins.
    let adapter = node.adapter().await;
    node.state.lock().height += 20;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.state.lock().has_history_txs = false;
    node.state.lock().single_reads = 0;
    assert_eq!(spent(&node, &adapter, 500_000).await, [1_000_000]);
    assert_eq!(node.state.lock().single_reads, 1);

    let refused = adapter.build_tx(&paying(exactly(3_000_000))).await.unwrap_err();
    assert_refused(
        &refused,
        "2.4000714 ZEC of the balance is mining rewards, which Jelly cannot send. To move them, \
         restore this wallet in one that can shield coins.",
    );
    let refused = adapter.build_tx(&paying(exactly(300_000_000))).await.unwrap_err();
    assert!(matches!(refused, ChainError::InsufficientFunds { .. }), "{refused:?}");
    let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 998_000);
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.message
            == "This leaves out 2.4000714 ZEC of mining rewards, which Jelly cannot send. To move \
                them, restore this wallet in one that can shield coins."),
        "{:?}",
        unsigned.preview.warnings
    );
    adapter.sign_tx(&unsigned, &[key()]).unwrap();
}

#[tokio::test]
async fn mining_rewards_no_sync_has_found_yet_are_passed_over_a_page_at_a_time() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        for value_zat in 2_000_000..2_000_090 {
            let reward = transaction(OutPoint::NULL, OWNER, value_zat);
            let txid = reward.txid().to_string();
            state.transactions.insert(txid.clone(), document(&reward, Some(HEIGHT - 200)));
            state.coins.as_array_mut().unwrap().push(json!({"txid":txid,"vout":0,
                "value":value_zat.to_string(),"confirmations":201}));
            state.history.push(txid);
        }
        state.coins[0]["confirmations"] = 201.into();
    }
    let adapter = node.adapter().await;
    assert_eq!(spent(&node, &adapter, 500_000).await, [1_000_000]);
    let single_reads = node.state.lock().single_reads;
    assert!(single_reads <= 2, "{single_reads} of 90 rewards were read on their own");
}

#[tokio::test]
async fn a_payment_of_the_maximum_names_what_is_not_confirmed_yet() {
    let node = Node::new();
    seed_coins(&node, &[1_000_000, 300_000]);
    node.state.lock().coins[1]["confirmations"] = 0.into();
    let adapter = node.adapter().await;
    let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(unsigned.preview.amount.base_units(), 998_000);
    let expected = "This leaves out 0.003 ZEC from payments that are not confirmed yet. Send it \
                    once they confirm.";
    assert!(unsigned.preview.warnings.iter().any(|warning| warning.message == expected));
}

#[tokio::test]
async fn bug_a_payment_of_the_maximum_spends_the_largest_coins_one_payment_can_hold() {
    let node = Node::new();
    let values_zat: Vec<u64> = (0..607).map(|index| 100_000 + index).collect();
    seed_coins(&node, &values_zat);
    let adapter = node.adapter().await;
    let largest_zat: u64 = values_zat[7..].iter().sum();

    let exact = adapter.build_tx(&paying(exactly(40_000_000))).await.unwrap();
    assert_eq!(exact.preview.amount.base_units(), 40_000_000);
    adapter.pending_tracker().unwrap().discard(&exact).await.unwrap();
    assert_refused(
        &adapter.build_tx(&paying(exactly(60_000_000))).await.unwrap_err(),
        "These addresses have too many inputs for one payment. Send a smaller amount first.",
    );

    let quote = adapter.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    // 600 inputs of 150 bytes, and an action covers 160.
    assert_eq!(quote.fee.base_units(), 563_000);
    assert_eq!(quote.max_amount.unwrap().base_units(), u128::from(largest_zat) - 563_000);
    let unsigned = adapter.build_tx(&paying(SendAmount::Max)).await.unwrap();
    let expected = "One transaction can't spend every coin, so this leaves out 7 coins holding \
                    0.00700021 ZEC. Send the maximum again to move them.";
    assert!(
        unsigned.preview.warnings.iter().any(|warning| warning.message == expected),
        "{:?}",
        unsigned.preview.warnings
    );
    let signed = adapter.sign_tx(&unsigned, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let restarted = node.adapter().await;
    let rest = restarted.quote_fee(&paying(SendAmount::Max)).await.unwrap();
    assert_eq!(rest.max_amount.unwrap().base_units(), 700_021 - 7_000);
}

#[tokio::test]
async fn an_ordinary_payment_has_no_warnings() {
    let adapter = Node::new().adapter().await;
    assert_eq!(adapter.build_tx(&request()).await.unwrap().preview.warnings, []);
}
