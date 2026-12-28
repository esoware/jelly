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
    assert!(matches!(ENTRY.address(&material, None), Err(KeyError::InvalidSecretKey)));
    assert!(matches!(ENTRY.export_key(&material), Err(KeyError::InvalidSecretKey)));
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
