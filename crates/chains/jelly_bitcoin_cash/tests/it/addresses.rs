use jelly_bitcoin_cash::{ENTRY, SPEC};
use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, ScriptKind, test_util::key_material_of,
};
use jelly_utxo::test_util::address_at;
use serde::Deserialize;

use crate::common::vectors;

/// Ends in `b`, which base32 lacks.
const OUTSIDE_ALPHABET: &str = "bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekgb";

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
fn each_derived_vector_path_gives_its_recorded_address() {
    let suite = vectors();
    assert_eq!(suite.derived.len(), 4);
    for row in &suite.derived {
        assert_eq!(address_at(ENTRY, &row.path, row.script).unwrap(), row.address, "{}", row.path);
    }
}

#[test]
fn each_raw_vector_key_gives_its_recorded_address() {
    for row in &vectors().raw {
        let key = key_material_of(KeyKind::Secp256k1, hex::decode(&row.secret).unwrap());
        assert_eq!(ENTRY.address(&key, row.script).unwrap(), row.address);
    }
}

#[test]
fn each_script_vector_gives_its_recorded_script_and_kind() {
    let suite = vectors();
    assert_eq!(suite.scripts.len(), 8);
    let codec = ENTRY.codec();
    assert_eq!(codec.chain(), ChainId::BitcoinCash);
    for row in &suite.scripts {
        assert_eq!(
            hex::encode(codec.script_pubkey(&row.address).unwrap()),
            row.script_pubkey,
            "{}",
            row.address
        );
        assert_eq!(codec.script_kind(&row.address), row.script_kind, "{}", row.address);
        assert_eq!(ENTRY.validate_address(&row.address).unwrap().value(), row.address);
    }
}

#[test]
fn valid_addresses_canonicalise_to_themselves() {
    for case in &vectors().valid {
        let address = ENTRY.validate_address(case).unwrap();
        assert_eq!(address.value(), case);
        assert_eq!(address.chain(), ChainId::BitcoinCash);
        let padded = format!("  {case}  ");
        assert_eq!(ENTRY.validate_address(&padded).unwrap().value(), case);
    }
}

#[test]
fn invalid_addresses_are_refused() {
    for case in &vectors().invalid {
        assert!(ENTRY.validate_address(&case.address).is_err(), "{}: {}", case.address, case.why);
    }
    ENTRY.validate_address("").unwrap_err();
    ENTRY.validate_address("   ").unwrap_err();
}

#[test]
fn the_codec_reports_the_flavor_a_path_derived() {
    for text in ["m/44'/145'/0'/0/0", "m/44'/0'/0'/0/0"] {
        let address = address_at(ENTRY, text, None).unwrap();
        assert_eq!(ENTRY.codec().script_kind(&address), Some(ScriptKind::P2pkh), "{text}");
        assert!(!ENTRY.codec().script_pubkey(&address).unwrap().is_empty());
    }
}

#[test]
fn a_legacy_address_pays_the_script_of_its_published_cashaddr_translation() {
    let file: Translations = serde_json::from_str(CASHADDR_JSON).unwrap();
    assert_eq!(file.legacy.len(), 6);
    let codec = ENTRY.codec();
    for row in &file.legacy {
        let script_pubkey = codec.script_pubkey(&row.legacy).unwrap();
        assert_eq!(script_pubkey, codec.script_pubkey(&row.cashaddr).unwrap(), "{}", row.legacy);
        assert_eq!(
            codec.address_of(&script_pubkey).as_deref(),
            Some(row.cashaddr.as_str()),
            "{}",
            row.legacy
        );
    }
}

#[test]
fn p2pkh_is_the_only_flavor() {
    assert_eq!(SPEC.default_script, Some(ScriptKind::P2pkh));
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
    for case in &vectors().uris.accepted {
        assert_eq!(
            ENTRY.validate_address(&case.uri).unwrap().value(),
            case.address,
            "{}",
            case.uri
        );
    }
    let legacy = "1BpEi6DfDAUFd7GtittLSdBeYJvcoaVggu";
    assert_eq!(
        ENTRY.validate_address(&format!("bitcoincash:{legacy}?amount=1")).unwrap().value(),
        legacy
    );
}

#[test]
fn payment_uris_refuse_what_jelly_cannot_send() {
    for case in &vectors().uris.unsupported {
        assert_eq!(
            ENTRY.validate_address(&case.uri),
            Err(AddressError::UnsupportedRequest { chain: ChainId::BitcoinCash }),
            "{}: {}",
            case.uri,
            case.why
        );
    }
}

/// The scheme stays on as the `CashAddr` prefix, so positions count from the user's text.
#[test]
fn a_reported_position_counts_from_the_users_text() {
    let malformed = Err(AddressError::Malformed { chain: ChainId::BitcoinCash, position: 53 });
    assert_eq!(ENTRY.validate_address(OUTSIDE_ALPHABET), malformed);
    assert_eq!(ENTRY.validate_address(&format!("{OUTSIDE_ALPHABET}?amount=1")), malformed);
}

#[test]
fn bug_a_legacy_address_of_a_32_byte_script_hash_pays_its_script() {
    // The mainnet P2SH32 row of Bitcoin Cash Node's `key_io_valid.json`.
    let legacy = "Brc3AngqMnEgM3xi4ANgu1coWvSRwgXvK3uMxidgWALk72ihur";
    let script = "aa209597d6599cfcec094a56d68a262f351e1377bd3015f946daf11053301e6501c087";
    assert_eq!(
        ENTRY.codec().script_pubkey(legacy).map(hex::encode).as_deref(),
        Ok(script),
        "a script hash address with a 32-byte hash pays P2SH32, as in Bitcoin Cash Node"
    );
}

#[test]
fn bug_an_address_without_its_prefix_names_the_character_outside_the_alphabet() {
    let (_, payload) = OUTSIDE_ALPHABET.split_once(':').unwrap();
    assert_eq!(
        ENTRY.validate_address(payload),
        Err(AddressError::Malformed { chain: ChainId::BitcoinCash, position: payload.len() - 1 }),
        "only the last character is outside the CashAddr alphabet, so its position is the one named"
    );
}
