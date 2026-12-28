use std::collections::BTreeSet;
use std::future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, ChainSyncProgress, Clock as _,
    CustomToken, ScriptKind, TokenFacts, TokenId, TokenReader as _, TxDirection, TxHeight,
    TxOutcome, TxRecord, WalletEvent,
    test_util::{FakeEventSink, MemoryCursorStore, assert_refused, balances, records},
};
use jelly_net::PublicLink;
use jelly_ton::{ENTRY, Method, TonAdapter, TonError, TonNode};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::runtime::Builder;
use tokio::time::timeout;
use tonlib_core::TonHash;
use tonlib_core::cell::{ArcCell, Cell, CellBuilder, TonCellError};
use tonlib_core::tlb_types::block::coins::Grams;
use tonlib_core::tlb_types::block::message::{CommonMsgInfo, ExtInMsgInfo, Message};
use tonlib_core::tlb_types::block::msg_address::{MsgAddrNone, MsgAddress, MsgAddressExt};
use tonlib_core::tlb_types::tlb::TLB as _;
use tonlib_core::types::TonAddress;

use super::common::{
    ADDED_SEED, Ending, FakeJetton, NOT_CONTENT, Node, RECIPIENT, USDT_SECRET, USDT_WALLET,
    ZERO_HASH, encoded, jetton_request, key, outbound, replay_usdt, request, row, transfer,
    watched, watched_as,
};

const NOT: &str = "EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT";

/// A mainnet content cell that keeps everything on chain.
const HYDRA_CONTENT: &str = "te6cckECEgEAAyUAAQMAwAECASACAwFDv/CC62Y7V6ABkvSmrEZyiN8t/t252hvuKPZSHIvr0h8ewAQCASAFBgCaAGh0dHBzOi8vcmF3LmdpdGh1YnVzZXJjb250ZW50LmNvbS9TaGFkb3dUaS90b2tlbl9zb255YS9tYWluL0xPR09fMjU2XzI1Ni5wbmcCASAHCAIBIAsMAUG/RUam/+G3nP3Ya609uHQxPc3i+wXmp0qn81UtlhfHnRMJAUG/btT5QqeEjOLLBmt3oRKMah/4xD9Dii3OJGErqf+riwMKAAwASHlkcmEADABIWURSQQFBv1II3vRvWh1Pnc5mqzCfSoUTBfFm+R73nZI+9Y40+aIJDQFBv10B+l48BpAcRQRsay3c6lr3ZP6g7tcqENQE8jEs6yR9EQH+AE9ubHkgMC42NiUgb2YgdGhlIHRva2VucyBmcm9tIHRoZSB0b3RhbCB2b2x1bWUgYXJlIHByb3ZpZGVkIGZvciBzYWxlLCB3aGlsZSB0aGUgcmVzdCBvZiB0aGUgdG9rZW5zIHdpbGwgYmUgaW50ZW5kZWQgZm9yIGZhcm1pbg4B/GcuIFRoZSB1bmlxdWVuZXNzIG9mIG91ciBmYXJtaW5nIGxpZXMgaW4gaXRzIGxvbmctdGVybSBwZXJzcGVjdGl2ZSAtIGRlc2lnbmVkIGZvciBkZWNhZGVzLiBUaGlzIG1lYW5zIHRoYXQgZWFjaCBwYXJ0aWNpcGFudCBpbg8B/HZlc3RpbmcgaW4gYWdyaWN1bHR1cmUgcGxheXMgYSBrZXkgcm9sZSBpbiBzaGFwaW5nIHRoZSBzdXN0YWluYWJpbGl0eSBhbmQgZ3Jvd3RoIG9mIHRoZSB0b2tlbi4gT25seSAxMDAsMDAwIGh5ZHJhIGNvaW5zIGNhbiBiZRAA3CBtaW5lZCBhbm51YWxseS4gVGVsZWdyYW06IGh0dHBzOi8vdC5tZS9Ub25fSFlEUkFjb2luIGh0dHBzOi8vdC5tZS9Ub25fSFlEUkFfQ29tbXVuaXR5IGh0dHA6Ly90Lm1lL1RPTkh5ZHJhQm90AAQANpMEFbk=";

const UNREAD: &str = "Jelly could not read this token's details. Try again later.";
const UNREADABLE: &str =
    "This token keeps its details where Jelly cannot read them, so it cannot be added.";

const RESCALED: &str = "This token's contract answers with other decimals than when you added it. \
     Remove the token and add it again, or try another endpoint.";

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
    // Nothing on the user's own network is asked, and Jelly has no way to read IPFS.
    for link in ["https://192.168.0.1/jetton.json", "ipfs://QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79"]
    {
        let content = off_chain_content(link);
        let (facts, links) = facts_of(Some(&content), Some(r#"{"decimals":"6"}"#)).await;
        assert_refused(&facts.unwrap_err(), UNREADABLE);
        assert!(links.is_empty(), "{links:?}");
    }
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
    assert_refused(&facts.unwrap_err(), UNREADABLE);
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
        assert_refused(&facts.unwrap_err(), UNREADABLE);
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
        for expected in [4, 2] {
            let (progress, events) = pass(&node, &adapter).await;
            assert!(progress.is_history_complete, "has wallets: {has_wallets}");
            let balances = balances(&events);
            let added = AssetId::Token(custom().into());
            assert!(balances.iter().all(|(_, asset, _)| *asset != added));
            assert_eq!(balances.len(), expected, "Gram, and the listed jettons or one in turn");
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
            let (progress, _) = pass(&node, &adapter).await;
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

async fn pass(node: &Node, adapter: &TonAdapter) -> (ChainSyncProgress, Vec<WalletEvent>) {
    let events = FakeEventSink::new();
    let deadline = node.clock.deadline_in(Duration::from_secs(60));
    let progress = adapter.sync(deadline, &events).await.expect("the pass completes");
    (progress, events.drain())
}

fn sent_units(records: &[TxRecord], asset: AssetId) -> Vec<u128> {
    records
        .iter()
        .filter(|record| record.asset == asset && record.direction == TxDirection::Outgoing)
        .map(|record| record.amount.base_units())
        .collect()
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
        let (progress, events) = pass(&node, &adapter).await;
        assert!(progress.is_history_complete);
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
        let (progress, events) = pass(&node, &adapter).await;
        assert!(progress.is_history_complete);
        passes.push(events);
    }
    let retracted = retracted_txids(&passes[1]);
    let [before, after, settled, removed] =
        passes.iter().map(|events| records(events)).collect::<Vec<_>>().try_into().unwrap();
    assert!(before.iter().all(|record| record.asset == AssetId::Native(ChainId::Ton)));
    assert_eq!(sent_units(&after, AssetId::Token(custom().into())), [110_000, 120_000]);
    let kept = gram_txids(&after);
    let carried: BTreeSet<String> = gram_txids(&before).difference(&kept).cloned().collect();
    assert_eq!(carried.len(), 5, "two sends, the excess of each, and a notification");
    assert_eq!(retracted, carried);
    assert!(settled.is_empty(), "the whole history is read once");
    assert_eq!(gram_txids(&removed), gram_txids(&before), "removing it brings back what it hid");
    assert!(
        [before, after, removed]
            .iter()
            .flatten()
            .all(|record| matches!(record.height, TxHeight::StandIn(_))),
        "a reread at a later tip moves no stored height"
    );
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
    }
    replay_usdt(&node, TokenId::UsdtJetton);
    let adapter = node.adapter_carrying(&[custom()], watched).await;
    let (progress, events) = pass(&node, &adapter).await;
    assert!(progress.is_history_complete);

    let read = records(&events);
    assert!(read.iter().all(|record| record.asset != hostile), "{read:?}");
    assert_eq!(sent_units(&read, usdt), [110_000, 120_000]);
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
                hostile.wallet = TonAddress::new(0, [ADDED_SEED; 32].into());
                state.jettons.push(hostile);
            }
        }
        replay_usdt(&node, owner);
        node.state.lock().jetton(owner).status = String::from("uninitialized");
        let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
        let adapter = node.adapter_carrying(&[custom()], watched).await;
        let mut passes = Vec::new();
        for _ in 0..3 {
            passes.push(pass(&node, &adapter).await.1);
            replay_usdt(&node, owner);
        }
        let [undeployed, _, settled] = passes.try_into().unwrap();
        assert_eq!(gram_txids(&records(&undeployed)).len(), 6, "every transaction is read as Gram");
        assert_eq!(sent_units(&records(&settled), AssetId::Token(custom().into())), sent);
        assert_eq!(retracted_txids(&settled).is_empty(), sent.is_empty());
    }
}

/// One external message that makes `owner` pay 1 Gram and send USDT.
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
    let at = (lt, unix_secs);
    let sent = vec![
        outbound(owner, &recipient, 1_000_000_000, Cell::default().to_arc(), at)?,
        outbound(owner, usdt_wallet, 50_000_000, transfer(owner, 5_000_000)?, at)?,
    ];
    let first = json!({"lt": "0", "hash": ZERO_HASH});
    row(owner, &inbound.to_cell()?.to_arc(), sent, &first, at, Ending::Done)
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
        let (_, events) = pass(&node, &adapter).await;
        let recorded: Vec<AssetId> = records(&events).iter().map(|record| record.asset).collect();
        assert_eq!(recorded, assets);
        assert_eq!(retracted_txids(&events), BTreeSet::new());
    }
}

#[tokio::test]
async fn a_jetton_send_that_lands_as_gram_alone_still_ends_its_own_row() {
    let gram = AssetId::Native(ChainId::Ton);
    let added = AssetId::Token(custom().into());
    let units = 1_000_000_000;
    let failed = vec![(gram, TxOutcome::Failed, 0, true), (added, TxOutcome::Failed, 0, false)];
    // The user kept the jetton, removed it before the send landed, or kept it and the send failed.
    for (kept, ending, expected) in [
        (&[custom()][..], Ending::Done, vec![(added, TxOutcome::Success, units, true)]),
        (
            &[],
            Ending::Done,
            vec![
                (gram, TxOutcome::Success, 50_000_000, true),
                (added, TxOutcome::Success, units, false),
            ],
        ),
        (&[custom()], Ending::Aborted, failed.clone()),
        (&[custom()], Ending::Skipped, failed),
    ] {
        let node = Node::new();
        let mut jetton = FakeJetton::new(custom().into(), ADDED_SEED);
        jetton.status = String::from("active");
        jetton.balance = 5_000_000_000;
        let jetton_wallet = jetton.wallet.clone();
        node.state.lock().jettons.push(jetton);
        let adapter = node.adapter_carrying(&[custom()], watched()).await;
        let tx = adapter.build_tx(&jetton_request(custom(), units)).await.unwrap();
        let signed = adapter.sign_tx(&tx, &[key()]).unwrap();
        adapter.broadcast(&signed).await.unwrap();
        {
            let mut state = node.state.lock();
            let owner = state.sender.clone();
            let at = (1_000, u32::try_from(node.clock.now_secs().unwrap()).unwrap());
            let inbound = Cell::from_boc(signed.raw.as_bytes()).unwrap().to_arc();
            let body = transfer(&owner, u32::try_from(units).unwrap()).unwrap();
            let mut sent = vec![outbound(&owner, &jetton_wallet, 50_000_000, body, at).unwrap()];
            if ending != Ending::Done {
                sent.clear();
            }
            let landed = row(&owner, &inbound, sent, &state.position, at, ending).unwrap();
            state.position = landed["transaction_id"].clone();
            state.pages = [json!([landed])].into();
        }

        let adapter = node.adapter_carrying(kept, watched()).await;
        let (_, events) = pass(&node, &adapter).await;
        let records = records(&events);
        assert!(
            records
                .iter()
                .all(|record| record.txid == signed.txid && record.height.value().is_some())
        );
        let read: Vec<(AssetId, TxOutcome, u128, bool)> = records
            .iter()
            .map(|record| {
                let units = record.amount.base_units();
                (record.asset, record.outcome, units, record.fee.is_some())
            })
            .collect();
        assert_eq!(read, expected, "{ending:?}");
        adapter.build_tx(&request()).await.expect("the address can send again");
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
    let deadline = node.clock.deadline_in(Duration::from_secs(60));
    let followed = restarted.sync(deadline, &FakeEventSink::new()).await;
    followed.expect("a removed token's send is still followed");

    let error = Node::new()
        .adapter()
        .await
        .build_tx(&jetton_request(custom(), 1))
        .await
        .expect_err("a token this wallet does not carry");
    assert_refused(&error, "Choose an asset on TON.");
}

/// With four-byte counts, indices, and offsets.
fn bag(cell_count: u32, cells: &[u8]) -> String {
    let size = u32::try_from(cells.len()).expect("a test bag is small");
    let mut bytes = vec![0xb5, 0xee, 0x9c, 0x72, 4, 4];
    for field in [cell_count, 1, 0, size, 0] {
        bytes.extend_from_slice(&field.to_be_bytes());
    }
    bytes.extend_from_slice(cells);
    STANDARD.encode(bytes)
}

#[tokio::test]
async fn bug_a_bag_that_claims_four_billion_cells_is_refused_without_reserving_them() {
    let (facts, _) = facts_of(Some(&bag(u32::MAX, &[0, 0])), None).await;
    facts.expect_err("a bag that holds one cell of the four billion it claims");
}

#[tokio::test]
async fn bug_a_bag_nested_deeper_than_any_cell_is_refused_without_a_stack_overflow() {
    // TVM's `CellTraits::max_depth` is 1024.
    let depth: u32 = 60_000;
    let mut cells = Vec::new();
    for index in 1..depth {
        cells.extend_from_slice(&[1, 0]);
        cells.extend_from_slice(&index.to_be_bytes());
    }
    cells.extend_from_slice(&[0, 0]);
    let (facts, _) = facts_of(Some(&bag(depth, &cells)), None).await;
    facts.expect_err("a bag no contract can hold");
}

/// TEP-64's on-chain content.
fn content_of(entries: Cell) -> String {
    let mut builder = CellBuilder::new();
    builder
        .store_byte(0)
        .and_then(|builder| builder.store_bit(true))
        .and_then(|builder| builder.store_child(entries))
        .expect("a prefix, a flag, and a reference fit");
    encoded(&mut builder)
}

#[tokio::test]
async fn bug_a_content_dictionary_with_a_label_longer_than_its_keys_is_refused_without_a_panic() {
    let mut child = CellBuilder::new();
    child.store_u8(2, 0b10).unwrap();
    let mut entries = CellBuilder::new();
    // `hml_same$11` repeats a bit up to 511 times, though a key has 256.
    entries.store_u8(2, 0b11).unwrap().store_bit(false).unwrap().store_u16(9, 511).unwrap();
    entries.store_child(child.build().unwrap()).unwrap();
    let (facts, _) = facts_of(Some(&content_of(entries.build().unwrap())), None).await;
    assert!(
        !matches!(facts, Ok(Some(_))),
        "an unreadable dictionary passes for a token: {facts:?}"
    );
}

#[test]
fn bug_a_content_dictionary_that_shares_its_branches_is_answered_in_bounded_time() {
    // These 257 cells spell 2^256 keys, since each fork names one branch twice.
    let mut entries = CellBuilder::new().store_u8(2, 0).unwrap().build().unwrap();
    for _ in 0..256 {
        let branch = entries.to_arc();
        let mut fork = CellBuilder::new();
        fork.store_u8(2, 0).unwrap();
        fork.store_reference(&branch).unwrap().store_reference(&branch).unwrap();
        entries = fork.build().unwrap();
    }
    let content = content_of(entries);
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let runtime = Builder::new_current_thread().build().expect("a runtime starts");
        let (facts, _) = runtime.block_on(facts_of(Some(&content), None));
        let _ = sender.send(facts);
    });
    let answer = receiver.recv_timeout(Duration::from_secs(2));
    assert!(answer.is_ok(), "the lookup is still walking the dictionary: {answer:?}");
}

/// What a USDT send of two hours ago reads as once its jetton wallet got `message` from `sender`.
async fn usdt_send_before(
    sender: Option<TonAddress>,
    is_bounced: bool,
    body: Cell,
    ending: Ending,
) -> (TxOutcome, u128) {
    let node = Node::new();
    let adapter = node.adapter().await;
    let two_hours_ago = u32::try_from(node.clock.now_secs().expect("the clock reads"));
    let two_hours_ago = two_hours_ago.expect("the time fits") - 7_200;
    {
        let mut state = node.state.lock();
        let usdt_wallet = state.jetton(TokenId::UsdtJetton).wallet.clone();
        let sent =
            batch(&state.sender, &usdt_wallet, 1_000, two_hours_ago).expect("the row serializes");
        state.position = sent["transaction_id"].clone();
        state.pages = [json!([sent])].into();

        let sender = sender.unwrap_or_else(|| state.sender.clone());
        let at = (1_005, two_hours_ago);
        let message =
            outbound(&sender, &usdt_wallet, 1, body.to_arc(), at).expect("the message serializes");
        let mut message = Message::from_cell(&message).expect("the message parses");
        let CommonMsgInfo::Int(info) = &mut message.info else {
            panic!("expected an internal message");
        };
        info.bounced = is_bounced;
        let message = message.to_cell().expect("the message serializes").to_arc();
        let first = json!({"lt": "0", "hash": ZERO_HASH});
        let received = row(&usdt_wallet, &message, Vec::new(), &first, at, ending)
            .expect("the row serializes");
        let jetton = state.jetton(TokenId::UsdtJetton);
        jetton.status = String::from("active");
        jetton.position = received["transaction_id"].clone();
        jetton.pages = [json!([received])].into();
    }
    let (_, events) = pass(&node, &adapter).await;
    let usdt = AssetId::Token(TokenId::UsdtJetton.into());
    let records = records(&events);
    let last = records.iter().rfind(|record| record.asset == usdt).expect("the send is recorded");
    assert_eq!(
        last.fee.map(Amount::base_units),
        Some(50_000_000),
        "nothing of the attached Gram is back"
    );
    (last.outcome, last.amount.base_units())
}

#[tokio::test]
async fn bug_a_jetton_send_the_recipients_wallet_refused_fails_however_late_it_is_read() {
    let refused_transfer = || {
        let mut body = CellBuilder::new();
        body.store_u32(32, 0x178d_4519).unwrap().store_u64(64, 1).unwrap();
        body
    };
    // A bounce carries `0xffffffff`, then the start of the `internal_transfer` it returns.
    let mut body = CellBuilder::new();
    body.store_u32(32, 0xffff_ffff).unwrap();
    body.store_u32(32, 0x178d_4519).unwrap().store_u64(64, 1).unwrap();
    // Since TON's version 12 a contract can ask for `new_bounce_body#fffffffe original_body:^Cell
    // original_info:^NewBounceOriginalInfo bounced_by_phase:uint8 exit_code:int32 ...`.
    let mut original_info = CellBuilder::new();
    original_info.store_coins(&1u32.into()).unwrap();
    original_info.store_u64(64, 1_001).unwrap().store_u32(32, 1).unwrap();
    let mut newer_body = CellBuilder::new();
    newer_body.store_u32(32, 0xffff_fffe).unwrap();
    newer_body.store_child(refused_transfer().build().unwrap()).unwrap();
    newer_body.store_child(original_info.build().unwrap()).unwrap();
    newer_body.store_u8(8, 1).unwrap().store_i32(32, 709).unwrap().store_bit(false).unwrap();
    for body in [body, newer_body].map(|mut body| body.build().unwrap()) {
        let recipients_wallet = TonAddress::new(0, [7; 32].into());
        assert_eq!(
            usdt_send_before(Some(recipients_wallet), true, body, Ending::Done).await,
            (TxOutcome::Failed, 0),
            "the USDT that came back still counts as sent"
        );
    }
}

#[tokio::test]
async fn bug_a_jetton_send_the_senders_own_wallet_aborted_fails_and_no_stranger_can_fail_one() {
    let owner = TonAddress::from_base64_url(watched().address.value()).unwrap();
    let stranger = TonAddress::new(0, [7; 32].into());
    let body = || transfer(&owner, 5_000_000).unwrap().as_ref().clone();
    let sent = (TxOutcome::Success, 5_000_000);
    for (sender, ending, expected) in [
        (None, Ending::Aborted, (TxOutcome::Failed, 0)),
        (None, Ending::Done, sent),
        (Some(stranger), Ending::Aborted, sent),
    ] {
        let read = usdt_send_before(sender.clone(), false, body(), ending).await;
        assert_eq!(read, expected, "{sender:?}, {ending:?}");
    }
}

/// As slow as a node can be over Tor.
#[derive(Debug)]
struct SlowNode {
    node: Arc<Node>,
    cutoff_millis: AtomicU64,
}

#[async_trait]
impl TonNode for SlowNode {
    async fn call(&self, method: Method, params: Value) -> Result<Value, TonError> {
        self.node.clock.advance(Duration::from_secs(7));
        if self.node.clock.elapsed_millis() > self.cutoff_millis.load(Ordering::SeqCst) {
            future::pending::<()>().await;
        }
        self.node.call(method, params).await
    }

    async fn broadcast(&self, boc: &str) -> Result<(), TonError> {
        self.node.broadcast(boc).await
    }

    async fn metadata(&self, link: &PublicLink) -> Result<Vec<u8>, TonError> {
        self.node.metadata(link).await
    }
}

#[tokio::test]
async fn bug_jettons_too_many_to_look_up_in_one_pass_are_all_found_over_several() {
    let node = Node::new();
    let tokens: Vec<CustomToken> = (10..18)
        .map(|seed| {
            let master = TonAddress::new(0, [seed; 32].into()).to_base64_url();
            let token = CustomToken::new(ChainId::Ton, &master, 9).unwrap();
            node.state.lock().jettons.push(FakeJetton::new(token.into(), seed));
            token
        })
        .collect();
    let slow = Arc::new(SlowNode { node: Arc::clone(&node), cutoff_millis: AtomicU64::new(0) });
    let cursors = Arc::new(MemoryCursorStore::new());
    let clock = Arc::clone(&node.clock);
    let adapter = TonAdapter::new(Arc::<SlowNode>::clone(&slow), cursors, clock, tokens.clone());
    adapter.set_watch_set(&[watched()]).await.unwrap();
    let events = FakeEventSink::new();
    for _ in 0..3 {
        // The engine's `pass_budget`, and its `pass_grace` on top.
        let deadline = node.clock.deadline_in(Duration::from_secs(120));
        let cutoff = node.clock.elapsed_millis() + 150_000;
        slow.cutoff_millis.store(cutoff, Ordering::SeqCst);
        let _ = timeout(Duration::from_secs(1), adapter.sync(deadline, &events)).await;
    }
    let read = balances(&events.drain());
    let missing: Vec<&CustomToken> = tokens
        .iter()
        .filter(|&&token| !read.iter().any(|(_, asset, _)| *asset == AssetId::Token(token.into())))
        .collect();
    assert!(
        missing.is_empty(),
        "each pass loses the lookups of the one before and starts over: {missing:?}"
    );
}

#[tokio::test]
async fn an_added_jetton_is_sent_only_while_its_master_answers_the_same_decimals() {
    let node = Node::new();
    let mut jetton = FakeJetton::new(custom().into(), ADDED_SEED);
    jetton.status = String::from("active");
    jetton.balance = 5_000_000_000;
    node.state.lock().jettons.push(jetton);
    let adapter = node.adapter_carrying(&[custom()], watched()).await;
    let send = jetton_request(custom(), 1_000_000_000);

    // Six decimals, where the jetton was added with nine.
    node.state.lock().content = Some(HYDRA_CONTENT.to_owned());
    let error = adapter.build_tx(&send).await.expect_err("the master answers six");
    assert_refused(&error, RESCALED);

    node.state.lock().content = Some(off_chain_content("https://issuer.example/jetton.json"));
    adapter.quote_fee(&send).await.expect("a scale kept off chain is no mismatch");
    assert!(node.state.lock().links.is_empty(), "the issuer does not hear of a payment");

    node.state.lock().content = None;
    adapter.quote_fee(&send).await.expect("the match is remembered");
}

/// Puts each value in a cell of its own, as the standard wants it.
fn on_chain_content(fields: &[(&str, &str)]) -> String {
    let entries = fields.iter().map(|(name, text)| {
        let mut value = CellBuilder::new();
        value.store_byte(0).and_then(|value| value.store_slice(text.as_bytes())).expect("it fits");
        let key: [u8; 32] = Sha256::digest(name).into();
        (TonHash::from(key), value.build().expect("a short text fits one cell").to_arc())
    });
    let write =
        |builder: &mut CellBuilder, value: ArcCell| builder.store_reference(&value).map(|_| ());
    let mut builder = CellBuilder::new();
    builder
        .store_byte(0)
        .and_then(|builder| builder.store_dict(256, write, entries.collect()))
        .expect("a few fields fit");
    encoded(&mut builder)
}

/// The claims of a TEP-177 jetton come from an address its metadata names.
#[tokio::test]
async fn bug_a_jetton_with_an_unclaimed_airdrop_is_called_mintless() {
    let claims = "https://issuer.example/claims";
    let labels = [("name", "A"), ("symbol", "A"), ("decimals", "9")];
    for (fields, is_mintless) in [
        (labels.to_vec(), false),
        ([labels.as_slice(), &[("custom_payload_api_uri", claims)]].concat(), true),
        ([labels.as_slice(), &[("custom_payload_api_uri", "")]].concat(), false),
    ] {
        let (facts, _) = facts_of(Some(&on_chain_content(&fields)), None).await;
        let expected = TokenFacts { is_mintless, ..TokenFacts::new(9, Some("A"), Some("A")) };
        assert_eq!(facts.unwrap(), Some(expected), "{fields:?}");
    }
    for (extra, is_mintless) in [
        (String::new(), false),
        (format!(r#","custom_payload_api_uri":"{claims}""#), true),
        (String::from(r#","custom_payload_api_uri":null"#), false),
    ] {
        let document = format!(r#"{{"symbol":"NOT","decimals":"9"{extra}}}"#);
        let (facts, _) = facts_of(Some(NOT_CONTENT), Some(&document)).await;
        assert_eq!(facts.unwrap().map(|facts| facts.is_mintless), Some(is_mintless), "{document}");
    }
}
