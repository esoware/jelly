use jelly_bitcoin_cash::ENTRY;
use jelly_core::{AddressError, ChainId, KeyError, ScriptKind};
use jelly_utxo::test_util::{address_at, assert_address_vectors};
use serde::Deserialize;

/// Ends in `b`, which base32 lacks.
const OUTSIDE_ALPHABET: &str = "bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekgb";

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");
const CASHADDR_JSON: &str = include_str!("../vectors/cashaddr.json");

#[derive(Deserialize)]
struct Translations {
    legacy: Vec<Translation>,
}

#[derive(Deserialize)]
struct Translation {
    legacy: String,
    cashaddr: String,
}

#[test]
fn each_address_vector_gives_its_recorded_result() {
    assert_address_vectors(ENTRY, VECTORS_JSON, 4, 7);
}

#[test]
fn a_legacy_address_pays_the_script_of_its_published_cashaddr_translation() {
    let file: Translations = serde_json::from_str(CASHADDR_JSON).unwrap();
    assert_eq!(file.legacy.len(), 6);
    for row in &file.legacy {
        if row.legacy.starts_with('3') {
            // Most of these are Bitcoin addresses that wrap segwit.
            let refused = ENTRY.validate_address(&row.legacy).unwrap_err();
            assert!(refused.to_string().contains("bitcoincash: address"), "{refused}");
            continue;
        }
        let script_pubkey = ENTRY.script_pubkey(&row.legacy).unwrap();
        assert_eq!(script_pubkey, ENTRY.script_pubkey(&row.cashaddr).unwrap(), "{}", row.legacy);
        assert_eq!(
            ENTRY.address_of(&script_pubkey).as_deref(),
            Some(row.cashaddr.as_str()),
            "{}",
            row.legacy
        );
    }
}

#[test]
fn p2pkh_is_the_only_flavor() {
    assert!(matches!(
        address_at(ENTRY, "m/84'/145'/0'/0/0", None),
        Err(KeyError::ScriptUnsupported {
            chain: ChainId::BitcoinCash,
            script: ScriptKind::P2wpkh
        })
    ));
}

#[test]
fn payment_uris_yield_the_address_they_pay() {
    let legacy = "1BpEi6DfDAUFd7GtittLSdBeYJvcoaVggu";
    assert_eq!(
        ENTRY.validate_address(&format!("bitcoincash:{legacy}?amount=1")).unwrap().value(),
        legacy
    );
}

#[test]
fn a_mix_of_cases_is_refused_inside_the_payload_and_ignored_in_the_scheme() {
    let payload = "qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a";
    let malformed = Err(AddressError::Malformed { chain: ChainId::BitcoinCash });
    for scheme in ["", "bitcoincash:", "BITCOINCASH:", "Bitcoincash:"] {
        for payload in [payload.to_owned(), payload.to_uppercase()] {
            let read = ENTRY.validate_address(&format!("{scheme}{payload}"));
            assert_eq!(read.unwrap().value(), format!("bitcoincash:{}", payload.to_lowercase()));
        }
        let mixed = format!("{scheme}{}A", &payload[..payload.len() - 1]);
        assert_eq!(ENTRY.validate_address(&mixed), malformed, "{mixed}");
    }
    assert_eq!(ENTRY.validate_address(&format!("{OUTSIDE_ALPHABET}?amount=1")), malformed);
}

#[test]
fn bug_a_legacy_address_of_a_32_byte_script_hash_pays_its_script() {
    // The mainnet P2SH32 row of Bitcoin Cash Node's `key_io_valid.json`.
    let legacy = "Brc3AngqMnEgM3xi4ANgu1coWvSRwgXvK3uMxidgWALk72ihur";
    let script = "aa209597d6599cfcec094a56d68a262f351e1377bd3015f946daf11053301e6501c087";
    assert_eq!(
        ENTRY.script_pubkey(legacy).map(hex::encode).as_deref(),
        Some(script),
        "a script hash address with a 32-byte hash pays P2SH32, as in Bitcoin Cash Node"
    );
}

#[test]
fn bug_an_address_without_its_prefix_with_a_character_outside_the_alphabet_is_malformed() {
    let (_, payload) = OUTSIDE_ALPHABET.split_once(':').unwrap();
    assert_eq!(
        ENTRY.validate_address(payload),
        Err(AddressError::Malformed { chain: ChainId::BitcoinCash })
    );
}
