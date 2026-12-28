use jelly_core::{
    Amount, ChainId, ChainSpec, CustomFee, FeeLevel, KeyKind, ScriptKind, SearchPath, Transport,
};

const UTXO: ChainSpec = ChainSpec {
    chain: ChainId::Bitcoin,
    slip44: 0,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/84'/0'/0'/0/{index}",
    search_paths: &[],
    script_kinds: &[
        ScriptKind::P2tr,
        ScriptKind::P2wpkh,
        ScriptKind::P2shP2wpkh,
        ScriptKind::P2pkh,
    ],
    default_script: Some(ScriptKind::P2wpkh),
    settled_confirmations: 6,
    poll_secs: 60,
    review_secs: 300,
    fee_rate_unit: Some("sat/vB"),
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::Rate),
    high_fee: Amount::from_base_units(1_000_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "bitcoin",
    address_family: ChainId::Bitcoin,
    address_prefixes: &["bc1q"],
    explorer_tx_url: None,
    explorer_address_url: None,
    transports: &[Transport::ElectrumSsl],
    can_bump_fee: true,
    can_cancel: true,
    can_sign_messages: false,
    can_reread_history: false,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_payment_links: false,
    has_subaddresses: false,
    has_tokens: false,
    needs_account_key: false,
};

#[test]
fn a_bip44_purpose_picks_the_script_that_derives_under_it() {
    for (purpose, script) in [
        (86, ScriptKind::P2tr),
        (84, ScriptKind::P2wpkh),
        (49, ScriptKind::P2shP2wpkh),
        (44, ScriptKind::P2pkh),
    ] {
        assert_eq!(UTXO.resolve_script(Some(purpose), None).unwrap(), Some(script));
    }
}

#[test]
fn a_purpose_that_names_no_script_falls_back_to_the_default() {
    assert_eq!(UTXO.resolve_script(Some(0), None).unwrap(), Some(ScriptKind::P2wpkh));
    assert_eq!(UTXO.resolve_script(None, None).unwrap(), Some(ScriptKind::P2wpkh));
}

#[test]
fn a_websocket_scheme_picks_the_websocket_transport_and_nothing_else_does() {
    assert_eq!(UTXO.transport_for(" WSS://node.example.org "), Transport::WsJsonrpc);
    assert_eq!(UTXO.transport_for("ws://127.0.0.1:8546"), Transport::WsJsonrpc);
    assert_eq!(UTXO.transport_for("https://node.example.org"), Transport::ElectrumSsl);
    assert_eq!(UTXO.transport_for("node.example.org:50002"), Transport::ElectrumSsl);
}

#[test]
fn a_search_path_splits_into_what_one_account_holds() {
    let family = SearchPath::new("m/84'/0'/{account}'/{change}/{index}", None);
    assert!(family.has_accounts());
    assert_eq!(family.branches(3), ["m/84'/0'/3'/0/{index}", "m/84'/0'/3'/1/{index}"]);

    let zcash = SearchPath::new("m/44'/133'/{account}'/{scope}/{index}", None);
    assert_eq!(
        zcash.branches(0),
        ["m/44'/133'/0'/0/{index}", "m/44'/133'/0'/1/{index}", "m/44'/133'/0'/2/{index}"]
    );

    let sole = SearchPath::new("m/44'/501'", None);
    assert!(!sole.has_accounts());
    assert_eq!(sole.branches(0), ["m/44'/501'"]);
}
