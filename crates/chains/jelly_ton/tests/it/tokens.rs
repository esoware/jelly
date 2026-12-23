use std::collections::BTreeSet;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CustomToken, ScriptKind,
    TokenFacts, TokenId, TokenReader as _, TxDirection, TxRecord, WalletEvent,
    test_util::{FakeEventSink, assert_refused, records},
};
use jelly_net::PublicLink;
use jelly_ton::ENTRY;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tonlib_core::TonHash;
use tonlib_core::cell::dict::predefined_writers::val_writer_ref_cell;
use tonlib_core::cell::{ArcCell, Cell, CellBuilder, TonCellError};
use tonlib_core::tlb_types::block::coins::{CurrencyCollection, Grams};
use tonlib_core::tlb_types::block::message::{CommonMsgInfo, ExtInMsgInfo, IntMsgInfo, Message};
use tonlib_core::tlb_types::block::msg_address::{MsgAddrNone, MsgAddress, MsgAddressExt};
use tonlib_core::tlb_types::primitives::either::{EitherRef, EitherRefLayout};
use tonlib_core::tlb_types::tep::jetton::JettonTransferMessage;
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;

use super::common::{
    ADDED_SEED, FakeJetton, Node, RECIPIENT, USDT_SECRET, USDT_WALLET, encoded, jetton_request,
    key, replay_usdt, request, watched, watched_as,
};

const NOT: &str = "EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT";

/// Mainnet content cells. Notcoin keeps its scale on chain and links to its labels, and Hydra
/// keeps everything on chain.
const NOT_CONTENT: &str = "te6cckEBBgEAiQABAwDAAQIBIAIDAUO/+HLr21FNnJfCg7fwrlF5Ap4rYRnDlGJxnk9G7Y90E+ZABAFDv/dAfpePAaQHEUEbGst3Opa92T+oO7XKhDUBPIxLOskfQAUAXgBodHRwczovL2Nkbi5qb2luY29tbXVuaXR5Lnh5ei9jbGlja2VyL25vdC5qc29uAAQAOYPYoig=";
const HYDRA_CONTENT: &str = "te6cckECEgEAAyUAAQMAwAECASACAwFDv/CC62Y7V6ABkvSmrEZyiN8t/t252hvuKPZSHIvr0h8ewAQCASAFBgCaAGh0dHBzOi8vcmF3LmdpdGh1YnVzZXJjb250ZW50LmNvbS9TaGFkb3dUaS90b2tlbl9zb255YS9tYWluL0xPR09fMjU2XzI1Ni5wbmcCASAHCAIBIAsMAUG/RUam/+G3nP3Ya609uHQxPc3i+wXmp0qn81UtlhfHnRMJAUG/btT5QqeEjOLLBmt3oRKMah/4xD9Dii3OJGErqf+riwMKAAwASHlkcmEADABIWURSQQFBv1II3vRvWh1Pnc5mqzCfSoUTBfFm+R73nZI+9Y40+aIJDQFBv10B+l48BpAcRQRsay3c6lr3ZP6g7tcqENQE8jEs6yR9EQH+AE9ubHkgMC42NiUgb2YgdGhlIHRva2VucyBmcm9tIHRoZSB0b3RhbCB2b2x1bWUgYXJlIHByb3ZpZGVkIGZvciBzYWxlLCB3aGlsZSB0aGUgcmVzdCBvZiB0aGUgdG9rZW5zIHdpbGwgYmUgaW50ZW5kZWQgZm9yIGZhcm1pbg4B/GcuIFRoZSB1bmlxdWVuZXNzIG9mIG91ciBmYXJtaW5nIGxpZXMgaW4gaXRzIGxvbmctdGVybSBwZXJzcGVjdGl2ZSAtIGRlc2lnbmVkIGZvciBkZWNhZGVzLiBUaGlzIG1lYW5zIHRoYXQgZWFjaCBwYXJ0aWNpcGFudCBpbg8B/HZlc3RpbmcgaW4gYWdyaWN1bHR1cmUgcGxheXMgYSBrZXkgcm9sZSBpbiBzaGFwaW5nIHRoZSBzdXN0YWluYWJpbGl0eSBhbmQgZ3Jvd3RoIG9mIHRoZSB0b2tlbi4gT25seSAxMDAsMDAwIGh5ZHJhIGNvaW5zIGNhbiBiZRAA3CBtaW5lZCBhbm51YWxseS4gVGVsZWdyYW06IGh0dHBzOi8vdC5tZS9Ub25fSFlEUkFjb2luIGh0dHBzOi8vdC5tZS9Ub25fSFlEUkFfQ29tbXVuaXR5IGh0dHA6Ly90Lm1lL1RPTkh5ZHJhQm90AAQANpMEFbk=";

const UNREAD: &str = "Jelly could not read this token's details. Try again later.";

fn off_chain_content(uri: &str) -> String {
    let mut builder = CellBuilder::new();
    builder
        .store_byte(1)
        .and_then(|builder| builder.store_slice(uri.as_bytes()))
        .expect("a short link fits one cell");
    encoded(&mut builder)
}

async fn facts_of(
    content: Option<&str>,
    document: Option<&str>,
) -> (Result<Option<TokenFacts>, ChainError>, Vec<PublicLink>) {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.content = content.map(str::to_owned);
        state.document = document.map(str::to_owned);
        state.jettons.push(FakeJetton::new(custom().into(), ADDED_SEED));
    }
    let facts = node.adapter().await.token_facts(NOT).await;
    let links = node.state.lock().links.clone();
    (facts, links)
}

#[tokio::test]
async fn a_jetton_that_keeps_everything_on_chain_is_read_without_a_visit_to_its_issuer() {
    let (facts, links) = facts_of(Some(HYDRA_CONTENT), None).await;
    assert_eq!(facts.unwrap(), Some(TokenFacts::new(6, Some("Hydra"), Some("HYDRA"))));
    assert!(links.is_empty(), "{links:?}");
}

#[tokio::test]
async fn labels_come_from_the_linked_document_and_the_chains_own_scale_wins() {
    let document = r#"{"name":"Notcoin","symbol":"NOT","decimals":"2"}"#;
    let (facts, links) = facts_of(Some(NOT_CONTENT), Some(document)).await;
    assert_eq!(facts.unwrap(), Some(TokenFacts::new(9, Some("Notcoin"), Some("NOT"))));
    let link = PublicLink::parse("https://cdn.joincommunity.xyz/clicker/not.json").unwrap();
    assert_eq!(links, [link]);

    let (facts, _) = facts_of(Some(NOT_CONTENT), None).await;
    assert_eq!(facts.unwrap(), Some(TokenFacts::new(9, None, None)), "labels are optional");
}

#[tokio::test]
async fn a_scale_kept_off_chain_is_read_or_refused_but_never_guessed() {
    let linked = off_chain_content("https://issuer.example/jetton.json");
    for (document, decimals) in [
        (r#"{"symbol":"A","decimals":"6"}"#, 6),
        (r#"{"symbol":"A","decimals":18}"#, 18),
        (r#"{"symbol":"A"}"#, 9),
    ] {
        let (facts, _) = facts_of(Some(&linked), Some(document)).await;
        let expected = TokenFacts::new(decimals, None, Some("A"));
        assert_eq!(facts.unwrap(), Some(expected), "{document}");
    }
    for document in [
        None,
        Some("<html>"),
        Some("[]"),
        Some("null"),
        Some(r#"{"error":"rate limited"}"#),
        Some(r#"{"name":"Error","message":"rate limited"}"#),
        Some(r#"{"decimals":"many"}"#),
    ] {
        let (facts, _) = facts_of(Some(&linked), document).await;
        assert_refused(&facts.unwrap_err(), UNREAD);
    }
    let private = off_chain_content("https://192.168.0.1/jetton.json");
    let (facts, links) = facts_of(Some(&private), Some(r#"{"decimals":"6"}"#)).await;
    assert_refused(&facts.unwrap_err(), UNREAD);
    assert!(links.is_empty(), "nothing on the user's own network is asked");
}

/// Puts `value` straight in the dictionary, where the standard wants a reference to it.
fn content_with_inline(name: &str, value: &[u8]) -> String {
    let key: [u8; 32] = Sha256::digest(name).into();
    let mut builder = CellBuilder::new();
    let write = |builder: &mut CellBuilder, value: &[u8]| builder.store_slice(value).map(|_| ());
    builder
        .store_byte(0)
        .and_then(|builder| builder.store_dict(256, write, [(TonHash::from(key), value)].into()))
        .expect("one short value fits");
    encoded(&mut builder)
}

#[tokio::test]
async fn a_scale_in_an_unreadable_layout_is_refused_rather_than_read_as_missing() {
    let (facts, _) = facts_of(Some(&content_with_inline("decimals", &[0xff, 6])), None).await;
    assert_refused(&facts.unwrap_err(), UNREAD);
    let (facts, _) = facts_of(Some(&content_with_inline("name", &[0xff, 6])), None).await;
    let expected = TokenFacts::new(9, None, None);
    assert_eq!(facts.unwrap(), Some(expected), "a label is only a courtesy");
}

#[tokio::test]
async fn a_link_that_cannot_be_read_is_refused_rather_than_read_as_missing() {
    let mut builder = CellBuilder::new();
    builder.store_byte(1).and_then(|builder| builder.store_slice(&[0xff])).unwrap();
    for content in [content_with_inline("uri", &[0xff, 6]), encoded(&mut builder)] {
        let (facts, links) = facts_of(Some(&content), None).await;
        assert_refused(&facts.unwrap_err(), UNREAD);
        assert!(links.is_empty(), "{links:?}");
    }
}

#[tokio::test]
async fn a_master_that_names_no_wallets_is_no_token() {
    let node = Node::new();
    {
        let mut state = node.state.lock();
        state.content = Some(HYDRA_CONTENT.to_owned());
        let mut jetton = FakeJetton::new(custom().into(), ADDED_SEED);
        jetton.has_wallets = false;
        state.jettons.push(jetton);
    }
    assert_eq!(node.adapter().await.token_facts(NOT).await.unwrap(), None);
}

#[tokio::test]
async fn an_added_jetton_that_answers_nonsense_stops_only_its_own_reads() {
    for has_wallets in [false, true] {
        let node = Node::new();
        let mut hostile = FakeJetton::new(custom().into(), ADDED_SEED);
        hostile.has_wallets = has_wallets;
        hostile.status = String::from("active");
        hostile.owner = Some(TonAddress::NULL);
        hostile.position = json!({"lt":"7","hash":STANDARD.encode([7; 32])});
        node.state.lock().jettons.push(hostile);
        let adapter = node.adapter_carrying(&[custom()], watched()).await;
        for _ in 0..2 {
            let events = FakeEventSink::new();
            let deadline = node.clock.deadline_in(Duration::from_secs(60));
            let progress = adapter.sync(deadline, &events).await.unwrap();
            assert!(progress.is_history_complete, "has wallets: {has_wallets}");
            let mut balances = 0;
            for event in events.drain() {
                if let WalletEvent::BalanceChanged(update) = event {
                    assert_ne!(update.asset, AssetId::Token(custom().into()));
                    balances += 1;
                }
            }
            assert_eq!(balances, 4, "Gram and the listed jettons");
        }
    }
}

#[tokio::test]
async fn an_added_jetton_a_node_cannot_read_stops_only_its_own_reads() {
    for is_found in [false, true] {
        let node = Node::new();
        if is_found {
            let mut unreadable = FakeJetton::new(custom().into(), ADDED_SEED);
            unreadable.status = String::from("active");
            unreadable.position = json!({"lt":"7","hash":STANDARD.encode([7; 32])});
            unreadable.pages = [json!([]), json!([])].into();
            node.state.lock().jettons.push(unreadable);
        }
        let adapter = node.adapter_carrying(&[custom()], watched()).await;
        for _ in 0..2 {
            let deadline = node.clock.deadline_in(Duration::from_secs(60));
            let progress = adapter.sync(deadline, &FakeEventSink::new()).await.unwrap();
            assert!(progress.is_history_complete, "found: {is_found}");
        }
    }
}

#[tokio::test]
async fn an_address_that_is_no_jetton_master_is_no_token() {
    let (facts, _) = facts_of(None, None).await;
    assert_eq!(facts.unwrap(), None);
}

#[test]
fn a_jetton_master_has_one_spelling() {
    let master = TonAddress::from_base64_url(NOT).unwrap();
    for spelling in [NOT, &master.to_hex(), &master.to_base64_url_flags(true, false)] {
        assert_eq!(ENTRY.token_contract(spelling).as_deref(), Ok(NOT), "{spelling}");
    }
    ENTRY.token_contract(&format!("ton://transfer/{NOT}?text=hello")).unwrap_err();
}

fn custom() -> CustomToken {
    CustomToken::new(ChainId::Ton, NOT, 9).expect("a spelled master")
}

fn retracted_txids(events: &[WalletEvent]) -> BTreeSet<String> {
    events
        .iter()
        .filter_map(|event| {
            if let WalletEvent::TxRetracted(retraction) = event {
                Some(retraction.txid.value().to_owned())
            } else {
                None
            }
        })
        .collect()
}

fn gram_txids(records: &[TxRecord]) -> BTreeSet<String> {
    records
        .iter()
        .filter(|record| record.asset == AssetId::Native(ChainId::Ton))
        .map(|record| record.txid.value().to_owned())
        .collect()
}

#[tokio::test]
async fn adding_a_jetton_leaves_the_receipts_of_others_alone() {
    let node = Node::new();
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    let master = TonAddress::new(0, [8; 32].into()).to_base64_url();
    let other = CustomToken::new(ChainId::Ton, &master, 9).unwrap();
    {
        let mut state = node.state.lock();
        state.jettons.push(FakeJetton::new(custom().into(), ADDED_SEED));
        let mut jetton = FakeJetton::new(other.into(), 8);
        jetton.status = String::from("active");
        state.jettons.push(jetton);
    }
    let mut receipts = Vec::new();
    for tokens in [&[][..], &[other]] {
        replay_usdt(&node, custom());
        let adapter = node.adapter_carrying(tokens, watched.clone()).await;
        let events = FakeEventSink::new();
        let deadline = node.clock.deadline_in(Duration::from_secs(60));
        assert!(adapter.sync(deadline, &events).await.unwrap().is_history_complete);
        let events = events.drain();
        assert_eq!(retracted_txids(&events), BTreeSet::new(), "an excess no send claims stays");
        receipts.push(gram_txids(&records(&events)));
    }
    assert_eq!(receipts[0].len(), 6);
    assert_eq!(receipts[0], receipts[1]);
}

#[tokio::test]
async fn adding_a_jetton_rereads_its_transfers_and_removing_it_the_gram_they_carried() {
    let node = Node::new();
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    {
        let mut state = node.state.lock();
        state.jettons.push(FakeJetton::new(custom().into(), ADDED_SEED));
    }
    let mut passes: Vec<Vec<WalletEvent>> = Vec::new();
    for tokens in [&[][..], &[custom()], &[custom()], &[]] {
        if passes.len() != 2 {
            replay_usdt(&node, custom());
        }
        let adapter = node.adapter_carrying(tokens, watched.clone()).await;
        let events = FakeEventSink::new();
        let deadline = node.clock.deadline_in(Duration::from_secs(60));
        assert!(adapter.sync(deadline, &events).await.unwrap().is_history_complete);
        passes.push(events.drain());
    }
    let retracted = retracted_txids(&passes[1]);
    let [before, after, settled, removed] =
        passes.iter().map(|events| records(events)).collect::<Vec<_>>().try_into().unwrap();
    let asset = AssetId::Token(custom().into());
    assert!(before.iter().all(|record| record.asset == AssetId::Native(ChainId::Ton)));
    let sent: Vec<u128> = after
        .iter()
        .filter(|record| record.asset == asset && record.direction == TxDirection::Outgoing)
        .map(|record| record.amount.base_units())
        .collect();
    assert_eq!(sent, [110_000, 120_000]);
    let kept = gram_txids(&after);
    let carried: BTreeSet<String> = gram_txids(&before).difference(&kept).cloned().collect();
    assert_eq!(carried.len(), 5, "two sends, the excess of each, and a notification");
    assert_eq!(retracted, carried);
    assert!(settled.is_empty(), "the whole history is read once");
    assert_eq!(gram_txids(&removed), gram_txids(&before), "removing it brings back what it hid");
}

#[tokio::test]
async fn a_change_of_jettons_undone_after_a_pass_cut_short_reads_everything_again() {
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    for (kept, tried) in [(&[][..], &[custom()][..]), (&[custom()], &[])] {
        let node = Node::new();
        node.state.lock().jettons.push(FakeJetton::new(custom().into(), ADDED_SEED));
        let mut passes = Vec::new();
        for (tokens, is_cut_short) in [(kept, false), (tried, true), (kept, false)] {
            replay_usdt(&node, custom());
            if is_cut_short {
                let mut state = node.state.lock();
                let rows = state.pages[0].as_array_mut().unwrap();
                rows.last_mut().unwrap()["transaction_id"]["lt"] = json!("1");
            }
            let adapter = node.adapter_carrying(tokens, watched.clone()).await;
            let events = FakeEventSink::new();
            let deadline = node.clock.deadline_in(Duration::from_secs(60));
            assert_eq!(adapter.sync(deadline, &events).await.is_err(), is_cut_short);
            passes.push(events.drain());
        }
        let [before, partial, after] = passes.try_into().unwrap();
        assert!(!records(&partial).is_empty(), "it was cut short after some rows");
        assert_eq!(records(&after), records(&before), "{tried:?} in place of {kept:?}");
        assert_eq!(retracted_txids(&after), retracted_txids(&before));
    }
}

/// A hostile master names the wallet of a jetton the user holds as its own.
#[tokio::test]
async fn an_added_jetton_never_takes_over_the_history_of_the_wallet_it_names() {
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    let hostile = AssetId::Token(custom().into());
    let usdt = AssetId::Token(TokenId::UsdtJetton.into());
    let node = Node::new();
    {
        let mut state = node.state.lock();
        let mut jetton = FakeJetton::new(custom().into(), ADDED_SEED);
        jetton.wallet = TonAddress::from_base64_url(USDT_WALLET).unwrap();
        state.jettons.push(jetton);
        // The first pass learns only the hostile one.
        state.jetton(TokenId::UsdtJetton).has_wallets = false;
    }
    replay_usdt(&node, TokenId::UsdtJetton);
    let adapter = node.adapter_carrying(&[custom()], watched).await;
    let events = FakeEventSink::new();
    let deadline = node.clock.deadline_in(Duration::from_secs(60));
    assert!(!adapter.sync(deadline, &events).await.unwrap().is_history_complete);
    node.state.lock().jetton(TokenId::UsdtJetton).has_wallets = true;
    let deadline = node.clock.deadline_in(Duration::from_secs(60));
    assert!(adapter.sync(deadline, &events).await.unwrap().is_history_complete);

    let read = records(&events.drain());
    assert!(read.iter().all(|record| record.asset != hostile), "{read:?}");
    let sent: Vec<u128> = read
        .iter()
        .filter(|record| record.asset == usdt && record.direction == TxDirection::Outgoing)
        .map(|record| record.amount.base_units())
        .collect();
    assert_eq!(sent, [110_000, 120_000]);
}

#[tokio::test]
async fn an_added_jettons_transfers_are_read_once_its_wallet_is_deployed_and_names_it() {
    let master = TonAddress::new(0, [8; 32].into()).to_base64_url();
    let other = CustomToken::new(ChainId::Ton, &master, 9).unwrap();
    // The wallet belongs to the added jetton, or to one the user hasn't added.
    for (owner, sent) in [(custom(), &[110_000, 120_000][..]), (other, &[])] {
        let node = Node::new();
        {
            let mut state = node.state.lock();
            state.jettons.push(FakeJetton::new(owner.into(), 8));
            if owner != custom() {
                let mut hostile = FakeJetton::new(custom().into(), ADDED_SEED);
                hostile.wallet = TonAddress::from_base64_url(USDT_WALLET).unwrap();
                state.jettons.push(hostile);
            }
        }
        replay_usdt(&node, owner);
        node.state.lock().jetton(owner).status = String::from("uninitialized");
        let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
        let adapter = node.adapter_carrying(&[custom()], watched).await;
        let mut passes = Vec::new();
        for _ in 0..3 {
            let events = FakeEventSink::new();
            let deadline = node.clock.deadline_in(Duration::from_secs(60));
            adapter.sync(deadline, &events).await.unwrap();
            passes.push(events.drain());
            replay_usdt(&node, owner);
        }
        let [undeployed, _, settled] = passes.try_into().unwrap();
        assert_eq!(gram_txids(&records(&undeployed)).len(), 6, "every transaction is read as Gram");
        let carried: Vec<u128> = records(&settled)
            .iter()
            .filter(|record| record.asset == AssetId::Token(custom().into()))
            .filter(|record| record.direction == TxDirection::Outgoing)
            .map(|record| record.amount.base_units())
            .collect();
        assert_eq!(carried, sent);
        assert_eq!(retracted_txids(&settled).is_empty(), sent.is_empty());
    }
}

/// One external message that makes `owner` pay 1 Gram to a non-bounceable address and send USDT.
fn batch(
    owner: &TonAddress,
    usdt_wallet: &TonAddress,
    lt: u64,
    unix_secs: u32,
) -> Result<Value, TonCellError> {
    let recipient = TonAddress::from_base64_url(RECIPIENT).expect("the recipient parses");
    let MsgAddress::Int(owner_address) = owner.to_msg_address() else {
        panic!("a wallet has an internal address");
    };
    let inbound = Message::new(
        CommonMsgInfo::ExtIn(ExtInMsgInfo {
            src: MsgAddressExt::None(MsgAddrNone {}),
            dest: owner_address,
            import_fee: Grams::new(0u32.into()),
        }),
        Cell::default().to_arc(),
    );
    let transfer = JettonTransferMessage {
        query_id: 1,
        amount: 5_000_000u32.into(),
        destination: recipient.to_msg_address(),
        response_destination: owner.to_msg_address(),
        custom_payload: None,
        forward_ton_amount: 1u32.into(),
        forward_payload: EitherRef {
            value: Cell::default().to_arc(),
            layout: EitherRefLayout::Native,
        },
    };
    let outbound = |to: &TonAddress, nanogram: u32, bounce: bool, body: ArcCell| {
        let info = CommonMsgInfo::Int(IntMsgInfo {
            ihr_disabled: true,
            bounce,
            bounced: false,
            src: owner.to_msg_address(),
            dest: to.to_msg_address(),
            value: CurrencyCollection::new(nanogram.into()),
            ihr_fee: Grams::new(0u32.into()),
            fwd_fee: Grams::new(0u32.into()),
            created_lt: lt,
            created_at: unix_secs,
        });
        Message::new(info, body).to_cell().map(Cell::to_arc)
    };
    let sent = [
        (0u16, outbound(&recipient, 1_000_000_000, false, Cell::default().to_arc())?),
        (1, outbound(usdt_wallet, 50_000_000, true, transfer.to_cell()?.to_arc())?),
    ];
    let mut messages = CellBuilder::new();
    messages.store_ref_cell_optional(Some(&inbound.to_cell()?.to_arc()))?.store_dict(
        15,
        val_writer_ref_cell,
        sent.into(),
    )?;
    // `trans_storage$0001`, which has no compute phase to fail.
    let mut description = CellBuilder::new();
    description.store_u8(4, 1)?;
    let mut transaction = CellBuilder::new();
    transaction
        .store_u8(4, 7)?
        .store_tonhash(&owner.hash_part)?
        .store_u64(64, lt)?
        .store_slice(&[0; 32])?
        .store_u64(64, 0)?
        .store_u32(32, unix_secs)?
        .store_u16(15, 2)?
        .store_u8(4, 0)?
        .store_child(messages.build()?)?
        .store_coins(&0u32.into())?
        .store_bit(false)?
        .store_child(Cell::default())?
        .store_child(description.build()?)?;
    let cell = transaction.build()?;
    Ok(json!({
        "utime": unix_secs,
        "data": STANDARD.encode(cell.to_boc(false)?),
        "transaction_id": {"lt": lt.to_string(), "hash": STANDARD.encode(cell.cell_hash().as_slice())},
    }))
}

#[tokio::test]
async fn gram_sent_beside_a_jetton_survives_being_read_again() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let tx = adapter.build_tx(&request()).await.unwrap();
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();
    let unix_secs = u32::try_from(node.clock.now_secs().unwrap()).unwrap();
    {
        let mut state = node.state.lock();
        let usdt_wallet = state.jetton(TokenId::UsdtJetton).wallet.clone();
        let row = batch(&state.sender, &usdt_wallet, 1_000, unix_secs).unwrap();
        state.position = row["transaction_id"].clone();
        state.pages = [json!([row]), json!([row])].into();
    }
    let usdt = AssetId::Token(TokenId::UsdtJetton.into());
    // The pending payment makes the second pass reach back over the batch.
    for assets in [vec![AssetId::Native(ChainId::Ton), usdt], vec![usdt]] {
        let events = FakeEventSink::new();
        adapter.sync(node.clock.deadline_in(Duration::from_secs(30)), &events).await.unwrap();
        let events = events.drain();
        let recorded: Vec<AssetId> = records(&events).iter().map(|record| record.asset).collect();
        assert_eq!(recorded, assets);
        assert_eq!(retracted_txids(&events), BTreeSet::new());
    }
}

#[tokio::test]
async fn an_added_jetton_is_sent_with_its_contract_in_the_review() {
    let node = Node::new();
    let mut jetton = FakeJetton::new(custom().into(), ADDED_SEED);
    jetton.status = String::from("active");
    jetton.balance = 5_000_000_000;
    node.state.lock().jettons.push(jetton);
    let adapter = node.adapter_carrying(&[custom()], watched()).await;
    let tx = adapter.build_tx(&jetton_request(custom(), 1_000_000_000)).await.unwrap();
    assert_eq!(tx.preview.asset, AssetId::Token(custom().into()));
    assert!(tx.preview.details.iter().any(|row| row.label == "Token contract" && row.value == NOT));
    let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
    adapter.broadcast(&signed).await.unwrap();

    let restarted = node.adapter().await;
    let events = FakeEventSink::new();
    let deadline = node.clock.deadline_in(Duration::from_secs(60));
    restarted.sync(deadline, &events).await.expect("a removed token's send is still followed");

    let error = Node::new()
        .adapter()
        .await
        .build_tx(&jetton_request(custom(), 1))
        .await
        .expect_err("a token this wallet does not carry");
    assert_refused(&error, "Choose an asset on TON.");
}
