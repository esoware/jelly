use std::collections::BTreeSet;
use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jelly_core::{
    AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, CustomToken, ScriptKind,
    TokenFacts, TokenReader as _, TxDirection, TxRecord, WalletEvent,
    test_util::{FakeEventSink, MemoryCursorStore, assert_refused, records},
};
use jelly_net::PublicLink;
use jelly_ton::ENTRY;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tonlib_core::TonHash;
use tonlib_core::cell::CellBuilder;
use tonlib_core::types::TonAddress;

use super::common::{
    ADDED_SEED, FakeJetton, Node, USDT_SECRET, encoded, jetton_request, key, replay_usdt, watched,
    watched_as,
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
    for document in [None, Some("<html>"), Some(r#"{"decimals":"many"}"#)] {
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
        let adapter =
            node.adapter_carrying(&[custom()], Arc::<MemoryCursorStore>::clone(&node.cursors));
        adapter.set_watch_set(&[watched()]).await.unwrap();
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
        let adapter =
            node.adapter_carrying(&[custom()], Arc::<MemoryCursorStore>::clone(&node.cursors));
        adapter.set_watch_set(&[watched()]).await.unwrap();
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
        state.sender = TonAddress::from_base64_url(watched.address.value()).unwrap();
        state.jettons.push(FakeJetton::new(custom().into(), ADDED_SEED));
        state.jettons.push(FakeJetton::new(other.into(), 8));
    }
    let mut receipts = Vec::new();
    for tokens in [&[][..], &[other]] {
        replay_usdt(&node, custom());
        let adapter = node.adapter_carrying(tokens, Arc::<MemoryCursorStore>::clone(&node.cursors));
        adapter.set_watch_set(from_ref(&watched)).await.unwrap();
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
async fn adding_a_jetton_reads_the_transfers_an_earlier_pass_took_for_plain_payments() {
    let node = Node::new();
    let cursors = Arc::new(MemoryCursorStore::new());
    let watched = watched_as(USDT_SECRET, ScriptKind::TonV5r1);
    {
        let mut state = node.state.lock();
        state.sender = TonAddress::from_base64_url(watched.address.value()).unwrap();
        state.jettons.push(FakeJetton::new(custom().into(), ADDED_SEED));
    }
    let mut passes: Vec<Vec<WalletEvent>> = Vec::new();
    for tokens in [&[][..], &[custom()], &[custom()]] {
        if passes.len() < 2 {
            replay_usdt(&node, custom());
        }
        let adapter = node.adapter_carrying(tokens, Arc::<MemoryCursorStore>::clone(&cursors));
        adapter.set_watch_set(from_ref(&watched)).await.unwrap();
        let events = FakeEventSink::new();
        let deadline = node.clock.deadline_in(Duration::from_secs(60));
        assert!(adapter.sync(deadline, &events).await.unwrap().is_history_complete);
        passes.push(events.drain());
    }
    let retracted = retracted_txids(&passes[1]);
    let [before, after, settled] =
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
}

#[tokio::test]
async fn an_added_jetton_is_sent_with_its_contract_in_the_review() {
    let node = Node::new();
    let mut jetton = FakeJetton::new(custom().into(), ADDED_SEED);
    jetton.status = String::from("active");
    jetton.balance = 5_000_000_000;
    node.state.lock().jettons.push(jetton);
    let adapter =
        node.adapter_carrying(&[custom()], Arc::<MemoryCursorStore>::clone(&node.cursors));
    adapter.set_watch_set(&[watched()]).await.unwrap();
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
