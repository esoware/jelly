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

fn vectors() -> Vectors {
    serde_json::from_str(include_str!("../vectors/addresses.json")).expect("the vectors parse")
}

#[test]
fn derived_keys_match_the_published_addresses_and_secrets_at_the_default_path() {
    let suite = vectors();
    let seed = Seed::from_boxed(hex::decode(&suite.seed).unwrap().try_into().unwrap());
    for row in &suite.derived {
        let material =
            seed.key_material_at(SPEC.key_kind, &parse_path(&row.path).unwrap()).unwrap();
        assert_eq!(ENTRY.address(&material, None).unwrap(), row.address, "{}", row.path);
        assert_eq!(ENTRY.export_key(&material).unwrap().as_str(), row.secret, "{}", row.path);
    }
    assert_eq!(SPEC.default_path.replace("{index}", "0"), suite.derived[0].path);
}

#[test]
fn an_exported_key_imports_to_the_same_address_with_or_without_a_prefix() {
    for row in vectors().derived {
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
#[test]
fn bug_a_family_seed_and_a_prefixed_key_open_the_account_they_publish() {
    const SEED: &str = "sp5fghtJtpUorTwvof1NpDXAzNwf5";
    const KEY: &str = "00D78B9735C3F26501C7337B8A5727FD53A6EFDBC6AA55984F098488561F985E23";
    for (input, format) in [(SEED, "XRP family seed"), (KEY, "32-byte hex key")] {
        assert_eq!(ENTRY.recognize_key(input), Some(format));
        let imported = ENTRY.import_key(input, None).unwrap().material;
        let address = ENTRY.address(&imported, None).unwrap();
        assert_eq!(address, "rU6K7V3Po4snVhBBaU29sesqs2qTQJWDw1");
        assert_eq!(ENTRY.export_key(&imported).unwrap().to_uppercase(), KEY[2..]);
    }
    let mistyped = ENTRY.import_key("sp5fghtJtpUorTwvof1NpDXAzNwf6", None).unwrap_err();
    assert!(matches!(mistyped, KeyError::SecretChecksum), "{mistyped:?}");
    let ed25519 = ENTRY.import_key("sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r", None).unwrap_err();
    assert!(matches!(ed25519, KeyError::Ed25519Unsupported { .. }), "{ed25519:?}");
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
