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
    for (version, script) in [(0x81, ScriptKind::P2wpkh), (0x82, ScriptKind::P2shP2wpkh)] {
        let wif = wif_encode(&key, version);
        let imported = ENTRY.import_key(&wif, None).unwrap();
        assert_eq!(imported.named_script, Some(script), "{version:#x}");
        // Electrum refuses a prefix on a key whose version byte already names a type.
        let prefixed = format!("p2wpkh:{}", wif.as_str());
        assert!(matches!(ENTRY.import_key(&prefixed, None), Err(KeyError::UnknownFormat)));
        assert_eq!(ENTRY.recognize_key(&prefixed), None);
    }
    let bitcoins = ENTRY.import_key(&wif_encode(&key, 0x80), None);
    assert!(matches!(bitcoins, Err(KeyError::UnknownFormat)));
    let bip38 = "6PRVWUbkzzsbcVac2qwfssoUJAN1Xhrg6bNk8J7Nzm5H7kxEbn2Nh2ZoGg";
    assert!(matches!(ENTRY.import_key(bip38, None), Err(KeyError::Bip38Key)));
}
