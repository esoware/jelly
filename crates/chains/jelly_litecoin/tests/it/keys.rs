use jelly_core::{ChainId, KeyError, ScriptKind};
use jelly_keypair::{
    parse_path,
    test_util::{BIP84_WIF, key_at, test_seed},
    wif_encode,
};
use jelly_litecoin::ENTRY;

/// `m/44'/2'/0'/0/0`, cross-checked against an independent implementation.
const LITECOIN_WIF: &str = "T5b4RiWRs7XG8xZ2bCHBoJcn4JrpMTbGRFYXgoZHd7nD8izwqhMK";

const NAME: &str = "Litecoin WIF key";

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
fn electrum_script_prefixes_name_the_address_type() {
    let key = [7u8; 32];
    let wif = wif_encode(&key, 0xb0);
    for (prefix, script) in [
        ("p2wpkh", ScriptKind::P2wpkh),
        ("p2wpkh-p2sh", ScriptKind::P2shP2wpkh),
        ("p2pkh", ScriptKind::P2pkh),
    ] {
        let input = format!("{prefix}:{}", wif.as_str());
        let imported = ENTRY.import_key(&input, None).unwrap();
        assert_eq!(imported.named_script, Some(script), "{script:?}");
        imported.material.with_bytes(|bytes| assert_eq!(bytes, key));
        assert_eq!(ENTRY.recognize_key(&input), Some(NAME));
    }
    let taproot = ENTRY.import_key(&format!("p2tr:{}", wif.as_str()), None).unwrap();
    assert_eq!(taproot.named_script, Some(ScriptKind::P2tr));
    assert!(matches!(
        ENTRY.address(&taproot.material, taproot.named_script),
        Err(KeyError::ScriptUnsupported { chain: ChainId::Litecoin, script: ScriptKind::P2tr })
    ));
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

/// Refusing another chain's WIF lets the chain table name the chain it belongs to.
#[test]
fn a_version_byte_names_only_its_own_network() {
    let key = [7u8; 32];
    for version in [0x00, 0x80, 0x81, 0x9e, 0xb3] {
        let wif = wif_encode(&key, version);
        assert!(
            matches!(ENTRY.import_key(&wif, None), Err(KeyError::UnknownFormat)),
            "{version:#x}"
        );
        assert_eq!(ENTRY.recognize_key(&wif), None, "{version:#x}");
    }
    for input in [BIP84_WIF.to_owned(), format!("p2wpkh:{BIP84_WIF}")] {
        assert!(matches!(ENTRY.import_key(&input, None), Err(KeyError::UnknownFormat)), "{input}");
        assert_eq!(ENTRY.recognize_key(&input), None, "{input}");
    }
}
