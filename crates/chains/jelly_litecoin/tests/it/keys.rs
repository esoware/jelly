use jelly_core::{KeyError, ScriptKind};
use jelly_keypair::{
    parse_path,
    test_util::{key_at, test_seed},
    wif_encode,
};
use jelly_litecoin::ENTRY;

/// `m/44'/2'/0'/0/0`, cross-checked against an independent implementation.
const LITECOIN_WIF: &str = "T5b4RiWRs7XG8xZ2bCHBoJcn4JrpMTbGRFYXgoZHd7nD8izwqhMK";

#[test]
fn the_litecoin_wif_round_trips() {
    let litecoin_path = "m/44'/2'/0'/0/0";
    let exported = ENTRY.export_key(&key_at(litecoin_path)).unwrap();
    assert_eq!(exported.as_str(), LITECOIN_WIF);

    let imported = ENTRY.import_key(LITECOIN_WIF, None).unwrap();
    assert_eq!(imported.named_script, None);
    let derived = test_seed().secp256k1_at(&parse_path(litecoin_path).unwrap()).unwrap();
    imported.material.with_bytes(|bytes| {
        derived.with_secret_bytes(|secret| assert_eq!(bytes, secret.as_slice()));
    });
}

#[test]
fn electrum_3_version_byte_offsets_name_the_address_type() {
    let key = [7u8; 32];
    for (version, script) in [(0xb1, ScriptKind::P2wpkh), (0xb2, ScriptKind::P2shP2wpkh)] {
        let wif = wif_encode(&key, version);
        let imported = ENTRY.import_key(&wif, None).unwrap();
        assert_eq!(imported.named_script, Some(script), "{version:#x}");
        // Electrum refuses a prefix on a key whose version byte already names a type.
        let prefixed = format!("p2wpkh:{}", wif.as_str());
        assert!(matches!(ENTRY.import_key(&prefixed, None), Err(KeyError::UnknownFormat)));
        assert_eq!(ENTRY.recognize_key(&prefixed), None);
    }
}

/// From `Test_keyImport` in Electrum-LTC's `electrum_ltc/tests/test_bitcoin.py`.
#[test]
fn keys_electrum_ltc_exported_with_a_prefix_give_their_published_addresses() {
    for (key, script, address) in [
        (
            "p2wpkh:T53nQpon8i8fuQHkEejzyQMYA8Gc813w2XeKcvKfkBG9jCjWvCGN",
            ScriptKind::P2wpkh,
            "ltc1qpakeeg4d9ydyjxd8paqrw4xy9htsg532z7uhvl",
        ),
        (
            "p2wpkh-p2sh:T92pim7wXVVfNRryK5Dnn8hvxBFZHWpf17XjcfNiq5QjD7Qkyitu",
            ScriptKind::P2shP2wpkh,
            "MJKHzgmuQEqsGEogVgC1v8VfVV5GVjm822",
        ),
    ] {
        let imported = ENTRY.import_key(key, None).unwrap();
        assert_eq!(imported.named_script, Some(script), "{key}");
        assert_eq!(ENTRY.address(&imported.material, Some(script)).unwrap(), address, "{key}");
    }
    let uncompressed = "p2wpkh-p2sh:6udGRabU4ykVSyC14CYs5JdKtHTa7hcpaXaerM9xDQayw9V3r76";
    ENTRY.import_key(uncompressed, None).unwrap_err();
}
