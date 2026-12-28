use std::collections::BTreeMap;

use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, ScriptKind, SecretText,
    test_util::{MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{
    Ed25519Key, Seed, generate_key, parse_path,
    test_util::{BIP84_WIF, TEST_PHRASE},
};
use jelly_ton::{ENTRY, SPEC};
use serde::Deserialize;

const PROTECTED_TON_SEED: &str = "atom trumpet engine wisdom butter embark outer brand quiz gaze moment second daughter motion vault banner auction weasel fire kid use away cry cover";

const DEFAULT: Option<ScriptKind> = Some(ScriptKind::TonV5r1);

#[derive(Deserialize)]
struct Suite {
    seed: String,
    derived: Vec<Derived>,
}

#[derive(Deserialize)]
struct Derived {
    path: String,
    secret: String,
    addresses: BTreeMap<ScriptKind, String>,
}

fn suites() -> Vec<Suite> {
    serde_json::from_str(include_str!("../vectors/addresses.json")).expect("the vectors parse")
}

#[test]
fn derived_keys_match_the_published_addresses_and_secrets_at_the_default_path() {
    for suite in suites() {
        let seed = Seed::from_boxed(hex::decode(&suite.seed).unwrap().try_into().unwrap());
        for row in &suite.derived {
            let material =
                seed.key_material_at(SPEC.key_kind, &parse_path(&row.path).unwrap()).unwrap();
            assert_eq!(material.kind(), KeyKind::Ed25519Seed);
            material.with_bytes(|bytes| assert_eq!(bytes.len(), 32));
            assert!(format!("{material:?}").contains("redacted"));
            for (script, address) in &row.addresses {
                assert_eq!(ENTRY.address(&material, Some(*script)).unwrap(), *address, "{script}");
            }
            assert_eq!(ENTRY.export_key(&material).unwrap().as_str(), row.secret, "{}", row.path);
            assert_eq!(SPEC.default_path.replace("{index}", "0"), row.path);
        }
    }
}

#[test]
fn both_searches_look_for_v5r1_and_v4r2_first_and_then_for_every_other_version() {
    let searched: Vec<ScriptKind> =
        SPEC.search_paths.iter().map(|path| path.script.unwrap()).collect();
    assert_eq!(searched, SPEC.script_kinds);
    assert_eq!(searched[..2], [ScriptKind::TonV5r1, ScriptKind::TonV4r2]);
    assert!(SPEC.search_paths.iter().all(|path| path.template == SPEC.default_path));
}

/// `MyTonWallet`'s first vector in `tests/fixtures/tonMnemonic.ts`.
#[test]
fn a_ton_phrase_gives_the_key_address_and_signature_another_wallet_publishes() {
    let phrase = "this solve pencil path magnet sea extra input kangaroo economy home define \
        spoil anger arctic document van display devote monitor wedding exile jewel cause";
    let imported = ENTRY.import_key(phrase, None).unwrap().material;
    assert_eq!(
        ENTRY.export_key(&imported).unwrap().as_str(),
        "e99b542a1216dc62d840855cdc0dd69b5bf86be836fe9426d7fae11f25bf0cf3"
    );
    let address = ENTRY.address(&imported, Some(ScriptKind::TonV4r2)).unwrap();
    let raw = "0:494135bb376f4e436bf295644e9a62fbd7fe3ec86c2f3d835c92af2c07790d0a";
    assert_eq!(ENTRY.token_contract(&address), ENTRY.token_contract(raw), "the same account");
    let key = Ed25519Key::try_from(&imported).unwrap();
    assert_eq!(
        hex::encode(key.public_bytes()),
        "b6b02c67c0b8daeec37a26fa6e6d653e35aef662545524f8dfacd2989ffb3d7a"
    );
    assert_eq!(
        hex::encode(key.sign(b"TON mnemonic migration test")),
        "f64dc150f6a8ae4c89159ebe25a18335574eeea76ce398bbb03e7cd8ee4791965c6cb6a1917dfdb01f20488ed3\
         b31743267e45636050accc9468289dee2b470c"
    );
}

/// tonlib-core's `test_ton_wallet_create`, whose V3R1 address `@ton/ton` gives as well.
#[test]
fn a_ton_phrase_gives_the_v3_wallets_another_library_publishes() {
    let phrase = "fancy carpet hello mandate penalty trial consider property top vicious exit \
        rebuild tragic profit urban major total month holiday sudden rib gather media vicious";
    let imported = ENTRY.import_key(phrase, None).unwrap().material;
    for (script, published) in [
        (ScriptKind::TonV3r1, "EQBiMfDMivebQb052Z6yR3jHrmwNhw1kQ5bcAUOBYsK_VPuK"),
        (ScriptKind::TonV3r2, "EQA-RswW9QONn88ziVm4UKnwXDEot5km7GEEXsfie_0TFOCO"),
    ] {
        let address = ENTRY.address(&imported, Some(script)).unwrap();
        assert_eq!(ENTRY.token_contract(&address).unwrap(), published, "the bounceable form");
    }
}

#[test]
fn an_exported_key_imports_to_the_same_address_with_or_without_a_prefix() {
    for row in suites().into_iter().flat_map(|suite| suite.derived) {
        for input in [row.secret.clone(), format!(" 0x{} ", row.secret.to_uppercase())] {
            assert_eq!(ENTRY.recognize_key(&input), Some("32-byte hex key"));
            let imported = ENTRY.import_key(&input, None).unwrap();
            assert_eq!(imported.named_script, None);
            assert_eq!(imported.material.kind(), KeyKind::Ed25519Seed);
            for (script, address) in &row.addresses {
                assert_eq!(ENTRY.address(&imported.material, Some(*script)).unwrap(), *address);
            }
            assert_eq!(ENTRY.export_key(&imported.material).unwrap().as_str(), row.secret);
        }
    }
}

#[test]
fn the_wallet_versions_are_flavors_no_path_names_and_v5r1_is_the_default() {
    assert_eq!(SPEC.resolve_script(Some(44), None).unwrap(), DEFAULT);
    assert_eq!(
        SPEC.resolve_script(Some(44), Some(ScriptKind::TonV4r2)).unwrap(),
        Some(ScriptKind::TonV4r2)
    );
    assert!(matches!(
        SPEC.resolve_script(None, Some(ScriptKind::P2wpkh)),
        Err(KeyError::ScriptUnsupported { script: ScriptKind::P2wpkh, .. })
    ));
    let material = generate_key(SPEC.key_kind).unwrap();
    ENTRY.address(&material, None).unwrap_err();
}

#[test]
fn a_ton_seed_is_named_and_imports_with_its_password() {
    assert_eq!(ENTRY.recognize_key(PROTECTED_TON_SEED), Some("TON seed"));
    let password = SecretText::new(String::from("public-test-password"));
    let imported = ENTRY.import_key(PROTECTED_TON_SEED, Some(&password)).unwrap();
    assert_eq!(imported.material.kind(), KeyKind::Ed25519Seed);
    assert_eq!(
        ENTRY.export_key(&imported.material).unwrap().as_str(),
        "dc03db4f1944a7522e2310b5f4ff366a5511e2dbd355274f829cc5c303d4cd35"
    );
    assert!(matches!(ENTRY.import_key(PROTECTED_TON_SEED, None), Err(KeyError::PasswordRequired)));
}

/// The engine names a BIP-39 phrase, so the entry only reports why it isn't a TON seed.
#[test]
fn a_seed_phrase_fails_as_a_ton_seed() {
    assert_eq!(ENTRY.recognize_key(TEST_PHRASE), None);
    assert!(matches!(
        ENTRY.import_key(TEST_PHRASE, None),
        Err(KeyError::TonSeedWordCount { got: 12 })
    ));
}

#[test]
fn text_in_no_accepted_encoding_is_an_unknown_format_and_is_not_claimed() {
    for input in ["", BIP84_WIF, &"ab".repeat(31), &"ab".repeat(65)] {
        assert!(matches!(ENTRY.import_key(input, None), Err(KeyError::UnknownFormat)), "{input}");
        assert_eq!(ENTRY.recognize_key(input), None, "{input}");
    }
}

/// `MyTonWallet` copies a key this way, and this is its first vector.
#[test]
fn bug_a_key_with_its_public_half_imports_when_the_two_match() {
    const SEED: &str = "e99b542a1216dc62d840855cdc0dd69b5bf86be836fe9426d7fae11f25bf0cf3";
    const PUBLIC: &str = "b6b02c67c0b8daeec37a26fa6e6d653e35aef662545524f8dfacd2989ffb3d7a";
    for input in [format!("{SEED}{PUBLIC}"), format!(" 0x{SEED}{PUBLIC} ").to_uppercase()] {
        assert_eq!(ENTRY.recognize_key(&input), Some("TON keypair"));
        let imported = ENTRY.import_key(&input, None).unwrap();
        assert_eq!(ENTRY.export_key(&imported.material).unwrap().as_str(), SEED);
    }

    let mismatched = format!("{SEED}{SEED}");
    let refused = ENTRY.import_key(&mismatched, None);
    assert!(matches!(refused, Err(KeyError::InvalidSecretKey)), "a mistyped or foreign half");
}

#[test]
fn a_generated_key_produces_an_address_the_codec_accepts() {
    let material = generate_key(SPEC.key_kind).unwrap();
    let address = ENTRY.address(&material, DEFAULT).unwrap();
    assert_eq!(ENTRY.validate_address(&address).unwrap().value(), address);
    assert_eq!(ENTRY.validate_address(&address).unwrap().chain(), ChainId::Ton);
    let request = format!("ton://transfer/{address}?amount=1&text=order%207");
    assert_eq!(ENTRY.validate_address(&request).unwrap().value(), address);
}

#[test]
fn a_key_of_another_curve_has_no_address_or_export() {
    let material = generate_key(KeyKind::Secp256k1).unwrap();
    assert!(matches!(ENTRY.address(&material, DEFAULT), Err(KeyError::WrongKeyKind { .. })));
    assert!(matches!(ENTRY.export_key(&material), Err(KeyError::WrongKeyKind { .. })));
}

#[test]
fn empty_and_blank_addresses_are_refused() {
    for value in ["", "   "] {
        assert_eq!(ENTRY.validate_address(value), Err(AddressError::Empty { chain: ChainId::Ton }));
    }
}

#[test]
fn a_rejected_address_or_key_never_appears_in_its_error() {
    let refused = ENTRY.validate_address(MARKER_PHRASE).unwrap_err();
    assert_redacted("validate_address", MARKER_PHRASE, &refused);
    let refused = ENTRY.import_key(MARKER_PHRASE, None).unwrap_err();
    assert_redacted("import_key", MARKER_PHRASE, &refused);
}
