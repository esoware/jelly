use jelly_core::{
    AddressError, Amount, ChainId, KeyError, KeyKind, KeyMaterial, PaymentRequest, ScriptKind,
    SecretText,
    test_util::{MARKER, MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{Bip32Path, PathTemplate, Seed, parse_path, test_util::test_seed};
use jelly_solana::{ENTRY, SPEC};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::common::USDC_MINT;

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

/// The first address of the test seed at the default path.
const ADDRESS: &str = "HAgk14JpMQLgt6rVgv7cBQFJWFto5Dqxi472uT3DKpqk";

#[derive(Deserialize)]
struct Vectors {
    published: Vec<Published>,
    derived: Vec<Derived>,
    raw: Vec<Raw>,
    valid: Vec<String>,
    invalid: Vec<Invalid>,
}

#[derive(Deserialize)]
struct Published {
    phrase: String,
    seed: String,
    path: String,
    address: String,
}

#[derive(Deserialize)]
struct Derived {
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

fn vectors() -> Vectors {
    serde_json::from_str(VECTORS_JSON).expect("the vector file parses")
}

fn default_path(index: u32) -> Bip32Path {
    let template = PathTemplate::parse(SPEC.default_path);
    template.path_at(index).expect("a path at the index")
}

fn derived(path: &Bip32Path) -> KeyMaterial {
    test_seed().key_material_at(SPEC.key_kind, path).expect("the test seed derives the path")
}

fn address_of(material: &KeyMaterial) -> String {
    ENTRY.address(material, None).expect("a solana key has an address")
}

fn imported_address(input: &str) -> String {
    address_of(&ENTRY.import_key(input, None).expect("the key imports").material)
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
fn each_derived_vector_path_gives_its_recorded_address() {
    for row in &vectors().derived {
        assert_eq!(
            address_of(&derived(&parse_path(&row.path).unwrap())),
            row.address,
            "{}",
            row.path
        );
    }
}

#[test]
fn each_raw_vector_key_gives_and_imports_to_its_recorded_address() {
    for row in &vectors().raw {
        let bytes = hex::decode(&row.secret).expect("the vector secret is hex");
        let material = KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(bytes));
        assert_eq!(address_of(&material), row.address);
        assert_eq!(imported_address(&row.secret), row.address);
    }
}

#[test]
fn the_default_path_family_derives_the_documented_addresses() {
    assert_eq!(default_path(0), parse_path("m/44'/501'/0'/0'").unwrap());
    assert_eq!(address_of(&derived(&default_path(0))), ADDRESS);
    assert_eq!(
        address_of(&derived(&default_path(1))),
        "Hh8QwFUA6MtVu1qAoq12ucvFHNwCcVTV7hpWjeY1Hztb"
    );
}

#[test]
fn valid_addresses_canonicalise_to_themselves() {
    for case in &vectors().valid {
        let address = ENTRY.validate_address(case).expect("validate");
        assert_eq!(address.value(), case);
        assert_eq!(address.chain(), ChainId::Solana);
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
            Err(AddressError::Empty { chain: ChainId::Solana }),
            "{blank:?}"
        );
    }
}

#[test]
fn payment_uris_yield_the_address_they_pay() {
    for uri in [
        format!("solana:{ADDRESS}?amount=1&label=Shop&message=Thanks"),
        format!("SOLANA:{ADDRESS}"),
        format!("solana://{ADDRESS}"),
        format!("  {ADDRESS}\n"),
    ] {
        assert_eq!(ENTRY.validate_address(&uri).expect("validate").value(), ADDRESS, "{uri}");
    }
}

#[test]
fn payment_uris_refuse_a_reference_in_any_spelling() {
    for name in ["reference", "%72eference"] {
        let uri = format!("solana:{ADDRESS}?amount=1&{name}={ADDRESS}");
        assert_eq!(
            ENTRY.validate_address(&uri),
            Err(AddressError::UnsupportedRequest { chain: ChainId::Solana }),
            "{uri}"
        );
    }
}

#[test]
fn token_payment_uris_are_refused_instead_of_becoming_native_payments() {
    for name in ["spl-token", "%73pl-token"] {
        let uri = format!("solana:{ADDRESS}?amount=1&{name}={USDC_MINT}");
        assert_eq!(
            ENTRY.validate_address(&uri),
            Err(AddressError::UnsupportedRequest { chain: ChainId::Solana }),
            "{uri}"
        );
    }
}

/// `%6Demo` is `memo`, as the Solana Pay reference parser reads it through
/// `URLSearchParams`.
#[test]
fn a_payment_request_carries_its_amount_and_its_memo() {
    let coin = |units| PaymentRequest::to(ADDRESS).of_coin(Some(Amount::from_base_units(units)));
    let memo = |memo: &str, request| PaymentRequest { comment: Some(memo.to_owned()), ..request };
    for (query, wanted) in [
        ("memo=order-7", memo("order-7", PaymentRequest::to(ADDRESS))),
        ("amount=1&%6Demo=deposit+7", memo("deposit 7", coin(1_000_000_000))),
        ("amount=0.000000001", coin(1)),
        ("memo=", PaymentRequest::to(ADDRESS)),
    ] {
        let uri = format!(" solana:{ADDRESS}?{query}\n");
        assert_eq!(ENTRY.payment_request(&uri), Ok(wanted), "{uri}");
        assert_eq!(ENTRY.validate_address(&uri).expect("an address").value(), ADDRESS, "{uri}");
    }
}

#[test]
fn payment_requests_that_jelly_cannot_meet_are_refused() {
    let chain = ChainId::Solana;
    let unsupported = AddressError::UnsupportedRequest { chain };
    let amount = AddressError::RequestedAmount { chain };
    for (uri, refusal) in [
        (format!("solana:{ADDRESS}?memo=one&memo=two"), unsupported),
        (format!("solana:{ADDRESS}?amount=1&amount=2"), unsupported),
        (format!("solana:{ADDRESS}?amount=0"), amount),
        (format!("solana:{ADDRESS}?amount=0.0000000001"), amount),
        // From the Solana Pay spec, for a server that builds the transaction.
        (String::from("solana:https://example.com/solana-pay"), AddressError::Malformed { chain }),
        (
            String::from("solana:https%3A%2F%2Fexample.com%2Fsolana-pay%3Forder%3D12345"),
            AddressError::WrongLength { chain },
        ),
    ] {
        assert_eq!(ENTRY.payment_request(&uri), Err(refusal), "{uri}");
        assert_eq!(ENTRY.validate_address(&uri), Err(refusal), "{uri}");
    }
}

#[test]
fn solana_addresses_have_no_script() {
    assert_eq!(ENTRY.script_pubkey(ADDRESS), None);
    assert_eq!(SPEC.resolve_script(Some(44), None).expect("no script"), None);
    assert!(matches!(
        SPEC.resolve_script(None, Some(ScriptKind::P2wpkh)),
        Err(KeyError::ScriptNotApplicable { chain: ChainId::Solana })
    ));
}

#[test]
fn a_solana_address_is_its_public_key() {
    let key = test_seed().ed25519_at(&default_path(0)).expect("a key");
    let address = address_of(&key.key_material());
    let decoded = bs58::decode(&address).into_vec().expect("base58");
    assert_eq!(decoded, key.public_bytes());

    let short = KeyMaterial::new(KeyKind::Ed25519Seed, Zeroizing::new(vec![7; 31]));
    assert!(matches!(ENTRY.address(&short, None), Err(KeyError::InvalidKeyLength { got: 31 })));
    let secp = KeyMaterial::new(KeyKind::Secp256k1, Zeroizing::new(vec![7; 32]));
    let wrong_kind =
        |result| matches!(result, Err(KeyError::WrongKeyKind { got: KeyKind::Secp256k1 }));
    assert!(wrong_kind(ENTRY.address(&secp, None).map(|_| ())));
    assert!(wrong_kind(ENTRY.export_key(&secp).map(|_| ())));
}

#[test]
fn every_keypair_encoding_imports_the_documented_address() {
    let key = test_seed().ed25519_at(&default_path(0)).expect("a key");
    let mut keypair = key.with_secret_bytes(|seed| seed.to_vec());
    keypair.extend_from_slice(&key.public_bytes());
    let encoded = hex::encode(&keypair);
    let json = |bytes: &[u8]| {
        format!("[{}]", bytes.iter().map(u8::to_string).collect::<Vec<_>>().join(","))
    };
    let exported = ENTRY.export_key(&key.key_material()).expect("export");
    assert_eq!(bs58::decode(exported.as_str()).into_vec().expect("base58"), keypair);
    for (input, format) in [
        (exported.to_string(), "Solana keypair"),
        (encoded.clone(), "Solana keypair"),
        (format!("0x{}", encoded.to_uppercase()), "Solana keypair"),
        (json(&keypair), "Solana keypair file"),
        (json(&keypair[..32]), "Solana keypair file"),
        (key.with_secret_bytes(|bytes| hex::encode(bytes)), "32-byte hex key"),
        (format!(" 0x{} ", hex::encode(&keypair[..32])), "32-byte hex key"),
    ] {
        assert_eq!(ENTRY.recognize_key(&input), Some(format), "{input}");
        let imported = ENTRY.import_key(&input, None).expect("import");
        assert_eq!(imported.named_script, None);
        assert_eq!(address_of(&imported.material), ADDRESS, "{input}");
    }
}

#[test]
fn bug_an_address_pasted_as_a_private_key_is_not_imported_as_its_seed() {
    let padded = format!("  {ADDRESS}\n");
    for input in [ADDRESS, USDC_MINT, padded.as_str()] {
        let refused = ENTRY.import_key(input, None);
        assert!(matches!(refused, Err(KeyError::LooksLikeAddress)), "{input}: {refused:?}");
        assert_eq!(ENTRY.recognize_key(input), None, "{input}: no other chain calls it a keypair");
    }
}

#[test]
fn a_password_changes_nothing_about_a_plain_key() {
    let password = SecretText::new(String::from("unused"));
    let exported = ENTRY.export_key(&derived(&default_path(0))).expect("export");
    let imported = ENTRY.import_key(&exported, Some(&password)).expect("import");
    assert_eq!(address_of(&imported.material), ADDRESS);
}

#[test]
fn solana_has_no_subaddresses() {
    let material = derived(&default_path(0));
    assert!(matches!(
        ENTRY.subaddress(&material, 0, 1),
        Err(KeyError::NoSubaddresses { chain: ChainId::Solana })
    ));
}

#[test]
fn a_rejected_address_or_key_never_appears_in_its_error() {
    let refused = ENTRY.validate_address(MARKER_PHRASE).expect_err("not an address");
    assert_redacted("validate_address", MARKER_PHRASE, &KeyError::from(refused));
    for input in [MARKER, MARKER_PHRASE] {
        let refused = ENTRY.import_key(input, None).expect_err("not a key");
        assert_redacted("import_key", input, &refused);
    }
}
