use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind,
    test_util::{MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{Seed, generate_key, parse_path, test_util::BIP84_WIF};
use jelly_xrp::{ENTRY, SPEC};
use serde::Deserialize;

#[derive(Deserialize)]
struct Vectors {
    seed: String,
    derived: Vec<Derived>,
}

#[derive(Deserialize)]
struct Derived {
    path: String,
    secret: String,
    address: String,
}

fn vectors() -> Vec<Vectors> {
    serde_json::from_str(include_str!("../vectors/addresses.json")).expect("the vectors parse")
}

#[test]
fn derived_keys_match_the_published_addresses_and_secrets_at_the_default_path() {
    for suite in vectors() {
        let seed = Seed::from_boxed(hex::decode(&suite.seed).unwrap().try_into().unwrap());
        for row in &suite.derived {
            let material =
                seed.key_material_at(SPEC.key_kind, &parse_path(&row.path).unwrap()).unwrap();
            assert_eq!(ENTRY.address(&material, None).unwrap(), row.address, "{}", row.path);
            assert_eq!(ENTRY.export_key(&material).unwrap().as_str(), row.secret, "{}", row.path);
        }
        assert_eq!(SPEC.default_path.replace("{index}", "0"), suite.derived[0].path);
    }
}

#[derive(Deserialize)]
struct XAddresses {
    published: Vec<XAddress>,
    malformed: Malformed,
}

#[derive(Deserialize)]
struct XAddress {
    classic: String,
    tag: Option<u32>,
    mainnet: String,
    testnet: Option<String>,
}

#[derive(Deserialize)]
struct Malformed {
    hidden_tag: String,
    tag_of_64_bits: String,
    prefix: String,
    checksum: String,
}

#[test]
fn x_addresses_carry_the_account_and_tag_other_wallets_read_in_them() {
    let XAddresses { published, malformed } =
        serde_json::from_str(include_str!("../vectors/x_addresses.json")).unwrap();
    assert_eq!(published.len(), 25);
    for row in &published {
        let request = match row.tag {
            Some(tag) => format!("xrpl:{}?dt={tag}", row.classic),
            None => row.classic.clone(),
        };
        let canonical = if row.tag.is_some() { &row.mainnet } else { &row.classic };
        for spelling in [&request, &row.mainnet] {
            let address = ENTRY.validate_address(spelling).unwrap();
            assert_eq!(address.value(), canonical, "{spelling}");
        }
        if let Some(testnet) = &row.testnet {
            let wrong_network = AddressError::WrongNetwork { chain: ChainId::Xrp };
            assert_eq!(ENTRY.validate_address(testnet), Err(wrong_network), "{testnet}");
        }
    }
    let invalid = AddressError::Invalid { chain: ChainId::Xrp };
    let checksum = AddressError::Checksum { chain: ChainId::Xrp };
    for (value, refusal) in [
        (malformed.hidden_tag, invalid),
        (malformed.tag_of_64_bits, invalid),
        (malformed.prefix, invalid),
        (malformed.checksum, checksum),
    ] {
        assert_eq!(ENTRY.validate_address(&value), Err(refusal), "{value}");
    }
}

#[test]
fn an_exported_key_imports_to_the_same_address_with_or_without_a_prefix() {
    for row in vectors().into_iter().flat_map(|suite| suite.derived) {
        for input in [row.secret.clone(), format!(" 0x{} ", row.secret.to_uppercase())] {
            assert_eq!(ENTRY.recognize_key(&input), Some("32-byte hex key"));
            let imported = ENTRY.import_key(&input, None).unwrap();
            assert_eq!(imported.named_script, None);
            assert_eq!(imported.material.kind(), KeyKind::Secp256k1);
            assert_eq!(ENTRY.address(&imported.material, None).unwrap(), row.address);
            assert_eq!(ENTRY.export_key(&imported.material).unwrap().as_str(), row.secret);
        }
    }
}

/// `ripple-keypairs`' `test/fixtures/api.json`.
const SEED: &str = "sp5fghtJtpUorTwvof1NpDXAzNwf5";
const SEED_KEY: &str = "00D78B9735C3F26501C7337B8A5727FD53A6EFDBC6AA55984F098488561F985E23";
const SEED_ADDRESS: &str = "rU6K7V3Po4snVhBBaU29sesqs2qTQJWDw1";
const ED25519_SEED: &str = "sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r";
const ED25519_KEY: &str = "EDB4C4E046826BD26190D09715FC31F4E6A728204EADD112905B08B14B7F15C4F3";
/// `secret-numbers`' `test/api.test.ts`, with the family seed it gives for them.
const NUMBERS: &str = "084677 005323 580272 282388 626800 105300 560913 071783";
const NUMBERS_SEED: &str = "sswpWwri7Y11dNCSmXdphgcoPZk3y";
const NUMBERS_KEY: &str = "005122B2127B4635FEE7D242FA6EC9B02B611C04494D0D7D49764374D90C8BC8D3";
const NUMBERS_ADDRESS: &str = "rfqJsRLLmr7wdWnEzW1mP6AVaPSdzmso9Z";

#[test]
fn bug_the_secrets_xrp_wallets_give_out_open_the_accounts_they_publish() {
    let grouped = NUMBERS.replace(' ', "-");
    let run_together = NUMBERS.replace(' ', "");
    for (input, format, key, address) in [
        (SEED, "XRP family seed", SEED_KEY, SEED_ADDRESS),
        (SEED_KEY, "XRP private key", SEED_KEY, SEED_ADDRESS),
        (NUMBERS_SEED, "XRP family seed", NUMBERS_KEY, NUMBERS_ADDRESS),
        (NUMBERS, "set of XRP secret numbers", NUMBERS_KEY, NUMBERS_ADDRESS),
        (&grouped, "set of XRP secret numbers", NUMBERS_KEY, NUMBERS_ADDRESS),
        (&run_together, "set of XRP secret numbers", NUMBERS_KEY, NUMBERS_ADDRESS),
        (NUMBERS_KEY, "XRP private key", NUMBERS_KEY, NUMBERS_ADDRESS),
    ] {
        let input = format!(" {input}\n");
        assert_eq!(ENTRY.recognize_key(&input), Some(format));
        let imported = ENTRY.import_key(&input, None).unwrap().material;
        assert_eq!(imported.kind(), KeyKind::Secp256k1);
        assert_eq!(ENTRY.address(&imported, None).unwrap(), address, "{input}");
        let exported = ENTRY.export_key(&imported).unwrap();
        assert_eq!(exported.to_uppercase(), key[2..], "an export is an ordinary key");
    }
}

#[test]
fn an_ed25519_secret_is_refused_by_name_and_never_read_as_another_account() {
    for (input, format) in
        [(ED25519_SEED, "XRP family seed"), (ED25519_KEY, "XRP Ed25519 private key")]
    {
        assert_eq!(ENTRY.recognize_key(input), Some(format));
        let refused = ENTRY.import_key(input, None).unwrap_err();
        assert!(
            matches!(refused, KeyError::Ed25519Unsupported { chain: ChainId::Xrp }),
            "{refused:?}"
        );
    }
}

#[test]
fn a_mistyped_secret_is_refused_without_quoting_it() {
    // The last is out of range, though its check digit fits.
    for input in [
        "sp5fghtJtpUorTwvof1NpDXAzNwf6",
        "sEdSKaCy2JT7JaM7v95H9SxkhP9wS2s",
        "084677 005324 580272 282388 626800 105300 560913 071783",
        "084677 005323 580272 626800 282388 105300 560913 071783",
        "999990 005323 580272 282388 626800 105300 560913 071783",
    ] {
        let refused = ENTRY.import_key(input, None).unwrap_err();
        assert!(matches!(refused, KeyError::SecretChecksum), "{input}: {refused:?}");
        assert_redacted("import_key", input, &refused);
    }
    // One digit short, another prefix of 33 bytes, and an address.
    for input in [&NUMBERS[1..], &SEED_KEY.replacen("00", "03", 1), SEED_ADDRESS] {
        assert_eq!(ENTRY.recognize_key(input), None);
        assert!(matches!(ENTRY.import_key(input, None), Err(KeyError::UnknownFormat)), "{input}");
    }
}

#[test]
fn text_in_no_accepted_encoding_is_an_unknown_format_and_is_not_claimed() {
    for input in ["", BIP84_WIF, &"ab".repeat(31), &"ab".repeat(64), MARKER_PHRASE] {
        assert!(matches!(ENTRY.import_key(input, None), Err(KeyError::UnknownFormat)), "{input}");
        assert_eq!(ENTRY.recognize_key(input), None, "{input}");
    }
}

#[test]
fn a_hex_key_outside_the_curve_order_is_refused_as_invalid() {
    let outside = "ff".repeat(32);
    assert_eq!(ENTRY.recognize_key(&outside), Some("32-byte hex key"));
    assert!(matches!(ENTRY.import_key(&outside, None), Err(KeyError::InvalidSecretKey)));
}

#[test]
fn a_key_of_another_curve_has_no_address_or_export() {
    let material = generate_key(KeyKind::Ed25519Seed).unwrap();
    assert!(matches!(ENTRY.address(&material, None), Err(KeyError::WrongKeyKind { .. })));
    assert!(matches!(ENTRY.export_key(&material), Err(KeyError::WrongKeyKind { .. })));
}

#[test]
fn empty_and_blank_addresses_are_refused() {
    for value in ["", "   "] {
        assert_eq!(ENTRY.validate_address(value), Err(AddressError::Empty { chain: ChainId::Xrp }));
    }
}

#[test]
fn a_rejected_address_or_key_never_appears_in_its_error() {
    let refused = ENTRY.validate_address(MARKER_PHRASE).unwrap_err();
    assert_redacted("validate_address", MARKER_PHRASE, &refused);
    let refused = ENTRY.import_key(MARKER_PHRASE, None).unwrap_err();
    assert_redacted("import_key", MARKER_PHRASE, &refused);
}
