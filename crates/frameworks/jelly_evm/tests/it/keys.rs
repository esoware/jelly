use alloy::hex;
use jelly_core::{
    AddressError, Amount, ChainEntry, ChainId, KeyError, KeyKind, PaymentRequest, RequestedAsset,
    SecretText,
    test_util::{MARKER_PHRASE, assert_redacted, key_material},
};
use jelly_evm::test_util::PAYEE;
use jelly_keypair::test_util::key_at;
use serde::Deserialize;
use serde_json::Value;

use crate::common::{ENTRIES, NETWORKS, USDT};

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");
const KEYSTORES_JSON: &str = include_str!("../vectors/keystores.json");
const KEYSTORE_JSON: &str =
    include_str!("../../../../jelly_keypair/tests/vectors/keystore_v3.json");

const ETHEREUM: &dyn ChainEntry = jelly_ethereum::ENTRY;
const BSC: &dyn ChainEntry = jelly_bsc::ENTRY;
const POLYGON: &dyn ChainEntry = jelly_polygon::ENTRY;

const KEYSTORE_FORMAT: &str = "keystore file";
const HEX_KEY_FORMAT: &str = "32-byte hex key";

#[derive(Deserialize)]
struct Vectors {
    raw: Vec<Raw>,
    eip55: Vec<String>,
    invalid: Vec<Invalid>,
}

#[derive(Deserialize)]
struct Raw {
    secret: String,
    address: String,
}

#[derive(Deserialize)]
struct Invalid {
    address: String,
    why: String,
}

#[derive(Deserialize)]
struct Keystore {
    password: String,
    secret: String,
    address: String,
    pbkdf2: String,
    scrypt: String,
}

fn vectors() -> Vectors {
    serde_json::from_str(VECTORS_JSON).expect("the address vectors are json")
}

fn keystore() -> Keystore {
    serde_json::from_str(KEYSTORE_JSON).expect("the keystore vectors are json")
}

#[test]
fn a_raw_key_holds_its_published_address_and_exports_back_on_every_network() {
    for row in &vectors().raw {
        for entry in ENTRIES {
            let imported = entry.import_key(&row.secret, None).unwrap();
            assert_eq!(imported.named_script, None);
            assert_eq!(entry.address(&imported.material, None).unwrap(), row.address);
            assert_eq!(entry.export_key(&imported.material).unwrap().as_str(), row.secret);
        }
    }
}

#[test]
fn the_test_phrase_derives_the_addresses_and_secret_metamask_shows_on_every_network() {
    for entry in ENTRIES {
        let chain = entry.spec().chain;
        for (path, address) in [
            ("m/44'/60'/0'/0/0", "0x9858EfFD232B4033E47d90003D41EC34EcaEda94"),
            ("m/44'/60'/0'/0/1", "0x6Fac4D18c912343BF86fa7049364Dd4E424Ab9C0"),
            ("m/44'/60'/0'/0/2", "0xb6716976A3ebe8D39aCEB04372f22Ff8e6802D7A"),
        ] {
            assert_eq!(entry.address(&key_at(path), None).unwrap(), address, "{chain}: {path}");
        }
        assert_eq!(
            entry.export_key(&key_at("m/44'/60'/0'/0/0")).unwrap().as_str(),
            "1ab42cc412b618bdea3a599e3c9bae199ebf030895b039e9db1e30dafb12b727",
            "{chain}"
        );
    }
}

#[test]
fn a_hex_key_outside_the_curve_order_is_refused() {
    let zero = "00".repeat(32);
    assert!(matches!(ETHEREUM.import_key(&zero, None), Err(KeyError::InvalidSecretKey)));
    assert_eq!(ETHEREUM.recognize_key(&zero), Some(HEX_KEY_FORMAT), "the shape alone is named");
}

#[test]
fn a_key_on_another_curve_has_no_evm_address() {
    let ed25519 = key_material(KeyKind::Ed25519Seed, 0x46);
    let ethereum = ETHEREUM.spec().chain;
    assert!(matches!(
        ETHEREUM.address(&ed25519, None),
        Err(KeyError::WrongKeyKind { chain }) if chain == ethereum
    ));
    assert!(matches!(
        ETHEREUM.export_key(&ed25519),
        Err(KeyError::WrongKeyKind { chain }) if chain == ethereum
    ));
}

#[test]
fn the_eip_55_examples_read_back_checksummed_on_every_network() {
    for case in &vectors().eip55 {
        let body = case.strip_prefix("0x").unwrap();
        for entry in ENTRIES {
            assert_eq!(entry.validate_address(case).unwrap().value(), case);
            for single_case in
                [case.to_lowercase(), format!("0x{}", body.to_uppercase()), body.to_lowercase()]
            {
                assert_eq!(
                    entry.validate_address(&single_case).unwrap().value(),
                    case,
                    "single-case input is re-checksummed"
                );
            }
        }
    }
    let mangled = "0x52908400098527886E0F7030069857D2E4169Ee7";
    assert_eq!(
        ETHEREUM.validate_address(mangled),
        Err(AddressError::Checksum { chain: ETHEREUM.spec().chain })
    );
}

#[test]
fn the_invalid_address_vectors_are_refused_on_every_network() {
    let suite = vectors();
    for entry in ENTRIES {
        for case in &suite.invalid {
            assert!(
                entry.validate_address(&case.address).is_err(),
                "{}: {}",
                case.why,
                case.address
            );
        }
        for blank in ["", "   "] {
            assert_eq!(
                entry.validate_address(blank),
                Err(AddressError::Empty { chain: entry.spec().chain })
            );
        }
    }
}

/// Explorers name the zero address as the sender of every minted token, so it gets copied.
#[test]
fn bug_the_zero_address_is_no_recipient_and_the_burn_address_is_one() {
    let zero = format!("0x{}", "0".repeat(40));
    let burn = "0x000000000000000000000000000000000000dEaD";
    for entry in ENTRIES {
        let chain = entry.spec().chain;
        for recipient in [zero.clone(), "0".repeat(40), format!("ethereum:{zero}")] {
            let refused = Err(AddressError::Invalid { chain });
            assert_eq!(entry.validate_address(&recipient), refused, "{chain}: {recipient}");
        }
        assert_eq!(entry.validate_address(burn).unwrap().value(), burn, "{chain}");
    }
}

#[test]
fn valid_addresses_canonicalise_to_themselves_whatever_surrounds_them() {
    for entry in ENTRIES {
        for padded in [format!("  {PAYEE}  "), format!("\n{PAYEE}\t")] {
            let address = entry.validate_address(&padded).unwrap();
            assert_eq!(address.value(), PAYEE);
            assert_eq!(address.chain(), entry.spec().chain);
        }
    }
}

#[test]
fn payment_uris_yield_the_address_they_pay() {
    let cases = [
        (ETHEREUM, format!("ethereum:{}", PAYEE.to_lowercase())),
        (ETHEREUM, format!("ETHEREUM:{PAYEE}")),
        (ETHEREUM, format!("ethereum://{PAYEE}")),
        (ETHEREUM, format!("ethereum:pay-{PAYEE}@1?value=1e18")),
        (BSC, format!("ethereum:{PAYEE}")),
        (BSC, format!("ethereum:{PAYEE}@56")),
        (BSC, format!("ethereum:{PAYEE}@0x38")),
        (POLYGON, format!("ethereum:{PAYEE}")),
        (POLYGON, format!("ethereum:{PAYEE}@137")),
        (POLYGON, format!("ethereum:pay-{PAYEE}@0x89?value=1e18")),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(entry, uri)| match entry.validate_address(uri) {
            Ok(address) if address.value() == PAYEE => None,
            other => Some(format!("{uri}: {other:?}")),
        })
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[test]
fn a_payment_request_pays_its_address_only_on_the_network_it_names() {
    for (entry, params) in ENTRIES.into_iter().zip(NETWORKS) {
        let (chain, id) = (params.chain, params.chain_id);
        assert_eq!(entry.spec().chain, chain);
        for uri in [
            format!("ethereum:{}", PAYEE.to_lowercase()),
            format!("ethereum:pay-{PAYEE}@{id}?value=1e18"),
            format!("ethereum:{PAYEE}@{id:#x}"),
        ] {
            let address = entry.validate_address(&uri).unwrap();
            assert_eq!(address.value(), PAYEE, "{uri}");
            assert_eq!(address.chain(), chain, "{uri}");
        }
        for other in NETWORKS.into_iter().filter(|other| other.chain != chain) {
            assert_eq!(
                entry.validate_address(&format!("ethereum:{PAYEE}@{}", other.chain_id)),
                Err(AddressError::WrongNetwork { chain }),
                "{:?}",
                other.chain
            );
        }
    }
}

#[test]
fn payment_uris_refuse_what_jelly_cannot_send() {
    let unsupported =
        |entry: &dyn ChainEntry| AddressError::UnsupportedRequest { chain: entry.spec().chain };
    let network = |entry: &dyn ChainEntry| AddressError::WrongNetwork { chain: entry.spec().chain };
    let cases = [
        (
            ETHEREUM,
            format!("ethereum:{USDT}/approve?address={PAYEE}&uint256=1"),
            unsupported(ETHEREUM),
        ),
        (ETHEREUM, format!("ethereum:{USDT}/transfer?uint256=1"), unsupported(ETHEREUM)),
        (
            ETHEREUM,
            format!("ethereum:{USDT}@1/transfer?address={PAYEE}&uint256=1000000"),
            unsupported(ETHEREUM),
        ),
        (ETHEREUM, format!("ethereum:{PAYEE}?value=1&value=1"), unsupported(ETHEREUM)),
        (ETHEREUM, String::from("ethereum:"), unsupported(ETHEREUM)),
        (ETHEREUM, format!("ethereum:{PAYEE}@56"), network(ETHEREUM)),
        (ETHEREUM, format!("ethereum:{PAYEE}@polygon"), network(ETHEREUM)),
        (BSC, format!("ethereum:{PAYEE}@1"), network(BSC)),
        (POLYGON, format!("ethereum:{PAYEE}@1"), network(POLYGON)),
        (POLYGON, format!("ethereum:{PAYEE}@56"), network(POLYGON)),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(entry, uri, want)| match entry.validate_address(uri) {
            Err(got) if got == *want => None,
            other => Some(format!("{uri}: {other:?}")),
        })
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

/// The requests of `components/eip681/src/request.rs` in librustzcash.
#[test]
fn a_payment_request_names_the_coin_or_the_token_it_asks_for() {
    const RECIPIENT: &str = "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359";
    const TOKEN: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    let read = |uri: &str| ETHEREUM.payment_request(uri);
    let units = |units| Some(Amount::from_base_units(units));
    let coins = |amount| Ok(PaymentRequest::to(RECIPIENT).of_coin(amount));
    let tokens = |amount| {
        let asset = Some(RequestedAsset::Token { contract: TOKEN.to_owned() });
        Ok(PaymentRequest { asset, amount, ..PaymentRequest::to(RECIPIENT) })
    };

    for (value, wei) in [
        ("2.014e18", 2_014_000_000_000_000_000),
        ("1e18", 1_000_000_000_000_000_000),
        ("1E3", 1_000),
        ("1.50e1", 15),
        ("7", 7),
    ] {
        assert_eq!(read(&format!("ethereum:{RECIPIENT}?value={value}")), coins(units(wei)));
    }
    assert_eq!(read(&format!("ethereum:{RECIPIENT}")), coins(None));
    let transfer = format!("ethereum:{TOKEN}/transfer?address={RECIPIENT}");
    assert_eq!(read(&transfer), tokens(None));
    assert_eq!(read(&format!("{transfer}&uint256=1000000")), tokens(units(1_000_000)));

    let ethereum = ChainId::Ethereum;
    let unsupported = AddressError::UnsupportedRequest { chain: ethereum };
    for uri in [
        format!("ethereum:{TOKEN}/approve?address={RECIPIENT}&uint256=1000000"),
        format!("ethereum:{TOKEN}/transfer?address={RECIPIENT}&uint256=1&value=1"),
    ] {
        assert_eq!(read(&uri), Err(unsupported), "{uri}");
    }
    for value in ["0", "-1", "0e18", "1.5", "1e-1", "1e99", "e18", ".5e1", "", "0x10"] {
        let uri = format!("ethereum:{RECIPIENT}?value={value}");
        assert_eq!(read(&uri), Err(AddressError::RequestedAmount { chain: ethereum }), "{uri}");
    }
    for extra in 1..=24 {
        let zeros = "0".repeat(extra);
        for uri in [
            format!("ethereum:{RECIPIENT}{zeros}?value=1"),
            format!("ethereum:{TOKEN}/transfer?address={RECIPIENT}{zeros}&uint256=1000000"),
            format!("ethereum:{TOKEN}{zeros}/transfer?address={RECIPIENT}&uint256=1000000"),
        ] {
            read(&uri).expect_err(&uri);
        }
    }
}

#[test]
fn a_keystore_imports_the_documented_key_and_address() {
    let suite = keystore();
    let password = SecretText::new(suite.password.clone());
    let want = ETHEREUM.validate_address(&suite.address).unwrap();
    for document in [&suite.pbkdf2, &suite.scrypt] {
        assert_eq!(ETHEREUM.recognize_key(document), Some(KEYSTORE_FORMAT));
        let imported = ETHEREUM.import_key(document, Some(&password)).unwrap();
        assert_eq!(imported.named_script, None);
        for entry in ENTRIES {
            assert_eq!(entry.address(&imported.material, None).unwrap(), want.value());
        }
        assert_eq!(BSC.export_key(&imported.material).unwrap().as_str(), suite.secret);
    }
}

/// The web3j password would read differently if it were normalized or cut at its zero byte.
#[test]
fn keystores_other_wallets_wrote_import_with_the_exact_bytes_of_their_password() {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct File {
        name: String,
        password_hex: String,
        secret: String,
        document: Value,
    }
    #[derive(Deserialize)]
    struct Files {
        files: Vec<File>,
    }
    let Files { files } = serde_json::from_str(KEYSTORES_JSON).expect("the keystores are json");
    assert_eq!(files.len(), 2);
    for file in files {
        let password = hex::decode(&file.password_hex).expect("hex");
        let password = SecretText::new(String::from_utf8(password).expect("a utf-8 password"));
        let document = file.document.to_string();
        let imported = ETHEREUM.import_key(&document, Some(&password)).expect(&file.name);
        assert_eq!(
            ETHEREUM.export_key(&imported.material).unwrap().as_str(),
            file.secret,
            "{}",
            file.name
        );
        let owner = file.document["address"].as_str().expect("a named owner");
        assert_eq!(
            ETHEREUM.address(&imported.material, None).unwrap().to_lowercase(),
            format!("0x{owner}"),
            "{}",
            file.name
        );
    }
}

#[test]
fn a_keystore_is_named_and_asks_for_its_password_before_it_is_read() {
    let document = r#"{"crypto":{"cipher":"aes-128-ctr"},"version":3}"#;
    let password = SecretText::new(String::from("testpassword"));
    for entry in ENTRIES {
        assert_eq!(entry.recognize_key(document), Some(KEYSTORE_FORMAT));
        assert!(matches!(entry.import_key(document, None), Err(KeyError::PasswordRequired)));
        assert!(matches!(
            entry.import_key(document, Some(&password)),
            Err(KeyError::KeystoreMalformed)
        ));
    }
}

#[test]
fn a_rejected_address_or_key_never_appears_in_its_error() {
    for entry in ENTRIES {
        let refused = entry.validate_address(MARKER_PHRASE).unwrap_err();
        assert_redacted("validate_address", MARKER_PHRASE, &KeyError::from(refused));
    }
    let refused = ETHEREUM.import_key(MARKER_PHRASE, None).unwrap_err();
    assert_redacted("import_key", MARKER_PHRASE, &refused);
    let hex_key = format!("0x{}", "ff".repeat(32));
    let refused = ETHEREUM.import_key(&hex_key, None).unwrap_err();
    assert_redacted("import_key", &hex_key, &refused);
}

/// The signatures are from metamask-core's `personal-sign.test.ts`. Its other cases sign bytes that
/// are no text.
#[test]
fn a_message_signs_as_personal_sign_does() {
    for (secret, text, expected) in [
        (
            "4af1bceebf7f3634ec3cff8a2c38e51178d5d4ce585c52d6043e5e2cc3418bb0",
            "Hello, world!",
            "0x90a938f7457df6e8f741264c32697fc52f9a8f867c52dd70713d9d2d472f2e415d9c94148991bbe1f4a1818d1dff09165782749c877f5cf1eff4ef126e55714d1c",
        ),
        (
            "6969696969696969696969696969696969696969696969696969696969696969",
            "hello world",
            "0xce909e8ea6851bc36c007a0072d0524b07a3ff8d4e623aca4c71ca8e57250c4d0a3fc38fa8fbaaa81ead4b9f6bd03356b6f8bf18bccad167d78891636e1d69561b",
        ),
    ] {
        for entry in ENTRIES {
            let key = entry.import_key(secret, None).unwrap().material;
            assert_eq!(entry.sign_message(&key, None, text).unwrap(), expected);
            let hex = format!("0x{}", hex::encode(text));
            assert_ne!(entry.sign_message(&key, None, &hex).unwrap(), expected, "hex is text");
        }
    }
}
