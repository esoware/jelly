use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, KeyMaterial,
    test_util::{MARKER, MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{PathTemplate, wif_encode};
use jelly_monero::{ENTRY, MoneroAccount, SPEC};
use zeroize::Zeroizing;

use crate::common::hd_account;

const CHAIN: ChainId = ChainId::Monero;
const MONERO: &str = "44cWztNFdAqNnycvZbUoj44vsbAEmKnx9aNgkjHdjtMsBrSeKiY8J4s2raH7EMawA2Fwo9utaRTV7Aw8EcTMNMxhH4YtKdH";

#[test]
fn the_default_path_puts_the_index_in_the_account() {
    assert_eq!(
        PathTemplate::parse(SPEC.default_path).path_at(1).unwrap().to_string(),
        "44'/128'/1'"
    );
}

/// The scanner watches only the wallet's own account, so recognizing a pasted key would
/// steer the user toward a chain that can't import it.
#[test]
fn monero_reads_and_recognizes_no_key() {
    let account = hd_account(0);
    let hex_key = account.with_bytes(|bytes| hex::encode(bytes));
    let words = ENTRY.account_seed_words(&account).unwrap();
    let wif = wif_encode(&[7; 32], 0x80);
    for input in [hex_key.as_str(), words.as_str(), wif.as_str(), MARKER, ""] {
        assert!(matches!(ENTRY.import_key(input, None), Err(KeyError::UnknownFormat)), "{input:?}");
        assert_eq!(ENTRY.recognize_key(input), None, "{input:?}");
    }
}

#[test]
fn an_entry_renders_the_subaddresses_the_account_scans_for() {
    let account = hd_account(0);
    let scanned = MoneroAccount::try_from(&account).unwrap();
    assert_ne!(
        ENTRY.address(&account, None).unwrap(),
        ENTRY.address(&hd_account(1), None).unwrap()
    );
    for (major, minor) in [(0u32, 0u32), (0, 1), (1, 0), (2, 5)] {
        let address = ENTRY.subaddress(&account, major, minor).unwrap();
        assert_eq!(address, scanned.address(major, minor));
        assert_eq!(ENTRY.validate_address(&address).unwrap().value(), address);
    }
    assert!(ENTRY.export_key(&account).is_err(), "no address has a key that restores it");
}

#[test]
fn a_monero_address_has_no_script_pubkey() {
    let address = ENTRY.address(&hd_account(0), None).unwrap();
    assert_eq!(ENTRY.script_pubkey(&address), None);
}

#[test]
fn payment_uris_yield_the_address_they_pay() {
    for value in [
        format!("monero:{MONERO}?tx_amount=1&recipient_name=Shop"),
        format!("MONERO://{MONERO}"),
        format!("  {MONERO}\n"),
        String::from(MONERO),
    ] {
        assert_eq!(ENTRY.validate_address(&value).unwrap().value(), MONERO, "{value}");
    }
}

#[test]
fn payment_uris_refuse_what_jelly_cannot_send() {
    let unsupported = AddressError::UnsupportedRequest { chain: CHAIN };
    for value in [
        format!("monero:{MONERO}?tx_payment_id=0123456789abcdef"),
        format!("monero:{MONERO}?tx_amount=1&tx_payment_id=0123456789abcdef"),
        format!("monero:{MONERO}?tx_payment%5Fid=0123456789abcdef"),
        String::from("monero:?tx_amount=1"),
    ] {
        assert_eq!(ENTRY.validate_address(&value), Err(unsupported), "{value}");
    }
    for value in ["", "   ", "not an address", &format!("bitcoin:{MONERO}")] {
        ENTRY.validate_address(value).unwrap_err();
    }
}

#[test]
fn key_material_of_another_kind_is_refused() {
    let other = KeyMaterial::new(KeyKind::Secp256k1, Zeroizing::new(vec![7; 32]));
    let wrong_kind = |result: Result<_, KeyError>| {
        matches!(result, Err(KeyError::WrongKeyKind { got: KeyKind::Secp256k1 }))
    };
    assert!(wrong_kind(ENTRY.address(&other, None).map(drop)));
    assert!(wrong_kind(ENTRY.subaddress(&other, 0, 1).map(drop)));
    assert!(wrong_kind(ENTRY.account_seed_words(&other).map(drop)));
}

#[test]
fn a_rejected_address_never_appears_in_its_error() {
    let seed = format!("{MARKER_PHRASE} qqqqsecret");
    for input in [MARKER, MARKER_PHRASE, seed.as_str()] {
        let refused = ENTRY.validate_address(input).unwrap_err();
        assert_redacted("validate_address", input, &KeyError::from(refused));
    }
}

/// Each has a valid checksum and shares its other key with a real address.
#[test]
fn bug_an_address_whose_keys_would_burn_or_reveal_a_payment_is_refused() {
    for (case, value) in [
        (
            "an identity view key",
            "44jKQv6ZKMd5ecLLmkNJGi7azgSptEq8ki7TFiat1TfLfUKugXpGmgs11111111111111111111111111111111114qe2Ke",
        ),
        (
            "a spend key with torsion",
            "47Y1THZpgnNfAusDssuNDhdEXX7pk2qMf2i4wr4kGCq55LTWAQXzuhY3cRh7X2uRwvLDjddWh97ajeyhR2seKSECQcbPD6h",
        ),
    ] {
        let refused = ENTRY.validate_address(value).expect_err(case);
        assert_eq!(refused, AddressError::Invalid { chain: CHAIN }, "{case}");
    }
}

/// Heights and timestamps of mainnet blocks.
#[test]
fn a_block_is_within_the_heights_estimated_for_its_time() {
    for (height, unix_secs) in
        [(1_600_000, 1_529_603_343), (2_500_000, 1_637_720_692), (3_837_000, 1_798_363_327)]
    {
        let range = ENTRY.height_range_at(unix_secs).unwrap();
        assert!(range.contains(&height), "block {height} in {range:?}");
        assert!(range.start() + 70_000 > height, "{range:?} starts long before {height}");
    }
}
