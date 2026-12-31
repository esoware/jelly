use std::future::pending;
use std::mem::take;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, Deadline, KeyKind,
    ScriptKind, SendAmount, SignedTx, Token, TokenId, TxDetail, TxRequest, TxWarningKind,
    test_util::{FakeEventSink, MemoryCursorStore, assert_refused, key_material_of},
};
use jelly_net::PublicLink;
use jelly_ton::{Method, TonAdapter, TonError, TonNode};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::task::yield_now;
use tonlib_core::cell::{Cell, CellBuilder};
use tonlib_core::tlb_types::block::message::{CommonMsgInfo, Message};
use tonlib_core::tlb_types::block::msg_address::MsgAddress;
use tonlib_core::tlb_types::primitives::either::EitherRefLayout;
use tonlib_core::tlb_types::tep::jetton::JettonTransferMessage;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;
use tonlib_core::wallet::versioned::v3::WalletExtMsgBodyV3;
use tonlib_core::wallet::versioned::v4::WalletExtMsgBodyV4;
use tonlib_core::wallet::versioned::v5::WalletExtMsgBodyV5;

use super::common::{
    Node, RECIPIENT, SECRET, State, USDT_WALLET, ZERO_HASH, encoded, jetton_request, key, request,
    v5_message, watched, watched_as,
};

const MISMATCH: &str = "The TON payment does not match the approved preview or signing key.";
const USDT_ATTACHED_NANOGRAM: u128 = 5_000_000;

const fn bounce_flag(message: &Message) -> Option<bool> {
    if let CommonMsgInfo::Int(ref info) = message.info { Some(info.bounce) } else { None }
}

fn snake_bytes(mut cell: &Cell) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        bytes.extend_from_slice(cell.data());
        let Some(next) = cell.references().first() else {
            return bytes;
        };
        cell = next;
    }
}

#[tokio::test]
async fn quote_build_sign_and_broadcast_match_the_ordinary_transfer_vector() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let quote = adapter.quote_fee(&request()).await.unwrap();
    assert_eq!(quote.fee.base_units(), 481_012);
    let tx = adapter.build_tx(&request()).await.unwrap();
    assert_eq!(tx.preview.fee, quote.fee);
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("../vectors/signing.json")).unwrap();
    let vector = vectors
        .iter()
        .find(|vector| vector["name"] == "test_ton_sign_wallet_v5r1_transfer_ordinary")
        .unwrap();
    assert_eq!(vector["normalized_hash"], signed.txid.value());
    adapter.broadcast(&signed).await.unwrap();
    assert_eq!(node.state.lock().submissions.len(), 1);
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "Wait for the pending TON payment to finish before sending again.",
    );
}

#[tokio::test]
async fn a_payment_to_a_masterchain_account_signs_its_workchain() {
    // wallet-core once read workchain -1 as 255.
    let masterchain = "Ef8JfFPRpHBV_tZpCurvxMJW69nt2js3SuGEWojGnOpCVPRe";
    let node = Node::new();
    node.state.lock().used.push(TonAddress::from_base64_url(masterchain).unwrap());
    let adapter = node.adapter().await;
    let mut request = request();
    request.to = masterchain.to_owned();
    let tx = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (outgoing, _) = v5_message(signed.raw.as_bytes());
    let CommonMsgInfo::Int(info) = outgoing.info else { panic!("expected an internal message") };
    let mut destination = CellBuilder::new();
    let destination = info.dest.write(&mut destination).map(|()| destination.build().unwrap());
    let mut parser = destination.as_ref().unwrap().parser();
    assert_eq!(parser.load_u8(3).unwrap(), 0b100, "`addr_std$10` with no anycast");
    assert_eq!(parser.load_i8(8).unwrap(), -1);
    let bytes = URL_SAFE.decode(masterchain).unwrap();
    assert_eq!(parser.load_bytes(32).unwrap(), bytes[2..34]);
}

#[tokio::test]
async fn a_send_max_from_an_undeployed_wallet_deploys_it_and_sends_the_whole_balance() {
    let node = Node::new();
    node.state.lock().account_status = String::from("uninitialized");
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Max;
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.max_amount.unwrap().base_units(), 5_000_000_000 - quote.fee.base_units());
    let tx = adapter.build_tx(&request).await.unwrap();
    let warnings = &tx.preview.warnings;
    let deploys =
        warnings.iter().find(|warning| warning.message.contains("deploys your wallet")).unwrap();
    // `AccountActivation` is headed "New recipient account".
    assert_eq!(deploys.kind, TxWarningKind::Note);
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let message = Message::from_boc(signed.raw.as_bytes()).unwrap();
    assert!(message.init.is_some());
    let body = WalletExtMsgBodyV5::from_cell(&message.body.value).unwrap();
    assert_eq!(body.msg_seqno, 0);
    assert_eq!(body.msgs_modes, [130]);
    adapter.broadcast(&signed).await.unwrap();
    let state = node.state.lock();
    let (_, estimate) =
        state.calls.iter().find(|(method, _)| *method == Method::EstimateFee).unwrap();
    assert!(!estimate["init_code"].as_str().unwrap().is_empty());
    assert!(!estimate["init_data"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn a_comment_is_signed_and_shown() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let request = TxRequest { comment: Some(String::from("order 123")), ..request() };
    let tx = adapter.build_tx(&request).await.unwrap();
    assert_eq!(tx.preview.comment.as_deref(), Some("order 123"));
    assert!(tx.preview.details.contains(&TxDetail::new("Comment", "order 123")));
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (outgoing, _) = v5_message(signed.raw.as_bytes());
    let mut parser = outgoing.body.value.parser();
    assert_eq!(parser.load_u32(32).unwrap(), 0);
    assert_eq!(parser.load_bytes(9).unwrap(), b"order 123");
}

#[tokio::test]
async fn a_payment_ends_no_later_than_its_link() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let now_unix_secs = node.clock.now_secs().unwrap();
    let linked = |seconds: Option<i64>| TxRequest {
        expires_at_unix_secs: seconds.map(|seconds| now_unix_secs + seconds),
        ..request()
    };
    for (link_seconds, seconds) in [(None, 300), (Some(60), 60), (Some(1_000), 300)] {
        let tx = adapter.build_tx(&linked(link_seconds)).await.unwrap();
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let message = Message::from_boc(signed.raw.as_bytes()).unwrap();
        let body = WalletExtMsgBodyV5::from_cell(&message.body.value).unwrap();
        assert_eq!(i64::from(body.valid_until), now_unix_secs + seconds);
        adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    }
    for link_seconds in [0, -1] {
        let request = linked(Some(link_seconds));
        for refused in [
            adapter.quote_fee(&request).await.unwrap_err(),
            adapter.build_tx(&request).await.unwrap_err(),
        ] {
            assert_refused(
                &refused,
                "This payment link has expired. Ask the recipient for a new one.",
            );
        }
    }
}

#[tokio::test]
async fn long_utf8_comments_round_trip_through_snake_cells_up_to_the_limit() {
    let node = Node::new();
    let adapter = node.adapter().await;
    // Four-byte characters straddle most cell boundaries, and 256 of them fill the 1024-byte
    // limit.
    let comment = "\u{1f600}".repeat(256);
    let mut request = TxRequest { comment: Some(comment.clone()), ..request() };
    let tx = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (outgoing, _) = v5_message(signed.raw.as_bytes());
    let bytes = snake_bytes(&outgoing.body.value);
    assert_eq!(&bytes[..4], [0; 4]);
    assert_eq!(&bytes[4..], comment.as_bytes());
    adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    request.comment = Some(comment + "a");
    let message = "Use a comment of at most 1024 bytes.";
    assert_refused(&adapter.quote_fee(&request).await.unwrap_err(), message);
    assert_refused(&adapter.build_tx(&request).await.unwrap_err(), message);
}

#[tokio::test]
async fn inactive_recipients_require_explicit_non_bounceable_addresses() {
    let node = Node::new();
    node.state.lock().recipient_status = String::from("uninitialized");
    let adapter = node.adapter().await;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This recipient is not active. Ask for its non-bounceable address before sending.",
    );
    let mut request = request();
    request.to = TonAddress::from_base64_url(RECIPIENT).unwrap().to_base64_url_flags(true, false);
    adapter.build_tx(&request).await.unwrap();
}

#[tokio::test]
async fn a_raw_recipient_bounces_only_when_it_is_deployed() {
    let raw = TonAddress::from_base64_url(RECIPIENT).unwrap().to_hex();
    for (status, is_bounceable) in [("active", true), ("uninitialized", false), ("frozen", false)] {
        let node = Node::new();
        node.state.lock().recipient_status = String::from(status);
        let adapter = node.adapter().await;
        let mut request = request();
        request.to = raw.clone();
        let tx = adapter.build_tx(&request).await.unwrap();
        assert_eq!(
            tx.preview.to,
            TonAddress::from_hex_str(&raw).unwrap().to_base64_url_flags(!is_bounceable, false),
            "{status}"
        );
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let (outgoing, _) = v5_message(signed.raw.as_bytes());
        assert_eq!(bounce_flag(&outgoing), Some(is_bounceable), "{status}");
    }
}

#[tokio::test]
async fn a_friendly_address_keeps_its_own_flag_whatever_the_recipient_state() {
    let node = Node::new();
    node.state.lock().recipient_status = String::from("active");
    let adapter = node.adapter().await;
    let mut request = request();
    request.to = TonAddress::from_base64_url(RECIPIENT).unwrap().to_base64_url_flags(true, false);
    let tx = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    assert_eq!(bounce_flag(&v5_message(signed.raw.as_bytes()).0), Some(false));
}

#[tokio::test]
async fn bug_an_estimate_from_a_run_the_wallet_refused_is_no_fee() {
    // tonlib charges no gas and no forwarding for a message the wallet didn't accept, and still
    // names what its delivery would cost.
    for (gas, forward) in [(0, 0), (200_000, 0), (0, 100_000)] {
        let node = Node::new();
        node.state.lock().fees =
            json!({"in_fwd_fee":100_000,"storage_fee":10,"gas_fee":gas,"fwd_fee":forward});
        let adapter = node.adapter().await;
        for refused in [
            adapter.quote_fee(&request()).await.unwrap_err(),
            adapter.build_tx(&request()).await.unwrap_err(),
        ] {
            assert_refused(&refused, "The TON fee estimate is not reasonable. Try again later.");
        }
    }
}

#[tokio::test]
async fn stale_nodes_disabled_keys_and_excessive_fees_are_refused() {
    let node = Node::new();
    let adapter = node.adapter().await;
    // The computer's clock ahead, and behind.
    for lag_secs in [600, -600] {
        node.state.lock().lag_secs = lag_secs;
        assert_refused(
            &adapter.quote_fee(&request()).await.unwrap_err(),
            "The newest TON block your endpoints report does not match this computer's clock. \
             Check the clock, or try another endpoint.",
        );
    }
    node.state.lock().lag_secs = 0;
    node.state.lock().is_signature_allowed = false;
    assert_refused(
        &adapter.quote_fee(&request()).await.unwrap_err(),
        "This TON account does not match an enabled V5R1 wallet.",
    );
    node.state.lock().is_signature_allowed = true;
    node.state.lock().fees["gas_fee"] = json!(100_000_000);
    assert_refused(
        &adapter.quote_fee(&request()).await.unwrap_err(),
        "The TON fee estimate is not reasonable. Try again later.",
    );
}

#[tokio::test]
async fn insufficient_funds_wrong_keys_and_changed_previews_are_refused() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    request.amount = SendAmount::Exact { value: Amount::from_base_units(5_000_000_000) };
    let error = adapter.build_tx(&request).await.unwrap_err();
    assert!(matches!(error, ChainError::InsufficientFunds { .. }), "{error:?}");
    request.amount = SendAmount::Exact { value: Amount::from_base_units(10) };
    let mut tx = adapter.build_tx(&request).await.unwrap();
    let wrong = key_material_of(KeyKind::Ed25519Seed, vec![2; 32]);
    assert_refused(&adapter.sign_tx(&tx, from_ref(&wrong)).unwrap_err(), MISMATCH);
    tx.preview.to = String::from("changed");
    assert_refused(&adapter.sign_tx(&tx, &[key()]).unwrap_err(), MISMATCH);
    assert!(node.state.lock().submissions.is_empty());
}

#[tokio::test]
async fn older_wallet_versions_sign_in_their_own_layout_and_deploy_their_own_code() {
    for (script, is_deploy) in [
        (ScriptKind::TonV4r2, false),
        (ScriptKind::TonV4r2, true),
        (ScriptKind::TonV3r2, false),
        (ScriptKind::TonV3r2, true),
    ] {
        let watched = watched_as(SECRET, script);
        let node = Node::new();
        {
            let mut state = node.state.lock();
            state.version = script;
            state.seqno = 4;
            if is_deploy {
                state.account_status = String::from("uninitialized");
            }
        }
        let adapter = node.adapter_watching(watched.clone()).await;
        let tx = adapter.build_tx(&request()).await.unwrap();
        assert_eq!(tx.preview.from, [watched.address.value().to_owned()]);
        assert!(tx.preview.details.iter().any(|detail| detail.label == "Wallet contract"
            && detail.value == if script == ScriptKind::TonV4r2 { "V4R2" } else { "V3R2" }));
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let message = Message::from_boc(signed.raw.as_bytes()).unwrap();
        assert_eq!(message.init.is_some(), is_deploy, "{script}");
        let mut body = message.body.value.parser();
        body.load_bytes(64).unwrap();
        let unsigned = body.load_remaining().unwrap();
        let (seqno, modes) = if script == ScriptKind::TonV4r2 {
            let body = WalletExtMsgBodyV4::from_cell(&unsigned).unwrap();
            (body.msg_seqno, body.msgs_modes)
        } else {
            let body = WalletExtMsgBodyV3::from_cell(&unsigned).unwrap();
            (body.msg_seqno, body.msgs_modes)
        };
        assert_eq!((seqno, modes), (if is_deploy { 0 } else { 4 }, vec![3]), "{script}");
        adapter.broadcast(&signed).await.unwrap();
    }
}

#[tokio::test]
async fn a_v4r2_account_with_another_wallets_code_is_refused() {
    let watched = watched_as(SECRET, ScriptKind::TonV4r2);
    let node = Node::new();
    node.state.lock().version = ScriptKind::TonV3r2;
    let adapter = node.adapter_watching(watched).await;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This TON account does not match a V4R2 wallet.",
    );
}

fn deploy_usdt(node: &Node, balance: u128) -> TonAddress {
    let mut state = node.state.lock();
    let jetton = state.jetton(TokenId::UsdtJetton);
    jetton.status = String::from("active");
    jetton.balance = balance;
    jetton.position = json!({"lt":"7","hash":ZERO_HASH});
    jetton.wallet.clone()
}

#[tokio::test]
async fn a_jetton_transfer_follows_tep_74_and_attaches_what_mytonwallet_attaches() {
    let node = Node::new();
    let wallet = deploy_usdt(&node, 2_500_000);
    let adapter = node.adapter().await;
    let request = jetton_request(TokenId::UsdtJetton, 1_250_000);
    let quote = adapter.quote_fee(&request).await.unwrap();
    assert_eq!(quote.fee.base_units(), 481_012 + USDT_ATTACHED_NANOGRAM);
    let tx = adapter.build_tx(&request).await.unwrap();
    assert_eq!(tx.preview.asset, AssetId::Token(TokenId::UsdtJetton.into()));
    assert_eq!(tx.preview.amount.base_units(), 1_250_000);
    assert_eq!(tx.preview.to, RECIPIENT);
    assert_eq!(tx.preview.fee.base_units(), 481_012 + USDT_ATTACHED_NANOGRAM);
    let part = "0.005 GRAM, and what they do not spend comes back";
    let label = "Part of the fee for the token wallets";
    assert!(tx.preview.details.contains(&TxDetail::new(label, part)), "{:?}", tx.preview.details);
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (outgoing, mode) = v5_message(signed.raw.as_bytes());
    assert_eq!(mode, 3, "the wallet pays the forwarding fees on top of the attachment");
    let CommonMsgInfo::Int(ref info) = outgoing.info else {
        panic!("expected an internal message");
    };
    assert_eq!(TonAddress::from_msg_address(info.dest.clone()).unwrap(), wallet);
    assert!(info.bounce, "a refused transfer returns to the sender");
    assert_eq!(u128::try_from(&info.value.grams.amount).unwrap(), USDT_ATTACHED_NANOGRAM);
    let transfer = JettonTransferMessage::from_cell(&outgoing.body.value).unwrap();
    assert_eq!(u128::try_from(&transfer.amount).unwrap(), 1_250_000);
    assert_eq!(
        TonAddress::from_msg_address(transfer.destination).unwrap(),
        TonAddress::from_base64_url(RECIPIENT).unwrap()
    );
    assert_eq!(
        TonAddress::from_msg_address(transfer.response_destination).unwrap(),
        TonAddress::from_base64_url(&tx.preview.from[0]).unwrap(),
        "the excess comes back to the sender"
    );
    assert_eq!(transfer.custom_payload, None);
    assert_eq!(u128::try_from(&transfer.forward_ton_amount).unwrap(), 1);
    assert_eq!(*transfer.forward_payload.value, Cell::default());
    assert!(
        matches!(transfer.forward_payload.layout, EitherRefLayout::ToCell),
        "the empty forward payload is the one zero bit written inline"
    );
    assert!(outgoing.body.value.references().is_empty());
    adapter.broadcast(&signed).await.unwrap();

    let other = Node::new();
    deploy_usdt(&other, 2_500_000);
    let adapter = other.adapter().await;
    let again = adapter.build_tx(&request).await.unwrap();
    let again = adapter.sign_tx(&again, &[key()]).unwrap();
    let (again, _) = v5_message(again.raw.as_bytes());
    let again = JettonTransferMessage::from_cell(&again.body.value).unwrap();
    assert_ne!(again.query_id, transfer.query_id, "each transfer draws its own query id");
}

#[tokio::test]
async fn a_jetton_send_needs_the_tokens_and_the_gram_for_its_gas() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    let error = adapter.build_tx(&jetton_request(TokenId::UsdtJetton, 1_001)).await.unwrap_err();
    assert!(
        matches!(
            error,
            ChainError::InsufficientFunds {
                asset: AssetId::Token(Token::Listed(TokenId::UsdtJetton)),
                ..
            }
        ),
        "{error:?}"
    );
    node.state.lock().balance_nanogram = 5_400_000;
    node.clock.advance(Duration::from_secs(15));
    let error = adapter.build_tx(&jetton_request(TokenId::UsdtJetton, 1_000)).await.unwrap_err();
    let ChainError::InsufficientFunds { asset, needed, available } = error else {
        panic!("expected a shortfall of Gram, got {error:?}");
    };
    assert_eq!(asset, AssetId::Native(ChainId::Ton));
    assert_eq!(
        (needed.base_units(), available.base_units()),
        (481_012 + USDT_ATTACHED_NANOGRAM, 5_400_000)
    );
    node.state.lock().balance_nanogram = 5_000_000_000;
    let mut max = jetton_request(TokenId::UsdtJetton, 0);
    max.amount = SendAmount::Max;
    let quote = adapter.quote_fee(&max).await.unwrap();
    assert_eq!(quote.max_amount.map(Amount::base_units), Some(1_000));
}

#[tokio::test]
async fn an_undeployed_jetton_wallet_holds_nothing_to_send() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let error = adapter.build_tx(&jetton_request(TokenId::XautJetton, 1)).await.unwrap_err();
    let ChainError::InsufficientFunds { asset, available, .. } = error else {
        panic!("expected a shortfall, got {error:?}");
    };
    assert_eq!((asset, available), (AssetId::Token(TokenId::XautJetton.into()), Amount::ZERO));
}

#[tokio::test]
async fn a_jetton_wallet_that_names_another_owner_is_refused() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    node.state.lock().jetton(TokenId::UsdtJetton).owner = Some(TonAddress::new(0, [9; 32].into()));
    let adapter = node.adapter().await;
    let error = adapter.build_tx(&jetton_request(TokenId::UsdtJetton, 10)).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
}

fn forward_comment(raw: &[u8]) -> (u128, EitherRefLayout, Vec<u8>) {
    let (outgoing, _) = v5_message(raw);
    let transfer =
        JettonTransferMessage::from_cell(&outgoing.body.value).expect("a jetton transfer parses");
    let forwarded = u128::try_from(&transfer.forward_ton_amount).expect("the forward fits u128");
    (forwarded, transfer.forward_payload.layout, snake_bytes(&transfer.forward_payload.value))
}

#[tokio::test]
async fn a_jetton_comment_rides_in_the_forward_payload_the_recipient_is_notified_with() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    let mut request = jetton_request(TokenId::UsdtJetton, 10);
    request.comment = Some(String::from("deposit 42"));
    let tx = adapter.build_tx(&request).await.unwrap();
    assert!(
        tx.preview.details.iter().any(|row| row.label == "Comment" && row.value == "deposit 42")
    );
    assert!(!tx.preview.warnings.iter().any(|warning| warning.message.contains("No comment")));
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (forwarded, layout, bytes) = forward_comment(signed.raw.as_bytes());
    assert_eq!(forwarded, 1, "one nanogram notifies the recipient");
    assert!(matches!(layout, EitherRefLayout::ToCell), "a short comment fits inline");
    assert_eq!(&bytes[..4], [0; 4]);
    assert_eq!(&bytes[4..], b"deposit 42");
    adapter.broadcast(&signed).await.unwrap();

    let other = Node::new();
    deploy_usdt(&other, 1_000);
    let adapter = other.adapter().await;
    let comment = "\u{1f600}".repeat(256);
    request.comment = Some(comment.clone());
    let tx = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (_, layout, bytes) = forward_comment(signed.raw.as_bytes());
    assert!(matches!(layout, EitherRefLayout::ToRef), "a long comment travels by reference");
    assert_eq!(&bytes[4..], comment.as_bytes());
}

#[tokio::test]
async fn a_jetton_transfer_without_a_comment_warns_and_only_ton_tokens_are_sent() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&jetton_request(TokenId::UsdtJetton, 10)).await.unwrap();
    assert!(tx.preview.warnings.iter().any(|warning| warning.message.contains("No comment")));
    assert_refused(
        &adapter.build_tx(&jetton_request(TokenId::UsdtTrc20, 10)).await.unwrap_err(),
        "Choose an asset on TON.",
    );
}

#[tokio::test]
async fn bug_a_send_to_the_zero_address_never_signs_a_message_without_a_recipient() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let mut request = request();
    // The account TON users burn to, which MyTonWallet names `BURN_ADDRESS`.
    request.to = String::from("UQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAJKZ");
    let tx = adapter.build_tx(&request).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    let (outgoing, _) = v5_message(signed.raw.as_bytes());
    let CommonMsgInfo::Int(info) = outgoing.info else { panic!("expected an internal message") };
    assert_eq!(
        info.dest,
        MsgAddress::Int(TonAddress::NULL.to_msg_address_int()),
        "the signed message doesn't pay {}, which the preview names",
        tx.preview.to
    );
}

#[tokio::test]
async fn bug_a_token_send_to_a_jetton_contract_is_refused() {
    let node = Node::new();
    let own_wallet = deploy_usdt(&node, 1_000);
    // toncenter's answers for the same mainnet USDT wallet.
    let account: Value =
        serde_json::from_str(include_str!("../fixtures/usdt_wallet_account.json")).unwrap();
    let data: Value =
        serde_json::from_str(include_str!("../fixtures/usdt_wallet_data.json")).unwrap();
    let someones_wallet = TonAddress::from_base64_url(USDT_WALLET).unwrap();
    {
        let mut state = node.state.lock();
        state.jetton(TokenId::UsdtJetton).code =
            data["stack"][3][1]["bytes"].as_str().unwrap().to_owned();
        let code = account["code"].as_str().unwrap().to_owned();
        state.contracts.push((someones_wallet.clone(), code));
    }
    let adapter = node.adapter().await;
    let master = |token: TokenId| TonAddress::from_base64_url(token.contract()).unwrap();
    for (contract, name) in [
        (master(TokenId::UsdtJetton), "the token's own master"),
        (master(TokenId::XautJetton), "another token's master"),
        (own_wallet, "the sender's jetton wallet"),
        (someones_wallet, "someone else's jetton wallet"),
    ] {
        let mut request = jetton_request(TokenId::UsdtJetton, 10);
        for is_non_bounceable in [false, true] {
            request.to = contract.to_base64_url_flags(is_non_bounceable, false);
            for refused in [
                adapter.quote_fee(&request).await.map(|_| ()),
                adapter.build_tx(&request).await.map(|_| ()),
            ] {
                assert_refused(
                    &refused.expect_err(name),
                    "This is the address of a token contract, and tokens sent to it are lost. \
                     Enter the recipient's wallet address.",
                );
            }
        }
    }
    // Any other contract can hold tokens.
    node.state.lock().contracts.push((
        TonAddress::from_base64_url(RECIPIENT).unwrap(),
        encoded(CellBuilder::new().store_byte(99).unwrap()),
    ));
    adapter.build_tx(&jetton_request(TokenId::UsdtJetton, 10)).await.unwrap();
}

#[tokio::test]
async fn bug_a_jetton_transfer_to_the_masterchain_is_refused_before_it_costs_gas() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    let mut request = jetton_request(TokenId::UsdtJetton, 10);
    request.to = TonAddress::new(-1, [5; 32].into()).to_base64_url_flags(true, false);
    // USDT's `check_same_workchain` and TEP-74's `force_chain` throw, and the transfer bounces.
    assert_refused(
        &adapter.build_tx(&request).await.unwrap_err(),
        "A masterchain address cannot receive tokens. Choose another recipient.",
    );
}

#[tokio::test]
async fn an_ordinary_payment_only_asks_about_a_missing_comment() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    for plain in [request(), jetton_request(TokenId::UsdtJetton, 10)] {
        let commented = TxRequest { comment: Some(String::from("42")), ..plain.clone() };
        for (request, expected) in [(plain, &[TxWarningKind::MissingMemo][..]), (commented, &[])] {
            let tx = adapter.build_tx(&request).await.unwrap();
            let kinds: Vec<TxWarningKind> =
                tx.preview.warnings.iter().map(|warning| warning.kind).collect();
            assert_eq!(kinds, expected, "{:?}", tx.preview.warnings);
            adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
        }
    }
}

/// What the node was asked since the last time.
fn asked(node: &Node) -> Vec<Method> {
    take(&mut node.state.lock().calls).into_iter().map(|(method, _)| method).collect()
}

/// With no history for a pass to read.
fn deploy_new_usdt(node: &Node, balance: u128) {
    deploy_usdt(node, balance);
    node.state.lock().jetton(TokenId::UsdtJetton).position = json!({"lt":"0","hash":ZERO_HASH});
}

#[tokio::test]
async fn a_quote_reads_what_the_last_pass_did_not_and_its_edits_and_review_read_nothing() {
    let node = Node::new();
    deploy_new_usdt(&node, 2_500_000);
    let adapter = node.adapter().await;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    let gram = TxRequest {
        to: TonAddress::from_base64_url(RECIPIENT).unwrap().to_base64_url_flags(true, false),
        ..request()
    };
    let usdt = jetton_request(TokenId::UsdtJetton, 10);
    for (request, calls) in [
        (usdt, &[Method::GetAddressInformation, Method::EstimateFee][..]),
        (gram, &[Method::EstimateFee]),
    ] {
        asked(&node);
        let quote = adapter.quote_fee(&request).await.unwrap();
        assert_eq!(asked(&node), calls);
        let value = Amount::from_base_units(1_250_000);
        let edited = TxRequest { amount: SendAmount::Exact { value }, ..request };
        assert_eq!(adapter.quote_fee(&edited).await.unwrap().fee, quote.fee);
        let tx = adapter.build_tx(&edited).await.unwrap();
        assert_eq!((tx.preview.amount, tx.preview.fee), (value, quote.fee));
        assert!(asked(&node).is_empty());
        adapter.pending_tracker().unwrap().discard(&tx).await.unwrap();
    }
}

#[tokio::test]
async fn what_the_source_holds_is_kept_for_15_seconds_and_the_rest_for_a_minute() {
    let node = Node::new();
    deploy_usdt(&node, 2_500_000);
    let adapter = node.adapter().await;
    let mut max = jetton_request(TokenId::UsdtJetton, 0);
    max.amount = SendAmount::Max;
    let account = Method::GetAddressInformation;
    let max_units =
        async || adapter.quote_fee(&max).await.unwrap().max_amount.map(Amount::base_units);
    assert_eq!(max_units().await, Some(2_500_000));
    assert_eq!(asked(&node), [account, account, Method::RunGet, account, Method::EstimateFee]);

    node.clock.advance(Duration::from_millis(14_999));
    assert_eq!(max_units().await, Some(2_500_000));
    assert!(asked(&node).is_empty());
    node.clock.advance(Duration::from_millis(1));
    assert_eq!(max_units().await, Some(2_500_000));
    assert_eq!(asked(&node), [account, account], "the jetton wallet has no new transaction");

    {
        let mut state = node.state.lock();
        let jetton = state.jetton(TokenId::UsdtJetton);
        jetton.balance = 1_000;
        jetton.position = json!({"lt":"8","hash":ZERO_HASH});
    }
    node.clock.advance(Duration::from_secs(15));
    assert_eq!(max_units().await, Some(1_000));
    assert_eq!(asked(&node), [account, account, Method::RunGet]);

    node.clock.advance(Duration::from_secs(30));
    assert_eq!(max_units().await, Some(1_000));
    assert_eq!(asked(&node), [account, account, account, Method::EstimateFee]);
}

#[tokio::test]
async fn what_a_pass_read_is_as_old_as_the_block_it_read_it_at() {
    let node = Node::new();
    deploy_new_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    node.state.lock().call_secs = 5;
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    node.state.lock().call_secs = 0;
    asked(&node);
    adapter.quote_fee(&jetton_request(TokenId::UsdtJetton, 10)).await.unwrap();
    let account = Method::GetAddressInformation;
    assert_eq!(asked(&node), [account, account, account, Method::EstimateFee]);
}

#[tokio::test]
async fn the_payment_after_one_that_landed_takes_the_next_sequence_number() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let seqno_of = |signed: &SignedTx| {
        let message = Message::from_boc(signed.raw.as_bytes()).unwrap();
        WalletExtMsgBodyV5::from_cell(&message.body.value).unwrap().msg_seqno
    };
    adapter.quote_fee(&request()).await.unwrap();
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    assert_eq!(seqno_of(&signed), 1);
    adapter.broadcast(&signed).await.unwrap();
    let row: Value = serde_json::from_str(include_str!("../fixtures/settlement.json")).unwrap();
    {
        let mut state = node.state.lock();
        state.position = row["transaction_id"].clone();
        state.seqno = 2;
        state.pages.push_back(json!([row]));
    }
    adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
    let next = adapter.build_tx(&request()).await.unwrap();
    assert_eq!(seqno_of(&adapter.sign_tx(&next, &[key()]).unwrap()), 2);
}

#[tokio::test]
async fn a_broadcast_forgets_what_its_source_held() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    node.state.lock().is_unreachable = true;
    adapter.broadcast(&signed).await.unwrap_err();
    asked(&node);
    adapter.quote_fee(&request()).await.unwrap();
    assert_eq!(asked(&node), [Method::GetAddressInformation]);
}

#[tokio::test]
async fn the_pass_that_ends_a_payment_keeps_nothing_of_its_source() {
    let node = Node::new();
    deploy_new_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    let send = jetton_request(TokenId::UsdtJetton, 10);
    let tx = adapter.build_tx(&send).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    node.clock.advance(Duration::from_secs(301));
    let account = Method::GetAddressInformation;
    for calls in [&[account, account, Method::RunGet, account, Method::EstimateFee][..], &[]] {
        adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        asked(&node);
        adapter.quote_fee(&send).await.unwrap();
        assert_eq!(asked(&node), calls);
    }
}

#[tokio::test]
async fn no_refusal_rests_on_what_was_read_before() {
    type Change = fn(&mut State);
    let cases: [(TxRequest, Change, Change); 3] = [
        (
            request(),
            |state| state.recipient_status = String::from("uninitialized"),
            |state| state.recipient_status = String::from("active"),
        ),
        (
            request(),
            |state| state.balance_nanogram = 5,
            |state| state.balance_nanogram = 5_000_000_000,
        ),
        (
            jetton_request(TokenId::UsdtJetton, 10),
            |state| state.jetton(TokenId::UsdtJetton).balance = 1,
            |state| state.jetton(TokenId::UsdtJetton).balance = 1_000,
        ),
    ];
    for (request, refuse, allow) in cases {
        let node = Node::new();
        deploy_usdt(&node, 1_000);
        refuse(&mut node.state.lock());
        let adapter = node.adapter().await;
        for _ in 0..2 {
            adapter.quote_fee(&request).await.unwrap_err();
        }
        allow(&mut node.state.lock());
        adapter.quote_fee(&request).await.unwrap();
        adapter.build_tx(&request).await.unwrap();
    }
}

/// Lets another task go first at every read, and answers none while it hangs.
#[derive(Debug)]
struct SlowNode {
    node: Arc<Node>,
    is_hanging: AtomicBool,
    was_asked: Notify,
}

#[async_trait]
impl TonNode for SlowNode {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError> {
        if self.is_hanging.load(Ordering::SeqCst) {
            self.was_asked.notify_one();
            pending::<()>().await;
        }
        yield_now().await;
        self.node.call(method, params).await
    }

    async fn broadcast(&self, boc: &str) -> Result<(), TonError> {
        self.node.broadcast(boc).await
    }

    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError> {
        self.node.metadata(link).await
    }
}

async fn adapter_over_a_slow(node: &Arc<Node>, is_hanging: bool) -> (Arc<SlowNode>, TonAdapter) {
    let slow = Arc::new(SlowNode {
        node: Arc::clone(node),
        is_hanging: AtomicBool::new(is_hanging),
        was_asked: Notify::new(),
    });
    let cursors = Arc::new(MemoryCursorStore::new());
    let clock = Arc::clone(&node.clock);
    let adapter = TonAdapter::new(Arc::<SlowNode>::clone(&slow), cursors, clock, Vec::new());
    adapter.set_watch_set(&[watched()]).await.expect("the watched wallet is admitted");
    (slow, adapter)
}

#[tokio::test]
async fn overlapping_quotes_share_what_they_read() {
    let node = Node::new();
    let (_, adapter) = adapter_over_a_slow(&node, false).await;
    let value = Amount::from_base_units(20);
    let edited = TxRequest { amount: SendAmount::Exact { value }, ..request() };
    let request = request();
    let (first, second) = tokio::join!(adapter.quote_fee(&request), adapter.quote_fee(&edited));
    assert_eq!(first.unwrap().fee, second.unwrap().fee);
    let account = Method::GetAddressInformation;
    assert_eq!(asked(&node), [account, account, Method::EstimateFee]);
}

#[tokio::test]
async fn a_build_finishes_while_a_quote_hangs_on_a_read() {
    let node = Node::new();
    let (slow, adapter) = adapter_over_a_slow(&node, true).await;
    let request = request();
    let building = async {
        slow.was_asked.notified().await;
        slow.is_hanging.store(false, Ordering::SeqCst);
        adapter.build_tx(&request).await.unwrap();
    };
    tokio::select! {
        quoted = adapter.quote_fee(&request) => panic!("the node answers no quote: {quoted:?}"),
        () = building => {}
    }
}
