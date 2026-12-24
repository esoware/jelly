use alloy::hex;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, CustomToken, FeeLevel, FeeQuote,
    FeeSelection, SendAmount, SignedTx, TxDirection, TxId, TxOutcome, TxWarningKind, UnsignedTx,
    test_util::TxRequestBuilder,
};
use jelly_evm::Method;

use crate::common::{
    ARBITRUM, AVALANCHE, Answer, DEEP_ETHEREUM, ETH, GWEI, Harness, PEER, SIGNER, Setup, TEST_KEY,
    custom_fee, detail, evm_fee, fixture, gwei_text, key_material, payment, pinned, quantity,
    receipt_for, sheet, watched, word,
};

const NONCE: u64 = 7;
const CAP_WEI: u128 = 30 * GWEI;
const TIP_WEI: u128 = GWEI;

struct Sent {
    harness: Harness,
    signed: SignedTx,
}

async fn sent() -> Sent {
    sent_with(Setup::default()).await
}

async fn sent_with(setup: Setup) -> Sent {
    let harness = Harness::signer(setup, NONCE).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    let signed = harness.send(&payment(PEER, NONCE)).await;
    Sent { harness, signed }
}

impl Sent {
    async fn quote(&self, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        let bump = self.harness.adapter.fee_bump().expect("ethereum can replace a transaction");
        bump.quote_bump(&self.signed.txid, fee).await
    }

    async fn bump(&self, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        let bump = self.harness.adapter.fee_bump().expect("ethereum can replace a transaction");
        bump.build_bump(&self.signed.txid, fee).await
    }

    async fn quote_cancel(&self, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        let cancel = self.harness.adapter.tx_cancel().expect("ethereum can cancel");
        cancel.quote_cancel(&self.signed.txid, fee).await
    }

    async fn cancel(&self, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        let cancel = self.harness.adapter.tx_cancel().expect("ethereum can cancel");
        cancel.build_cancel(&self.signed.txid, fee).await
    }

    async fn send(&self, unsigned: &UnsignedTx) -> SignedTx {
        let signed = self
            .harness
            .adapter
            .sign_tx(unsigned, &[key_material(TEST_KEY)])
            .expect("the replacement signs");
        self.harness
            .node
            .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
        self.harness.adapter.broadcast(&signed).await.expect("the replacement goes out");
        signed
    }
}

#[tokio::test]
async fn a_normal_quote_clears_what_the_node_charges_to_replace() {
    let sent = sent().await;
    let quote = sent.quote(&FeeSelection::NORMAL).await.unwrap();

    let min_cap = CAP_WEI * 110 / 100;
    let min_tip = TIP_WEI * 110 / 100;
    let (_, cap, tip) = custom_fee(&quote);
    assert!(cap >= min_cap, "{cap} is below {min_cap}");
    assert!(tip >= min_tip, "{tip} is below {min_tip}");
}

#[tokio::test]
async fn a_quoted_custom_fee_sent_straight_back_builds_at_its_price() {
    let sent = sent().await;
    let quote = sent.quote(&FeeSelection::NORMAL).await.unwrap();

    let custom = quote.custom.expect("an evm quote names its custom fee");
    let replacement = sent.bump(&custom).await.unwrap();
    assert_eq!(replacement.preview.fee, quote.fee);
    assert_eq!(replacement.preview.to, PEER, "the recipient is never guessed at");
    assert_eq!(replacement.preview.from, [SIGNER]);
    assert_eq!(replacement.preview.amount.base_units(), ETH, "the payment is untouched");
    assert_eq!(replacement.chain(), ChainId::Ethereum);
}

/// The recorded normal level tips 1.94 gwei under a 16.34 gwei cap, so only the cap
/// rises to the floor.
#[tokio::test]
async fn a_normal_replacement_pays_the_normal_level_raised_to_the_floor() {
    let sent = sent().await;
    let replacement = sent.bump(&FeeSelection::NORMAL).await.unwrap();
    let details = &replacement.preview.details;
    assert_eq!(detail(details, "Nonce"), NONCE.to_string(), "the slot is reused");
    assert_eq!(
        detail(details, "Max fee per gas"),
        format!("{} ({} wei)", gwei_text(33 * GWEI), 33 * GWEI),
        "a tenth above the thirty gwei the original pays"
    );
    assert_eq!(
        detail(details, "Max priority fee per gas"),
        format!("{} ({} wei)", gwei_text(1_940_000_000), 1_940_000_000u128),
        "the market tip, above a tenth over the original's one gwei"
    );
}

#[tokio::test]
async fn a_replacement_at_a_level_takes_that_levels_tip_and_quotes_every_level_raised() {
    let sent = sent().await;
    let quote = sent.quote(&FeeSelection::Level { level: FeeLevel::Slow }).await.unwrap();
    let (_, cap, tip) = custom_fee(&quote);
    assert_eq!(
        (cap, tip),
        (33 * GWEI, 1_100_000_000),
        "the slow tip is under the floor, so both halves are the floor"
    );
    let levels: Vec<FeeLevel> = quote.levels.iter().map(|row| row.level).collect();
    assert_eq!(levels, FeeLevel::ALL);
    assert_eq!(quote.levels[0].fee, quote.fee, "the slow row is what the slow replacement pays");

    let fast = sent.bump(&FeeSelection::Level { level: FeeLevel::Fast }).await.unwrap();
    assert_eq!(
        detail(&fast.preview.details, "Max priority fee per gas"),
        format!("{} ({} wei)", gwei_text(2_940_000_000), 2_940_000_000u128)
    );
}

#[tokio::test]
async fn a_quote_resolves_the_replacement_once() {
    let sent = sent().await;
    sent.harness.node.forget_calls();
    sent.quote(&FeeSelection::NORMAL).await.unwrap();
    assert_eq!(sent.harness.node.calls_to(Method::GetTransactionCount).len(), 1);
    assert_eq!(sent.harness.node.calls_to(Method::FeeHistory).len(), 1);
    assert_eq!(sent.harness.node.calls_to(Method::EstimateGas).len(), 1);
}

#[tokio::test]
async fn a_replacement_that_does_not_outbid_the_original_is_refused() {
    let sent = sent().await;
    let underpriced = evm_fee(Some(21_000), Some(20 * GWEI), Some(TIP_WEI));
    let error = sent.quote(&underpriced).await.expect_err("a replacement has to pay more");
    assert!(
        matches!(error, ChainError::InvalidInput { detail: ref text, .. } if text.contains("set at least")),
        "the quote refuses it before review: {error:?}"
    );
    let error = sent
        .bump(&evm_fee(Some(21_000), Some(CAP_WEI), Some(TIP_WEI)))
        .await
        .expect_err("a replacement has to pay more");
    assert!(error.to_string().contains("set at least"), "{error}");
}

#[tokio::test]
async fn a_replacement_at_a_custom_fee_keeps_the_originals_slot_and_call() {
    let sent = sent().await;
    let custom = evm_fee(Some(21_000), Some(100 * GWEI), Some(10 * GWEI));
    let replacement = sent.bump(&custom).await.unwrap();
    let details = &replacement.preview.details;
    assert_eq!(
        detail(details, "Nonce"),
        NONCE.to_string(),
        "the slot came from the transaction, not from the caller"
    );
    assert_eq!(detail(details, "Calldata"), "None", "and neither did the call");
    assert_eq!(replacement.preview.to, PEER);
    assert_eq!(replacement.preview.amount.base_units(), ETH);
}

#[tokio::test]
async fn a_send_of_a_token_removed_since_can_still_be_sped_up_and_canceled() {
    let contract = "0x4d224452801ACEd8B2F0aebE155379bb5D594381";
    let added = CustomToken::new(ChainId::Ethereum, contract, 18).unwrap();
    let signer = [watched(7, ChainId::Ethereum, SIGNER)];
    let harness = Harness::signer(Setup::default(), NONCE).await.carrying(&[added]);
    harness.watch(&signer).await.unwrap();
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(65_000)));
    harness.node.always(Method::Call, Answer::ok(&word(3 * ETH)));
    let asset = AssetId::Token(added.into());
    let signed = harness.send(&pinned(PEER, asset, ETH, CAP_WEI, TIP_WEI, 65_000)).await;

    let harness = harness.carrying(&[]);
    harness.watch(&signer).await.unwrap();
    let sent = Sent { harness, signed };
    let replacement = sent.bump(&FeeSelection::NORMAL).await.unwrap().preview;
    assert_eq!((replacement.asset, replacement.amount.base_units()), (asset, ETH));
    assert_eq!(replacement.to, PEER);
    assert_eq!(detail(&replacement.details, "Transaction to"), contract);
    let cancel = sent.cancel(&FeeSelection::NORMAL).await.unwrap().preview;
    assert_eq!(cancel.asset, AssetId::Native(ChainId::Ethereum));

    let fresh = pinned(PEER, asset, ETH, CAP_WEI, TIP_WEI, 65_000);
    sent.harness.adapter.build_tx(&fresh).await.expect_err("only the sent one still goes out");
}

#[tokio::test]
async fn a_transaction_this_adapter_is_not_following_cannot_be_replaced() {
    let sent = sent().await;
    let stranger = TxId::new(ChainId::Ethereum, format!("0x{}", "ab".repeat(32)));
    sent.bump(&FeeSelection::NORMAL).await.expect("the wallet's own send is replaceable");

    let bump = sent.harness.adapter.fee_bump().expect("ethereum can replace a transaction");
    let refused = bump
        .quote_bump(&stranger, &FeeSelection::NORMAL)
        .await
        .expect_err("it is not ours to replace");
    assert!(refused.to_string().contains("not pending in this wallet"), "{refused}");
    let refused = bump
        .build_bump(&stranger, &FeeSelection::NORMAL)
        .await
        .expect_err("it is not ours to replace");
    assert!(refused.to_string().contains("not pending in this wallet"), "{refused}");
}

#[tokio::test]
async fn a_transaction_a_pass_has_seen_in_a_block_cannot_be_replaced() {
    let sent = sent_with(Setup::on(&DEEP_ETHEREUM).one_window()).await;
    let harness = &sent.harness;

    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(sent.signed.txid.value(), 18_000_001)),
    );
    harness.sync().await.unwrap();
    assert_eq!(harness.adapter.in_flight(), 1, "it is still watched");

    let refused = sent
        .quote(&FeeSelection::NORMAL)
        .await
        .expect_err("a confirmed transaction has no slot to reuse");
    assert!(refused.to_string().contains("already confirmed"), "{refused}");
    let refused = sent
        .bump(&FeeSelection::NORMAL)
        .await
        .expect_err("a confirmed transaction has no slot to reuse");
    assert!(refused.to_string().contains("already confirmed"), "{refused}");
}

#[tokio::test]
async fn a_replaced_send_is_settled_as_replaced_once_its_replacement_is_final() {
    let sent = sent_with(Setup::default().one_window()).await;
    let harness = &sent.harness;
    let replacement = sent.bump(&FeeSelection::NORMAL).await.unwrap();
    let signed = harness.adapter.sign_tx(&replacement, &[key_material(TEST_KEY)]).unwrap();
    harness
        .node
        .always(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    harness.adapter.broadcast(&signed).await.unwrap();
    harness.drain();

    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    // The original has no receipt, and the replacement is mined deep.
    harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.on(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(signed.txid.value(), 18_000_001)),
    );
    harness.sync().await.unwrap();

    let records = harness.records();
    let original = records.iter().find(|record| record.txid == sent.signed.txid);
    assert!(
        original.is_some_and(|record| record.outcome == TxOutcome::Replaced
            && record.amount == Amount::ZERO
            && record.fee == Some(Amount::ZERO)),
        "once its replacement is final the original can never confirm: {records:?}"
    );
    assert_eq!(harness.adapter.in_flight(), 0, "neither is watched any more");
}

#[tokio::test]
async fn a_cancel_sends_nothing_to_its_own_sender_in_the_originals_slot() {
    let sent = sent().await;
    sent.harness.node.forget_calls();
    let cancel = sent.cancel(&FeeSelection::NORMAL).await.unwrap();
    let preview = &cancel.preview;
    assert_eq!(preview.from, [SIGNER]);
    assert_eq!(preview.to, SIGNER, "a cancel pays the sender itself");
    assert_eq!(preview.amount, Amount::ZERO);
    assert_eq!(preview.asset, AssetId::Native(ChainId::Ethereum));
    assert_eq!(detail(&preview.details, "Nonce"), NONCE.to_string(), "the slot is reused");
    assert_eq!(detail(&preview.details, "Calldata"), "None");
    assert_eq!(detail(&preview.details, "Value in wei"), "0");
    assert_eq!(detail(&preview.details, "Gas limit source"), "Estimated by the node");
    assert_eq!(
        detail(&preview.details, "Max fee per gas"),
        format!("{} ({} wei)", gwei_text(33 * GWEI), 33 * GWEI),
        "a cancel clears the floor a speed-up must"
    );
    let replacement = preview
        .warnings
        .iter()
        .find(|warning| warning.kind == TxWarningKind::Replacement)
        .expect("a cancel is a replacement");
    assert!(replacement.message.starts_with("This cancels the transaction at nonce 7"));
    assert!(
        preview.warnings.iter().all(|warning| !warning.message.contains("amount is zero")
            && !warning.message.contains("same address")),
        "a cancel is meant to move nothing to itself: {:?}",
        preview.warnings
    );

    let estimates = sent.harness.node.calls_to(Method::EstimateGas);
    let [estimate] = estimates.as_slice() else { panic!("one estimate: {estimates:?}") };
    let params = estimate.params.to_ascii_lowercase();
    assert!(params.contains(&format!(r#""to":"{}""#, SIGNER.to_ascii_lowercase())), "{params}");
    assert!(!params.contains("value") && !params.contains("input"), "{params}");
}

#[tokio::test]
async fn a_cancel_of_a_call_drops_its_calldata() {
    let harness = Harness::signer(Setup::default(), NONCE).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(50_000)));
    let mut call = payment(PEER, NONCE);
    call.fee = evm_fee(Some(50_000), Some(CAP_WEI), Some(TIP_WEI));
    call.nonce = None;
    call.data = Some(String::from("0xd0e30db0"));
    let signed = harness.send(&call).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));

    let cancel = harness.adapter.tx_cancel().expect("ethereum can cancel");
    let unsigned = cancel.build_cancel(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    assert_eq!(detail(&unsigned.preview.details, "Calldata"), "None");
    assert_eq!(detail(&unsigned.preview.details, "Transaction to"), SIGNER);
    assert_eq!(detail(&unsigned.preview.details, "Gas limit"), "21000");
}

#[tokio::test]
async fn an_arbitrum_cancel_pays_the_gas_its_estimate_names() {
    let harness = Harness::new(Setup::on(ARBITRUM));
    harness.watch(&[watched(7, ChainId::Arbitrum, SIGNER)]).await.unwrap();
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(u128::from(NONCE))));
    harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    let original = TxRequestBuilder::new(
        7,
        PEER,
        AssetId::Native(ChainId::Arbitrum),
        Amount::from_base_units(ETH),
    )
    .fee(evm_fee(Some(21_000), Some(CAP_WEI), Some(TIP_WEI)))
    .nonce(NONCE)
    .build();
    let signed = harness.send(&original).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(120_000)));

    let cancel = harness.adapter.tx_cancel().expect("arbitrum can cancel");
    let quote = cancel.quote_cancel(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    assert_eq!(custom_fee(&quote).0, 144_000, "the estimate and a fifth again");
}

#[tokio::test]
async fn a_cancel_that_does_not_outbid_the_original_is_refused() {
    let sent = sent().await;
    let error = sent
        .quote_cancel(&evm_fee(None, Some(CAP_WEI), Some(TIP_WEI)))
        .await
        .expect_err("a cancel has to pay more");
    assert!(
        matches!(error, ChainError::InvalidInput { detail: ref text, .. } if text.contains("set at least"))
    );
}

#[tokio::test]
async fn a_cancel_of_a_send_this_adapter_is_not_following_is_refused() {
    let sent = sent().await;
    let stranger = TxId::new(ChainId::Ethereum, format!("0x{}", "ab".repeat(32)));
    let cancel = sent.harness.adapter.tx_cancel().expect("ethereum can cancel");
    let refused =
        cancel.build_cancel(&stranger, &FeeSelection::NORMAL).await.expect_err("not ours");
    assert!(refused.to_string().contains("not pending in this wallet"), "{refused}");
}

#[tokio::test]
async fn a_cancel_that_lands_replaces_the_original_and_is_recorded_as_a_paid_self_transfer() {
    let sent = sent_with(Setup::default().one_window()).await;
    let harness = &sent.harness;
    let cancel = sent.cancel(&FeeSelection::NORMAL).await.unwrap();
    let signed = sent.send(&cancel).await;
    harness.drain();

    harness.node.quiet(&sheet(5 * ETH - 21_000 * 20 * GWEI));
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(u128::from(NONCE) + 1)));
    harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.on(
        Method::GetTransactionReceipt,
        Answer::ok(&receipt_for(signed.txid.value(), 18_000_001)),
    );
    harness.sync().await.unwrap();

    let records = harness.records();
    let original = records.iter().find(|record| record.txid == sent.signed.txid);
    assert!(
        original.is_some_and(|record| record.outcome == TxOutcome::Replaced
            && record.amount == Amount::ZERO
            && record.fee == Some(Amount::ZERO)),
        "{records:?}"
    );
    let landed = records.iter().find(|record| record.txid == signed.txid);
    assert!(
        landed.is_some_and(|record| record.direction == TxDirection::SelfTransfer
            && record.outcome == TxOutcome::Success
            && record.amount == Amount::ZERO
            && record.fee == Some(Amount::from_base_units(21_000 * 20 * GWEI))),
        "{records:?}"
    );
    assert_eq!(harness.adapter.in_flight(), 0);
}

#[tokio::test]
async fn a_fee_bump_of_a_calldata_send_keeps_the_calldata() {
    const DEPOSIT: &str = "0xd0e30db0";
    let harness = Harness::signer(Setup::default(), NONCE).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(50_000)));
    let mut call = payment(PEER, NONCE);
    call.fee = evm_fee(Some(50_000), Some(CAP_WEI), Some(TIP_WEI));
    call.nonce = None;
    call.data = Some(String::from(DEPOSIT));
    let original = harness.adapter.build_tx(&call).await.unwrap();
    assert_eq!(detail(&original.preview.details, "Calldata"), DEPOSIT, "the call that was sent");
    let signed = harness.adapter.sign_tx(&original, &[key_material(TEST_KEY)]).unwrap();
    harness
        .node
        .on(Method::SendRawTransaction, Answer::ok(&format!("\"{}\"", signed.txid.value())));
    harness.adapter.broadcast(&signed).await.unwrap();

    let bump = harness.adapter.fee_bump().expect("ethereum can replace a transaction");
    let replacement = bump.build_bump(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    let details = &replacement.preview.details;
    assert_eq!(detail(details, "Nonce"), NONCE.to_string(), "the slot is reused");
    assert_eq!(
        detail(details, "Calldata"),
        DEPOSIT,
        "a speed-up must be the same call at a higher price, but the replacement the user is \
         asked to sign carries calldata {:?} to {}, which cancels the original call",
        detail(details, "Calldata"),
        detail(details, "Transaction to"),
    );
}

#[tokio::test]
async fn a_transaction_id_that_is_not_one_is_refused_before_anything_is_fetched() {
    let sent = sent().await;
    let bump = sent.harness.adapter.fee_bump().expect("ethereum can replace a transaction");
    let broken = TxId::new(ChainId::Ethereum, "not a transaction id");
    sent.harness.node.forget_calls();
    bump.quote_bump(&broken, &FeeSelection::NORMAL).await.unwrap_err();
    bump.build_bump(&broken, &FeeSelection::NORMAL).await.unwrap_err();
    assert!(sent.harness.node.calls().is_empty(), "nothing was fetched");
}

/// Geth's pool, which coreth shares, refuses a replacement unless both halves are strictly above
/// the original's, zero included.
#[tokio::test]
async fn bug_a_replacement_of_a_send_that_tips_nothing_pays_a_tip() {
    let harness = Harness::new(Setup::on(AVALANCHE));
    harness.watch(&[watched(7, ChainId::Avalanche, SIGNER)]).await.unwrap();
    harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    harness
        .node
        .always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "empty_blocks")));
    let original = pinned(PEER, AVALANCHE.native(), ETH, GWEI, 0, 21_000);
    let signed = harness.send(&original).await;

    let bump = harness.adapter.fee_bump().expect("avalanche can replace a transaction");
    let quote = bump.quote_bump(&signed.txid, &FeeSelection::NORMAL).await.unwrap();
    let (_, _, tip) = custom_fee(&quote);
    assert!(tip > 0, "a replacement whose tip is no higher than the original's zero is refused");
}

#[tokio::test]
async fn bug_a_pass_never_sends_out_again_what_the_user_canceled() {
    let sent = sent_with(Setup::default().one_window()).await;
    let harness = &sent.harness;
    let cancel = sent.cancel(&FeeSelection::NORMAL).await.unwrap();
    sent.send(&cancel).await;
    harness.node.forget_calls();

    harness.node.quiet(&sheet(5 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::GetTransactionByHash, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::refused("already known"));
    harness.sync().await.unwrap();
    let canceled = hex::encode(sent.signed.raw.as_bytes());
    let resent = harness.node.calls_to(Method::SendRawTransaction);
    assert!(
        resent.iter().all(|call| !call.params.contains(&canceled)),
        "the canceled payment went back out, where it can still be mined"
    );
}

#[tokio::test]
async fn a_cancel_is_never_refused_for_what_the_other_pending_sends_will_take() {
    let sent = sent().await;
    let mut second =
        pinned(PEER, AssetId::Native(ChainId::Ethereum), 3 * ETH, CAP_WEI, TIP_WEI, 21_000);
    second.nonce = Some(NONCE + 1);
    sent.harness.send(&second).await;

    sent.harness.node.always(Method::GetBalance, Answer::ok(&quantity(ETH)));
    let cancel = sent.cancel(&FeeSelection::NORMAL).await;
    assert!(cancel.is_ok(), "it only lowers what the pending sends take: {cancel:?}");
}

#[tokio::test]
async fn speeding_up_a_send_max_never_sends_coin_that_came_in_since() {
    let harness = Harness::signer(Setup::default(), NONCE).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    let mut everything = payment(PEER, NONCE);
    everything.amount = SendAmount::Max;
    let signed = harness.send(&everything).await;

    harness.node.always(Method::GetBalance, Answer::ok(&quantity(9 * ETH)));
    let sent = Sent { harness, signed };
    let replacement = sent.bump(&FeeSelection::NORMAL).await.unwrap();
    assert_eq!(replacement.preview.amount.base_units(), 5 * ETH - CAP_WEI * 21_000);
}

/// A node asks for the value and the raised cap together, and a send-max left nothing over.
#[tokio::test]
async fn bug_a_send_max_can_still_be_sped_up() {
    let harness = Harness::signer(Setup::default(), NONCE).await;
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    let mut everything = payment(PEER, NONCE);
    everything.amount = SendAmount::Max;
    let signed = harness.send(&everything).await;

    let sent = Sent { harness, signed };
    let paid = sent
        .bump(&FeeSelection::NORMAL)
        .await
        .map(|replacement| replacement.preview.amount.base_units());
    assert!(
        matches!(paid, Ok(paid) if paid == 5 * ETH - 33 * GWEI * 21_000),
        "a send-max that got stuck pays its higher fee out of the payment, but no price speeds it \
         up: {paid:?}"
    );
}
