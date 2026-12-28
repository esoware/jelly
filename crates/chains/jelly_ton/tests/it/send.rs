use std::slice::from_ref;

use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, KeyKind, ScriptKind,
    SendAmount, Token, TokenId, TxDetail, TxRequest, TxWarning, TxWarningKind,
    test_util::{assert_refused, key_material_of},
};
use jelly_ton::{Method, TonAdapter};
use serde_json::{Value, json};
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
    Node, RECIPIENT, SECRET, TELEGRAM_CODE, USDT_WALLET, ZERO_HASH, encoded, jetton_request, key,
    request, v5_message, watched_as,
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
async fn a_comment_from_the_request_or_the_field_is_signed_and_shown_but_not_both() {
    let node = Node::new();
    let adapter = node.adapter().await;
    for (to, comment) in [
        (format!("ton://transfer/{RECIPIENT}?text=order%20123"), None),
        (RECIPIENT.to_owned(), Some(String::from("order 123"))),
    ] {
        let mut request = request();
        request.to = to;
        request.comment = comment;
        let tx = adapter.build_tx(&request).await.unwrap();
        assert_eq!(tx.preview.comment.as_deref(), Some("order 123"));
        assert!(
            tx.preview
                .details
                .iter()
                .any(|detail| detail.label == "Comment" && detail.value == "order 123")
        );
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let (outgoing, _) = v5_message(signed.raw.as_bytes());
        let mut parser = outgoing.body.value.parser();
        assert_eq!(parser.load_u32(32).unwrap(), 0);
        assert_eq!(parser.load_bytes(9).unwrap(), b"order 123");
        let tracker = adapter.pending_tracker().expect("it tracks its sends");
        tracker.discard(&tx).await.expect("nothing was sent");
    }
    let mut request = request();
    request.to = format!("ton://transfer/{RECIPIENT}?text=order%20123");
    request.comment = Some(String::from("order 123"));
    for error in [
        adapter.quote_fee(&request).await.unwrap_err(),
        adapter.build_tx(&request).await.unwrap_err(),
    ] {
        assert_refused(
            &error,
            "The payment request already includes a comment. Clear this field to use it.",
        );
    }
}

#[tokio::test]
async fn a_payment_ends_no_later_than_its_link() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let now_unix_secs = node.clock.now_secs().unwrap();
    let link = |seconds: i64| format!("ton://transfer/{RECIPIENT}?exp={}", now_unix_secs + seconds);
    let field = |seconds: i64| Some(now_unix_secs + seconds);
    for (to, expires_at_unix_secs, seconds) in [
        (RECIPIENT.to_owned(), None, 300),
        (link(60), None, 60),
        (link(1_000), None, 300),
        (RECIPIENT.to_owned(), field(60), 60),
        (link(90), field(120), 90),
    ] {
        let request = TxRequest { to, expires_at_unix_secs, ..request() };
        let tx = adapter.build_tx(&request).await.unwrap();
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let message = Message::from_boc(signed.raw.as_bytes()).unwrap();
        let body = WalletExtMsgBodyV5::from_cell(&message.body.value).unwrap();
        assert_eq!(i64::from(body.valid_until), now_unix_secs + seconds);
        let tracker = adapter.pending_tracker().expect("it tracks its sends");
        tracker.discard(&tx).await.expect("nothing was sent");
    }
    for (to, expires_at_unix_secs) in [(link(0), None), (RECIPIENT.to_owned(), field(-1))] {
        let request = TxRequest { to, expires_at_unix_secs, ..request() };
        assert_refused(
            &adapter.build_tx(&request).await.unwrap_err(),
            "This payment link has expired. Ask the recipient for a new one.",
        );
    }
}

#[tokio::test]
async fn a_request_with_an_empty_text_has_no_comment_of_its_own() {
    let adapter = Node::new().adapter().await;
    let mut request = request();
    request.to = format!("ton://transfer/{RECIPIENT}?text=");
    for comment in [None, Some("order 123")] {
        request.comment = comment.map(str::to_owned);
        let tx = adapter.build_tx(&request).await.unwrap();
        let shown = tx.preview.details.iter().find(|detail| detail.label == "Comment");
        assert_eq!(shown.map(|detail| detail.value.as_str()), comment);
        let tracker = adapter.pending_tracker().expect("it tracks its sends");
        tracker.discard(&tx).await.expect("nothing was sent");
    }
}

#[tokio::test]
async fn long_utf8_comments_round_trip_through_snake_cells_up_to_the_limit() {
    let node = Node::new();
    let adapter = node.adapter().await;
    // Four-byte characters straddle most cell boundaries, and 256 of them fill the 1024-byte
    // limit.
    let comment = "\u{1f600}".repeat(256);
    for (to, explicit_comment) in [
        (format!("ton://transfer/{RECIPIENT}?text={comment}"), None),
        (RECIPIENT.to_owned(), Some(comment.clone())),
    ] {
        let mut request = request();
        request.to = to;
        request.comment = explicit_comment;
        let tx = adapter.build_tx(&request).await.unwrap();
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let (outgoing, _) = v5_message(signed.raw.as_bytes());
        let bytes = snake_bytes(&outgoing.body.value);
        assert_eq!(&bytes[..4], [0; 4]);
        assert_eq!(&bytes[4..], comment.as_bytes());
        let tracker = adapter.pending_tracker().expect("it tracks its sends");
        tracker.discard(&tx).await.expect("nothing was sent");
        let message = if let Some(comment) = request.comment.as_mut() {
            comment.push('a');
            "Use a comment of at most 1024 bytes."
        } else {
            request.to.push('a');
            "Enter a valid TON mainnet address or payment request."
        };
        assert_refused(&adapter.quote_fee(&request).await.unwrap_err(), message);
        assert_refused(&adapter.build_tx(&request).await.unwrap_err(), message);
    }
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
        (ScriptKind::TonV3r1, false),
        (ScriptKind::TonV3r1, true),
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
        let name = script.as_str().trim_start_matches("ton_").to_uppercase();
        let contract = tx.preview.details.iter().find(|detail| detail.label == "Wallet contract");
        assert_eq!(contract.unwrap().value, name);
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
async fn a_telegram_wallet_sends_in_its_own_layout_and_its_first_send_deploys_it() {
    for is_deploy in [false, true] {
        let watched = watched_as(SECRET, ScriptKind::TonTelegram);
        let node = Node::new();
        {
            let mut state = node.state.lock();
            state.version = ScriptKind::TonTelegram;
            state.seqno = 4;
            if is_deploy {
                state.account_status = String::from("uninitialized");
            }
        }
        let adapter = node.adapter_watching(watched.clone()).await;
        let tx = adapter.build_tx(&request()).await.unwrap();
        assert_eq!(tx.preview.from, [watched.address.value().to_owned()]);
        let contract = tx.preview.details.iter().find(|detail| detail.label == "Wallet contract");
        assert_eq!(contract.unwrap().value, "Telegram");
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        let message = Message::from_boc(signed.raw.as_bytes()).unwrap();
        assert_eq!(message.init.is_some(), is_deploy);
        if let Some(init) = message.init {
            let owner = TonAddress::from_base64_url(watched.address.value()).unwrap();
            assert_eq!(init.value.cell_hash().unwrap(), owner.hash_part, "it deploys the address");
        }

        let mut body = message.body.value.parser();
        body.load_bytes(64).unwrap();
        // `SendOneMessageRequestE`, the wallet's id, the expiry, and the sequence number.
        assert_eq!(body.load_u32(32).unwrap(), 0x6389_6e75);
        assert_eq!(body.load_u32(32).unwrap(), 0x7fff_7f11);
        let now_unix_secs = u32::try_from(node.clock.now_secs().unwrap()).unwrap();
        assert_eq!(body.load_u32(32).unwrap(), now_unix_secs + 300);
        assert_eq!(body.load_u32(32).unwrap(), if is_deploy { 0 } else { 4 });
        // An external request without mode 2 is refused after it used up its number.
        assert_eq!(body.load_u8(8).unwrap(), 3);
        body.next_reference().unwrap();
        body.ensure_empty().unwrap();
        adapter.broadcast(&signed).await.unwrap();

        let state = node.state.lock();
        let (_, estimate) =
            state.calls.iter().find(|(method, _)| *method == Method::EstimateFee).unwrap();
        assert_eq!(estimate["init_code"], if is_deploy { TELEGRAM_CODE } else { "" });
    }
}

#[tokio::test]
async fn a_telegram_wallet_whose_key_was_changed_is_refused_in_words_that_say_so() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.version = ScriptKind::TonTelegram;
        state.telegram_key = Some([9; 32]);
    }
    let adapter = node.adapter_watching(watched_as(SECRET, ScriptKind::TonTelegram)).await;
    assert_refused(
        &adapter.build_tx(&request()).await.unwrap_err(),
        "This Telegram wallet has a new signing key, so Jelly cannot send from it with the key it \
         holds. Send from Telegram instead.",
    );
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
async fn a_jetton_transfer_follows_tep_74_and_attaches_the_gas_of_the_token_wallets() {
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
    let part = "0.005 GRAM, of which about 0.0018 GRAM is spent and the rest comes back";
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
    request.to = format!("ton://transfer/{RECIPIENT}?text=deposit%2042");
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
    request.to = RECIPIENT.to_owned();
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

/// Lets go of the build, since an account takes one payment at a time.
async fn warnings_of(adapter: &TonAdapter, request: &TxRequest) -> Vec<TxWarning> {
    let tx = adapter.build_tx(request).await.expect("the payment builds");
    let tracker = adapter.pending_tracker().expect("it tracks its sends");
    tracker.discard(&tx).await.expect("nothing was sent");
    tx.preview.warnings
}

#[tokio::test]
async fn an_ordinary_payment_only_asks_about_a_missing_comment() {
    let node = Node::new();
    deploy_usdt(&node, 1_000);
    let adapter = node.adapter().await;
    for request in [request(), jetton_request(TokenId::UsdtJetton, 10)] {
        let plain = warnings_of(&adapter, &request).await;
        let kinds: Vec<TxWarningKind> = plain.iter().map(|warning| warning.kind).collect();
        assert_eq!(kinds, [TxWarningKind::MissingMemo], "{plain:?}");
        let commented = TxRequest { comment: Some(String::from("42")), ..request };
        assert_eq!(warnings_of(&adapter, &commented).await, []);
    }
}
