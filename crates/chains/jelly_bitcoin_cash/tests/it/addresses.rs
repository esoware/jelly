use std::sync::mpsc;
use std::thread;
use std::time::Duration;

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
fn a_legacy_key_hash_pays_the_script_of_its_cashaddr_and_a_script_hash_is_refused() {
    let file: Translations = serde_json::from_str(CASHADDR_JSON).unwrap();
    assert_eq!(file.legacy.len(), 6);
    let (script_hashes, legacy): (Vec<&Translation>, Vec<&Translation>) =
        file.legacy.iter().partition(|row| row.legacy.starts_with('3'));
    assert_eq!((script_hashes.len(), legacy.len()), (3, 3));
    for row in script_hashes {
        // Most of these are Bitcoin addresses that wrap segwit.
        for spelling in [row.legacy.clone(), format!("bitcoincash:{}?amount=1", row.legacy)] {
            let refused = ENTRY.validate_address(&spelling).unwrap_err();
            assert!(matches!(refused, AddressError::Refused { .. }), "{spelling}: {refused}");
            assert!(refused.to_string().contains("bitcoincash: address"), "{refused}");
        }
        ENTRY.validate_address(&row.cashaddr).expect("the form to ask for");
    }
    for row in legacy {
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
fn bug_a_wrong_character_is_called_out_without_a_position() {
    let (_, payload) = OUTSIDE_ALPHABET.split_once(':').unwrap();
    for input in [OUTSIDE_ALPHABET, payload, &format!("{OUTSIDE_ALPHABET}?amount=1")] {
        assert_eq!(
            ENTRY.validate_address(input).unwrap_err().to_string(),
            "The Bitcoin Cash address has an invalid character. Check the address.",
            "{input}"
        );
    }
}

#[test]
fn a_mix_of_cases_is_refused_inside_the_payload_and_ignored_in_the_scheme() {
    let payload = "qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a";
    let canonical = format!("bitcoincash:{payload}");
    for scheme in ["", "bitcoincash:", "BITCOINCASH:", "Bitcoincash:"] {
        for payload in [payload.to_owned(), payload.to_uppercase()] {
            let read = ENTRY.validate_address(&format!("{scheme}{payload}"));
            assert_eq!(read.unwrap().value(), canonical, "{scheme}{payload}");
        }
        let mixed = format!("{scheme}{}A", &payload[..payload.len() - 1]);
        let refused = ENTRY.validate_address(&mixed).unwrap_err().to_string();
        assert!(refused.contains("invalid character"), "{mixed}: {refused}");
    }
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
fn an_address_of_a_chain_with_segwit_is_named_as_another_networks() {
    for address in [
        "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
        "ltc1qjmxnz78nmc8nq77wuxh25n2es7rzm5c2rkk4wh",
        "LUWPbpM43E2p7ZSh8cyTBEkvpHmr3cB8Ez",
    ] {
        assert_eq!(
            ENTRY.validate_address(address),
            Err(AddressError::WrongNetwork { chain: ChainId::BitcoinCash }),
            "{address}"
        );
    }
}

/// A `z` would take the `CashAddr` path, which reads any length in one pass.
#[test]
fn bug_text_far_longer_than_an_address_is_refused_without_decoding_it() {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || sender.send(ENTRY.validate_address(&"1".repeat(4_000_000)).is_err()));
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "the time to decode base58 grows with the square of its length"
    );
}
