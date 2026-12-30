use jelly_core::{
    Address, AddressError, Amount, ChainId, KeyError, KeyKind, KeyMaterial, PaymentRequest,
    test_util::{MARKER, MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{PathTemplate, Seed, wif_encode};
use jelly_monero::{ENTRY, MoneroAccount, SPEC};
use zeroize::Zeroizing;

use crate::common::hd_account;

const CHAIN: ChainId = ChainId::Monero;
const MONERO: &str = "44cWztNFdAqNnycvZbUoj44vsbAEmKnx9aNgkjHdjtMsBrSeKiY8J4s2raH7EMawA2Fwo9utaRTV7Aw8EcTMNMxhH4YtKdH";

/// monero's `tests/functional_tests/integrated_address.py`.
const INTEGRATED: &str = "4CMe2PUhs4J4886T7196doS9GPMzexD9gXpsZJDwVjeRVdFCSoHnv7KPbBeGpzJBzHRCAs9UxqeoyFQMYbqSWYTfSbLRB61BQVATzerHGj";

#[test]
fn the_default_path_puts_the_index_in_the_account() {
    assert_eq!(
        PathTemplate::parse(SPEC.default_path).path_at(1).unwrap().to_string(),
        "44'/128'/1'"
    );
}

/// From trezor-firmware's `tests/device_tests/monero/test_getaddress.py`.
///
/// The seed is that of the phrase it loads, `alcohol woman abuse ... aisle`.
#[test]
fn the_seed_phrase_opens_the_accounts_a_trezor_opens() {
    const SEED: &str = "1ebf38d0b1fc10ac12059141276c1b8b7a410ba43d04bbe9f3a371d884a304400b6a39fda34e5b282a3717663fb337954df3dadf802a4cba3d008d5e2988f70a";
    let seed: [u8; Seed::LEN] = hex::decode(SEED).unwrap().try_into().unwrap();
    let seed = Seed::from_boxed(Box::new(seed));
    for (index, address) in [
        "4Ahp23WfMrMFK3wYL2hLWQFGt87ZTeRkufS6JoQZu6MEFDokAQeGWmu9MA3GFq1yVLSJQbKJqVAn9F9DLYGpRzRAEXqAXKM",
        "44iAazhoAkv5a5RqLNVyh82a1n3ceNggmN4Ho7bUBJ14WkEVR8uFTe9f7v5rNnJ2kEbVXxfXiRzsD5Jtc6NvBi4D6WNHPie",
        "47ejhmbZ4wHUhXaqA4b7PN667oPMkokf4ZkNdWrMSPy9TNaLVr7vLqVUQHh2MnmaAEiyrvLsX8xUf99q3j1iAeMV8YvSFcH",
    ]
    .into_iter()
    .enumerate()
    {
        let path = PathTemplate::parse(SPEC.default_path)
            .path_at(u32::try_from(index).unwrap())
            .unwrap();
        let account = seed.key_material_at(SPEC.key_kind, &path).unwrap();
        assert_eq!(ENTRY.address(&account, None).unwrap(), address, "account {index}");
    }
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
        format!("monero:{MONERO}?tx_payment_id="),
        format!("monero:{MONERO}?tx_payment_id={}", "0".repeat(64)),
        format!("monero:{INTEGRATED}?tx_payment_id=1234567890123456"),
        String::from("monero:?tx_amount=1"),
        String::from("monero:"),
    ] {
        assert_eq!(ENTRY.validate_address(&value), Err(unsupported), "{value}");
    }
    // From monero's `tests/unit_tests/uri.cpp`.
    let duplicate = format!("monero:{MONERO}?tx_amount=1&tx_amount=1");
    assert_eq!(ENTRY.validate_address(&duplicate), Err(unsupported));
    for query in ["tx_amount=", "tx_amount=-1", "tx_amount=alphanumeric", "tx_amount"] {
        assert_eq!(
            ENTRY.payment_request(&format!("monero:{MONERO}?{query}")),
            Err(AddressError::RequestedAmount { chain: CHAIN }),
            "{query}"
        );
    }
    let unknown = format!("monero:{MONERO}?tx_amount=1&unknown=1&tx_description=desc&foo=bar");
    let amount = Some(Amount::from_base_units(1_000_000_000_000));
    assert_eq!(ENTRY.payment_request(&unknown), Ok(PaymentRequest::to(MONERO).of_coin(amount)));
    for value in [
        "",
        "   ",
        "not an address",
        &format!("bitcoin:{MONERO}"),
        "monero:44444",
        "monero:tx_amount=10",
        &format!("monero:{MONERO}&"),
        &format!("monero:{MONERO}&amount=1"),
        &format!("monero:{MONERO}&tx_amount=10"),
    ] {
        ENTRY.validate_address(value).unwrap_err();
    }
}

/// Addresses from monero's `tests/functional_tests/validate_address.py`.
#[test]
fn an_address_of_another_network_and_a_mistyped_one_are_refused_by_name() {
    for value in [
        "9ujeXrjzf7bfeK3KZdCqnYaMwZVFuXemPU8Ubw335rj2FN1CdMiWNyFV3ksEfMFvRp9L9qum5UxkP5rN9aLcPxbH1au4WAB",
        "53teqCAESLxeJ1REzGMAat1ZeHvuajvDiXqboEocPaDRRmqWoVPzy46GLo866qRFjbNhfkNckyhST3WEvBviDwpUDd7DSzB",
        "BdKg9udkvckC5T58a8Nmtb6BNsgRAxs7uA2D49sWNNX5HPW5Us6Wxu8QMXrnSx3xPBQQ2iu9kwEcRGAoiz6EPmcZKbF62GS",
        "7A1Hr63MfgUa8pkWxueD5xBqhQczkusYiCMYMnJGcGmuQxa7aDBxN1G7iCuLCNB3VPeb2TW7U9FdxB27xKkWKfJ8VhUZthF",
        "5K8mwfjumVseCcQEjNbf59Um6R9NfVUNkHTLhhPCmNvgDLVS88YW5tScnm83rw9mfgYtchtDDTW5jEfMhygi27j1QYphX38hg6m4VMtN29",
        "54wMVm1Wxxj5ecLLmkNJGi7azgSptEq8ki7TFiat1TfLfdDQ1tQ7ZYa3cRh7X2uRwvLDjddWh97ajeyhR2seKSECQbVpqZb",
        "9vGruAkpbij5ecLLmkNJGi7azgSptEq8ki7TFiat1TfLfdDQ1tQ7ZYa3cRh7X2uRwvLDjddWh97ajeyhR2seKSECQdjGqs1",
    ] {
        let wrong_network = Err(AddressError::WrongNetwork { chain: CHAIN });
        assert_eq!(ENTRY.validate_address(value), wrong_network, "{value}");
        assert_eq!(ENTRY.validate_address(&format!("monero:{value}")), wrong_network, "{value}");
    }
    for value in [
        "42ey1afDFnn4886T7196doS9GPMzexD9gXpsZJDwVjeRVdFCSoHnv7KPbBeGpzJBzHRCAs9UxqeoyFQMYbqSWYTfJJQAWD9",
        "42ey",
        "a",
        "@",
    ] {
        let mistyped = Err(AddressError::Checksum { chain: CHAIN });
        assert_eq!(ENTRY.validate_address(value), mistyped, "{value}");
        assert_eq!(ENTRY.validate_address(&format!("monero:{value}")), mistyped, "{value}");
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
            "an identity spend key",
            "41fJjQDhryD111111111111111111111111111111111147DAPMgNYK5ecLLmkNJGi7azgSptEq8ki7TFiat1TfLT2EDYt4",
        ),
        (
            "a spend key with torsion",
            "47Y1THZpgnNfAusDssuNDhdEXX7pk2qMf2i4wr4kGCq55LTWAQXzuhY3cRh7X2uRwvLDjddWh97ajeyhR2seKSECQcbPD6h",
        ),
        (
            "a spend key plus the point of order two",
            "49cMrd1AkMDghQ77Yd8ZrcJgFpCeyKTLjCzeeGRgmvqzF5EgEa3t1qKPbBeGpzJBzHRCAs9UxqeoyFQMYbqSWYTfJKse5RQ",
        ),
        (
            "another identity view key",
            "42ey1afDFnn4886T7196doS9GPMzexD9gXpsZJDwVjeRVbxDruWAtuM11111111111111111111111111111111117FnMYB",
        ),
    ] {
        assert_eq!(
            ENTRY.validate_address(value).map(Address::into_value),
            Err(AddressError::Invalid { chain: CHAIN }),
            "{case}"
        );
    }
}

/// Heights and timestamps of mainnet blocks.
#[test]
fn a_block_is_within_the_heights_estimated_for_its_time() {
    for (height, unix_secs) in [
        (1_220_516, 1_484_030_329),
        (1_600_000, 1_529_603_343),
        (2_000_000, 1_577_680_194),
        (2_500_000, 1_637_720_692),
        (3_000_000, 1_697_813_342),
        (3_500_000, 1_757_868_614),
        (3_837_000, 1_798_363_327),
    ] {
        let range = ENTRY.height_range_at(unix_secs).unwrap();
        assert!(range.contains(&height), "block {height} in {range:?}");
        assert!(range.start() + 70_000 > height, "{range:?} starts long before {height}");
    }
}
