//! The chain table asks every entry to recognize a key, so each entry must recognize
//! exactly the keys of its own version byte.

use jelly_core::{
    AccountKeyFormat, ChainEntry, ChainId, KeyError, KeyKind, ScriptKind,
    test_util::{
        MARKER, MARKER_PHRASE, assert_rejected_without_leak, key_material, key_material_of,
    },
};
use jelly_keypair::{
    test_util::{BIP84_WIF, uncompressed_wif},
    wif_encode,
};

/// The Litecoin WIF of `m/44'/2'/0'/0/0`.
const LITECOIN_WIF: &str = "T5b4RiWRs7XG8xZ2bCHBoJcn4JrpMTbGRFYXgoZHd7nD8izwqhMK";
/// The Dogecoin WIF of `m/44'/3'/0'/0/0`.
const DOGECOIN_WIF: &str = "QPkeC1ZfHx3c9g7WTj9cQ8gnvk2iSAfAcbq1aVAWjNTwDAKfZUzx";
/// The Bitcoin Cash WIF of `m/44'/145'/0'/0/0`.
const BITCOIN_CASH_WIF: &str = "KxbEv3FeYig2afQp7QEA9R3gwqdTBFwAJJ6Ma7j1SkmZoxC9bAXZ";

const ENTRIES: [&dyn ChainEntry; 4] =
    [jelly_bitcoin::ENTRY, jelly_litecoin::ENTRY, jelly_bitcoin_cash::ENTRY, jelly_dogecoin::ENTRY];

const OWN_WIFS: [(&dyn ChainEntry, &str); 4] = [
    (jelly_bitcoin::ENTRY, BIP84_WIF),
    (jelly_litecoin::ENTRY, LITECOIN_WIF),
    (jelly_bitcoin_cash::ENTRY, BITCOIN_CASH_WIF),
    (jelly_dogecoin::ENTRY, DOGECOIN_WIF),
];

#[test]
fn a_wif_imports_into_every_chain_its_version_byte_names() {
    let prefixed = format!("p2wpkh:{BIP84_WIF}");
    for (input, chains) in [
        (BIP84_WIF, [ChainId::Bitcoin, ChainId::BitcoinCash].as_slice()),
        (prefixed.as_str(), &[ChainId::Bitcoin, ChainId::BitcoinCash]),
        (LITECOIN_WIF, &[ChainId::Litecoin]),
        (DOGECOIN_WIF, &[ChainId::Dogecoin]),
    ] {
        let importers: Vec<ChainId> = ENTRIES
            .iter()
            .filter(|entry| entry.import_key(input, None).is_ok())
            .map(|entry| entry.spec().chain)
            .collect();
        assert_eq!(importers, chains, "{input}");
    }
}

#[test]
fn a_key_another_chain_owns_is_named_by_that_chain() {
    for (input, owner, name) in [
        (BIP84_WIF, ChainId::Bitcoin, "Bitcoin WIF key"),
        (LITECOIN_WIF, ChainId::Litecoin, "Litecoin WIF key"),
        (DOGECOIN_WIF, ChainId::Dogecoin, "Dogecoin WIF key"),
    ] {
        for entry in ENTRIES {
            let chain = entry.spec().chain;
            let named = entry.recognize_key(input);
            if entry.import_key(input, None).is_ok() {
                assert_eq!(named, Some(name), "{chain} imports {owner}'s key and names it");
            } else {
                assert_eq!(named, None, "{chain} refuses {owner}'s key and leaves it unnamed");
            }
        }
    }
}

#[test]
fn the_compressed_flag_decides_whether_a_wif_imports() {
    let key = [7u8; 32];
    for (entry, version, name) in [
        (jelly_bitcoin::ENTRY, 0x80, "Bitcoin WIF key"),
        (jelly_litecoin::ENTRY, 0xb0, "Litecoin WIF key"),
        (jelly_bitcoin_cash::ENTRY, 0x80, "Bitcoin WIF key"),
        (jelly_dogecoin::ENTRY, 0x9e, "Dogecoin WIF key"),
    ] {
        let chain = entry.spec().chain;
        let compressed = wif_encode(&key, version);
        let imported = entry.import_key(&compressed, None).unwrap();
        imported.material.with_bytes(|bytes| assert_eq!(bytes, key, "{chain}"));
        assert_eq!(entry.recognize_key(&compressed), Some(name), "{chain}");

        let uncompressed = uncompressed_wif(&key, version);
        assert!(
            matches!(entry.import_key(&uncompressed, None), Err(KeyError::UncompressedKey)),
            "{chain}"
        );
        assert_eq!(entry.recognize_key(&uncompressed), Some(name), "{chain}");
    }
}

/// From BIP-38, the second and fourth for a compressed key.
#[test]
fn bug_an_encrypted_paper_wallet_key_is_named_as_one() {
    for key in [
        "6PRVWUbkzzsbcVac2qwfssoUJAN1Xhrg6bNk8J7Nzm5H7kxEbn2Nh2ZoGg",
        "6PYNKZ1EAgYgmQfmNVamxyXVWHzK5s6DGhwP4J5o44cvXdoY7sRzhtpUeo",
        "6PRNFFkZc2NZ6dJqFfhRoFNMR9Lnyj7dYGrzdgXXVMXcxoKTePPX1dWByq",
        "6PYLtMnXvfG3oJde97zRyLYFZCYizPU5T3LwgdYJz1fRhh16bU7u6PPmY7",
    ] {
        for entry in ENTRIES {
            let chain = entry.spec().chain;
            let refused = entry.import_key(&format!(" {key} "), None);
            assert!(matches!(refused, Err(KeyError::Bip38Key)), "{chain}: {key}");
            let mut corrupted = key.to_owned();
            corrupted.pop();
            corrupted.push('X');
            let refused = entry.import_key(&corrupted, None);
            assert!(matches!(refused, Err(KeyError::UnknownFormat)), "{chain}: {corrupted}");
        }
    }
}

#[test]
fn a_corrupted_wif_is_refused() {
    for (entry, wif) in OWN_WIFS {
        let mut corrupted = String::from(wif);
        corrupted.pop();
        corrupted.push('X');
        assert!(
            matches!(entry.import_key(&corrupted, None), Err(KeyError::UnknownFormat)),
            "{}",
            entry.spec().chain
        );
        assert_eq!(entry.recognize_key(&corrupted), None, "{}", entry.spec().chain);
    }
}

#[test]
fn input_in_no_key_format_is_refused() {
    for entry in ENTRIES {
        let chain = entry.spec().chain;
        for input in ["", "   ", "0x1234", "hello world there", "not base58 !!!", "[1, 2, 3]"] {
            assert!(
                matches!(entry.import_key(input, None), Err(KeyError::UnknownFormat)),
                "{chain}: {input:?}"
            );
            assert_eq!(entry.recognize_key(input), None, "{chain}: {input:?}");
        }
    }
}

#[test]
fn bare_hex_is_accepted() {
    let hex_key = "1ab42cc412b618bdea3a599e3c9bae199ebf030895b039e9db1e30dafb12b727";
    let key = key_material_of(KeyKind::Secp256k1, hex::decode(hex_key).unwrap());
    for entry in ENTRIES {
        let chain = entry.spec().chain;
        let expected = entry.address(&key, None).unwrap();
        for input in [hex_key.to_owned(), format!("0x{}", hex_key.to_uppercase())] {
            let imported = entry.import_key(&input, None).unwrap();
            assert_eq!(imported.named_script, None, "{chain}: {input}");
            assert_eq!(entry.address(&imported.material, None).unwrap(), expected, "{chain}");
            assert_eq!(entry.recognize_key(&input), Some("32-byte hex key"), "{chain}: {input}");
        }
        assert!(
            matches!(entry.import_key(&"ff".repeat(32), None), Err(KeyError::InvalidSecretKey)),
            "{chain}"
        );
    }
}

#[test]
fn a_key_of_another_curve_is_refused() {
    let ed25519 = key_material(KeyKind::Ed25519Seed, 7);
    for entry in ENTRIES {
        let chain = entry.spec().chain;
        assert!(
            matches!(
                entry.export_key(&ed25519),
                Err(KeyError::WrongKeyKind { chain: refused }) if refused == chain
            ),
            "{chain}"
        );
        assert!(
            matches!(
                entry.address(&ed25519, None),
                Err(KeyError::WrongKeyKind { chain: refused }) if refused == chain
            ),
            "{chain}"
        );
    }
}

#[test]
fn a_rejected_address_or_key_never_appears_in_its_error() {
    let hex_key = format!("0x{}", "ff".repeat(32));
    for entry in ENTRIES {
        assert_rejected_without_leak(
            "validate_address",
            MARKER_PHRASE,
            entry.validate_address(MARKER_PHRASE).map_err(KeyError::from),
        );
        assert_rejected_without_leak("import_key", MARKER, entry.import_key(MARKER, None));
        assert_rejected_without_leak(
            "import_key",
            MARKER_PHRASE,
            entry.import_key(MARKER_PHRASE, None),
        );
        assert_rejected_without_leak("import_key", &hex_key, entry.import_key(&hex_key, None));
    }
}

/// The `zpub` and `ypub` versions are SLIP-132's, and wallet-core writes `dgub` for Dogecoin.
#[test]
fn an_account_key_names_the_type_of_its_addresses() {
    let format = |entry: &dyn ChainEntry, script| match entry.account_key_format(Some(script)) {
        AccountKeyFormat::Xpub { version } => hex::encode(version),
        AccountKeyFormat::TaprootDescriptor => String::from("descriptor"),
    };
    for entry in [jelly_bitcoin::ENTRY, jelly_litecoin::ENTRY] {
        assert_eq!(format(entry, ScriptKind::P2wpkh), "04b24746");
        assert_eq!(format(entry, ScriptKind::P2shP2wpkh), "049d7cb2");
        assert_eq!(format(entry, ScriptKind::P2tr), "descriptor");
        assert_eq!(format(entry, ScriptKind::P2pkh), "0488b21e");
    }
    assert_eq!(format(jelly_bitcoin_cash::ENTRY, ScriptKind::P2pkh), "0488b21e");
    assert_eq!(format(jelly_dogecoin::ENTRY, ScriptKind::P2pkh), "02facafd");
}
