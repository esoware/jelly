use jelly_core::{Address, ChainAdapter as _, ChainId, ScriptKind, TokenId, test_util::search_for};
use jelly_ton::{ENTRY, Method};
use parking_lot::Mutex;
use tonlib_core::types::TonAddress;

use super::common::{Node, jetton_wallet_of, key};

fn other_versions() -> Vec<Address> {
    let key = key();
    [ScriptKind::TonV4r2, ScriptKind::TonV3r2]
        .into_iter()
        .map(|script| {
            let address = ENTRY.address(&key, Some(script)).expect("every version has an address");
            Address::assume_canonical(ChainId::Ton, address)
        })
        .collect()
}

#[tokio::test]
async fn the_probe_stops_asking_about_an_address_at_its_first_sign_of_use() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let candidates = other_versions();
    node.state.lock().used = vec![TonAddress::from_base64_url(candidates[0].value()).unwrap()];
    let before = node.state.lock().calls.len();
    let used = adapter.script_probe().unwrap().used(&candidates).await.unwrap();
    assert_eq!(used, [candidates[0].clone()]);
    let calls = node.state.lock().calls[before..].to_vec();
    let methods: Vec<Method> = calls.iter().map(|(method, _)| *method).collect();
    assert_eq!(
        methods,
        [
            Method::GetAddressInformation,
            Method::GetAddressInformation,
            Method::GetAddressInformation,
            Method::GetAddressInformation,
            Method::GetAddressInformation,
        ],
        "a candidate in use is asked once, and an unused one about each jetton wallet"
    );
    assert!(
        calls.iter().all(|(_, params)| params.get("seqno").is_none()),
        "the probe asks at the node's latest block, so it spends no call on the tip"
    );
}

#[tokio::test]
async fn a_wallet_that_only_ever_received_usdt_is_found_at_the_first_jetton_asked_about() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let candidates = other_versions();
    let owner = TonAddress::from_base64_url(candidates[0].value()).unwrap();
    node.state.lock().used = vec![jetton_wallet_of(TokenId::UsdtJetton, &owner)];
    let before = node.state.lock().calls.len();
    let used = adapter.script_probe().unwrap().used(&candidates[..1]).await.unwrap();
    assert_eq!(used, [candidates[0].clone()]);
    let methods: Vec<Method> =
        node.state.lock().calls[before..].iter().map(|(method, _)| *method).collect();
    assert_eq!(
        methods,
        [Method::GetAddressInformation, Method::GetAddressInformation],
        "the owner, then USDT's wallet, which most wallets hold"
    );
}

#[tokio::test]
async fn a_wallet_that_only_ever_received_jettons_is_found_in_use() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let candidates = other_versions();
    let owner = TonAddress::from_base64_url(candidates[1].value()).unwrap();
    node.state.lock().used = vec![jetton_wallet_of(TokenId::XautJetton, &owner)];
    let used = adapter.script_probe().unwrap().used(&candidates).await.unwrap();
    assert_eq!(used, [candidates[1].clone()], "the deployed XAUT wallet shows the V3R2 key used");
}

#[tokio::test]
async fn bug_a_version_found_before_the_probe_fails_is_still_found() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let candidates = other_versions();
    let owners: Vec<TonAddress> = candidates
        .iter()
        .map(|candidate| TonAddress::from_base64_url(candidate.value()).unwrap())
        .collect();
    let probe = adapter.script_probe().unwrap();
    {
        let mut state = node.state.lock();
        state.used = vec![owners[0].clone()];
        state.unreadable = vec![owners[1].clone()];
    }
    assert_eq!(probe.used(&candidates).await.unwrap(), candidates[..1]);
    let found = Mutex::new(Vec::new());
    probe
        .find_used(&candidates, &|address| found.lock().push(address))
        .await
        .expect_err("whether the other version was used is not known");
    assert_eq!(found.into_inner(), candidates[..1]);

    // What fails is not the last word on an address either.
    node.state.lock().used = vec![jetton_wallet_of(TokenId::EnaJetton, &owners[1])];
    assert_eq!(probe.used(&candidates).await.unwrap(), candidates[1..]);

    node.state.lock().used.clear();
    probe.used(&candidates).await.expect_err("an address it could not check may be in use");
}

#[tokio::test]
async fn a_telegram_wallet_whose_key_was_changed_is_not_found_in_use() {
    let address = ENTRY.address(&key(), Some(ScriptKind::TonTelegram)).unwrap();
    let owner = TonAddress::from_base64_url(&address).unwrap();
    let candidate = Address::assume_canonical(ChainId::Ton, address);
    for (telegram_key, found) in [(None, vec![candidate.clone()]), (Some([9; 32]), vec![])] {
        let node = Node::new();
        let adapter = node.adapter().await;
        {
            let mut state = node.state.lock();
            state.sender = owner.clone();
            state.version = ScriptKind::TonTelegram;
            state.telegram_key = telegram_key;
            // Nor for what else it holds.
            state.used = vec![jetton_wallet_of(TokenId::UsdtJetton, &owner)];
        }
        let candidates = [candidate.clone()];
        let used = adapter.script_probe().unwrap().used(&candidates).await.unwrap();
        assert_eq!(used, found, "the key {telegram_key:?}");
    }
}

#[tokio::test]
async fn a_search_finds_what_a_probe_does() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let candidates = other_versions();
    let candidates: Vec<&str> = candidates.iter().map(Address::value).collect();
    let owner = TonAddress::from_base64_url(candidates[1]).unwrap();
    node.state.lock().used = vec![jetton_wallet_of(TokenId::UsdtJetton, &owner)];
    let (found, outcome) = search_for(&adapter, ChainId::Ton, &candidates).await;
    outcome.unwrap();
    assert_eq!(found, candidates[1..]);
    assert_eq!(adapter.address_search().unwrap().gap_limit(), 5);
}
