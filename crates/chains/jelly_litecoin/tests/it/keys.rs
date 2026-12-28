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

/// Electrum-LTC 3.0 counted from Bitcoin's version byte, so 0xb1 and 0xb2 name nothing.
#[test]
fn bug_electrum_ltc_3_version_bytes_name_the_address_type() {
    let key = [7u8; 32];
    for (version, wif, script) in [
        (0x81, "L6314ZW5F6SceJU1eiQ8CvYmZNoeUfYH8kjWCGB4PnV7qFc11AkS", Some(ScriptKind::P2wpkh)),
        (
            0x82,
            "LEcddiryRFMkcpUnCno216eFop1JK5p1JCMdkiX9tGEq7asQjaZM",
            Some(ScriptKind::P2shP2wpkh),
        ),
        (0xb0, "T3Hdw9SMUKW5Sd67eGx6d6zfFoFJiLHSnX1dVcTWUGua4ovrd9tx", None),
    ] {
        assert_eq!(wif_encode(&key, version).as_str(), wif);
        let imported = ENTRY.import_key(wif, None).unwrap();
        assert_eq!(imported.named_script, script, "{version:#x}");
        imported.material.with_bytes(|bytes| assert_eq!(bytes, key, "{version:#x}"));
        // Electrum refuses a prefix on a key whose version byte already names a type.
        let prefixed = format!("p2wpkh:{wif}");
        assert_eq!(ENTRY.import_key(&prefixed, None).is_ok(), script.is_none(), "{version:#x}");
        assert_eq!(ENTRY.recognize_key(&prefixed).is_some(), script.is_none(), "{version:#x}");
    }
    for version in [0x80, 0xb1, 0xb2] {
        let refused = ENTRY.import_key(&wif_encode(&key, version), None);
        assert!(matches!(refused, Err(KeyError::UnknownFormat)), "{version:#x}");
    }
}

/// From `Test_keyImport` in Electrum-LTC's `electrum_ltc/tests/test_bitcoin.py`.
#[test]
fn keys_electrum_ltc_exported_give_their_published_addresses() {
    for (key, script, address) in [
        (
            "L8g5V8kFFeg2WbecahRSdobARbHz2w2STH9S8ePHVSY4fmia7Rsj",
            ScriptKind::P2wpkh,
            "ltc1qqmpt7u5e9hfznljta5gnvhyvfd2kdd0rpnd2yf",
        ),
        (
            "LHJnnvRzsdrTX2j5QeWVsaBkabK7gfMNqNNqxnbBVRaJYfk24iJz",
            ScriptKind::P2shP2wpkh,
            "MNrdc4TmGxyFgBbKC4SsGbaHqBM7uzsjTf",
        ),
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
