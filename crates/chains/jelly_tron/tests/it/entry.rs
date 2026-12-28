use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, KeyMaterial, SecretText,
    test_util::{MARKER, MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{Bip32Path, PathTemplate, Seed, parse_path, test_util::test_seed};
use jelly_tron::{ENTRY, SPEC};
use serde::Deserialize;
use zeroize::Zeroizing;

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

/// The first address of the test seed at the default path.
const ADDRESS: &str = "TUEZSdKsoDHQMeZwihtdoBiN46zxhGWYdH";

/// The test seed's `MetaMask` default key and its published Ethereum address.
const ETHEREUM_SECRET: &str = "1ab42cc412b618bdea3a599e3c9bae199ebf030895b039e9db1e30dafb12b727";
const ETHEREUM_ADDRESS: &str = "9858effd232b4033e47d90003d41ec34ecaeda94";

#[derive(Deserialize)]
struct Vectors {
    published: Vec<Published>,
    raw: Vec<Raw>,
    valid: Vec<String>,
    invalid: Vec<Invalid>,
    keystore: Keystore,
}

#[derive(Deserialize)]
struct Published {
    phrase: String,
    seed: String,
    path: String,
    address: String,
}

#[derive(Deserialize)]
struct Raw {
    secret: String,
    address: String,
}

#[derive(Deserialize)]
struct Invalid {
    address: String,
}

#[derive(Deserialize)]
struct Keystore {
    password: String,
    secret: String,
    evm_address: String,
    pbkdf2: String,
}

fn vectors() -> Vectors {
    serde_json::from_str(VECTORS_JSON).expect("the vector file parses")
}

fn default_path(index: u32) -> Bip32Path {
    PathTemplate::parse(SPEC.default_path).path_at(index).expect("the default path")
}

fn derived(path: &Bip32Path) -> KeyMaterial {
    test_seed().key_material_at(SPEC.key_kind, path).expect("a derived key")
}

fn address_of(material: &KeyMaterial) -> String {
    ENTRY.address(material, None).expect("a tron address")
}

fn imported_address(input: &str) -> String {
    address_of(&ENTRY.import_key(input, None).expect("an importable key").material)
}

/// Encoded by `bs58`, not by the code under test.
fn tron_of_evm(evm_hex: &str) -> String {
    let mut body = vec![0x41];
    body.extend(hex::decode(evm_hex).expect("a hex address"));
    bs58::encode(body).with_check().into_string()
}

#[test]
fn each_published_phrase_gives_its_address_at_its_path() {
    for row in &vectors().published {
        let bytes = hex::decode(&row.seed).expect("the vector seed is hex");
        let seed = Seed::from_boxed(Box::new(bytes.try_into().expect("a 64-byte seed")));
        let path = parse_path(&row.path).expect("the vector path parses");
        let material = seed.key_material_at(SPEC.key_kind, &path).expect("a derived key");
        assert_eq!(address_of(&material), row.address, "{} at {}", row.phrase, row.path);
    }
}

#[test]
fn each_raw_vector_key_gives_and_imports_to_its_recorded_address() {
    for row in &vectors().raw {
        let bytes = hex::decode(&row.secret).expect("the vector secret is hex");
        let material = KeyMaterial::new(KeyKind::Secp256k1, Zeroizing::new(bytes));
        assert_eq!(address_of(&material), row.address);
        assert_eq!(imported_address(&row.secret), row.address);
    }
}

#[test]
fn the_default_path_family_derives_the_documented_addresses() {
    assert_eq!(default_path(0), parse_path("m/44'/195'/0'/0/0").unwrap());
    assert_eq!(address_of(&derived(&default_path(0))), ADDRESS);
    assert_eq!(address_of(&derived(&default_path(1))), "TSeJkUh4Qv67VNFwY8LaAxERygNdy6NQZK");
}

#[test]
fn valid_addresses_canonicalise_to_themselves() {
    for case in &vectors().valid {
        let address = ENTRY.validate_address(case).expect("validate");
        assert_eq!(address.value(), case);
        assert_eq!(address.chain(), ChainId::Tron);
        let padded = format!("  {case}  ");
        assert_eq!(ENTRY.validate_address(&padded).expect("validate").value(), case);
    }
}

#[test]
fn invalid_addresses_are_refused() {
    for case in &vectors().invalid {
        assert!(ENTRY.validate_address(&case.address).is_err(), "{}", case.address);
    }
    for blank in ["", "   "] {
        assert_eq!(
            ENTRY.validate_address(blank),
            Err(AddressError::Empty { chain: ChainId::Tron }),
            "{blank:?}"
        );
    }
}

#[test]
fn payment_uris_yield_the_address_they_pay() {
    for uri in [
        format!("tron:{ADDRESS}?amount=5"),
        format!("TRON:{ADDRESS}"),
        format!("tron://{ADDRESS}"),
        format!("  {ADDRESS}\n"),
    ] {
        assert_eq!(ENTRY.validate_address(&uri).expect("validate").value(), ADDRESS, "{uri}");
    }
}

#[test]
fn payment_uris_refuse_parameters_that_could_change_a_native_payment() {
    for query in [
        "memo=order-7",
        "%6Demo=order-7",
        "token=USDT",
        "tokenId=1002000",
        "contract=TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t",
        "amount=5&%74oken=USDT",
    ] {
        let uri = format!("tron:{ADDRESS}?{query}");
        assert_eq!(
            ENTRY.validate_address(&uri),
            Err(AddressError::UnsupportedRequest { chain: ChainId::Tron }),
            "{uri}"
        );
        assert_eq!(
            ENTRY.payment_target(&uri),
            Err(AddressError::UnsupportedRequest { chain: ChainId::Tron }),
            "{uri}"
        );
    }
}

#[test]
fn a_tron_address_is_the_ethereum_address_behind_its_prefix() {
    assert_eq!(imported_address(ETHEREUM_SECRET), tron_of_evm(ETHEREUM_ADDRESS));
    assert_eq!(imported_address(&format!("0x{ETHEREUM_SECRET}")), tron_of_evm(ETHEREUM_ADDRESS));
    let ethereum = derived(&parse_path("m/44'/60'/0'/0/0").unwrap());
    assert_eq!(ethereum.with_bytes(|bytes| hex::encode(bytes)), ETHEREUM_SECRET);
    assert_eq!(address_of(&ethereum), tron_of_evm(ETHEREUM_ADDRESS));
}

#[test]
fn a_key_of_another_kind_has_no_tron_address() {
    let ed25519 = KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(vec![7; 32]));
    let wrong_kind =
        |result| matches!(result, Err(KeyError::WrongKeyKind { chain: ChainId::Tron }));
    assert!(wrong_kind(ENTRY.address(&ed25519, None).map(|_| ())));
    assert!(wrong_kind(ENTRY.export_key(&ed25519).map(|_| ())));
}

#[test]
fn exported_keys_are_bare_hex_and_reimport_to_the_same_address() {
    for index in 0..3 {
        let material = derived(&default_path(index));
        let exported = ENTRY.export_key(&material).expect("export");
        assert_eq!(exported.as_str(), material.with_bytes(|bytes| hex::encode(bytes)));
        assert_eq!(imported_address(&exported), address_of(&material), "{index}");
        assert_eq!(ENTRY.recognize_key(&exported), Some("32-byte hex key"));
    }
}

#[test]
fn a_keystore_document_asks_for_its_password_and_then_imports() {
    let suite = vectors().keystore;
    assert_eq!(ENTRY.recognize_key(&suite.pbkdf2), Some("keystore file"));
    assert!(matches!(ENTRY.import_key(&suite.pbkdf2, None), Err(KeyError::PasswordRequired)));
    assert!(matches!(
        ENTRY.import_key(&suite.pbkdf2, Some(&SecretText::new(String::from("not it")))),
        Err(KeyError::WrongPassword)
    ));

    let password = SecretText::new(suite.password.clone());
    let imported = ENTRY.import_key(&suite.pbkdf2, Some(&password)).expect("import");
    assert_eq!(imported.named_script, None);
    assert_eq!(address_of(&imported.material), tron_of_evm(&suite.evm_address));
    assert_eq!(ENTRY.export_key(&imported.material).expect("export").as_str(), suite.secret);
}

#[test]
fn a_rejected_address_or_key_never_appears_in_its_error() {
    let refused = ENTRY.validate_address(MARKER_PHRASE).expect_err("not an address");
    assert_redacted("validate_address", MARKER_PHRASE, &KeyError::from(refused));
    for input in [MARKER, MARKER_PHRASE] {
        let refused = ENTRY.import_key(input, None).expect_err("not a key");
        assert_redacted("import_key", input, &refused);
    }
    let hex_key = format!("0x{}", "ff".repeat(32));
    let refused = ENTRY.import_key(&hex_key, None).expect_err("outside the curve order");
    assert_redacted("import_key", &hex_key, &refused);
}
