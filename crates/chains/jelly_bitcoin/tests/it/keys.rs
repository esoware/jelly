use bitcoin::{Address, Network, PrivateKey};
use jelly_bitcoin::ENTRY;
use jelly_core::{KeyError, ScriptKind};
use jelly_keypair::{
    signing_context,
    test_util::{BIP84_WIF, key_at},
    wif_encode,
};

/// BIP-84's published address for `m/84'/0'/0'/0/0`.
const BIP84_ADDRESS: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";

/// Secret scalar one as an uncompressed WIF, and the P2PKH address of its uncompressed
/// public key.
const UNCOMPRESSED_WIF: &str = "5HpHagT65TZzG1PH3CSu63k8DbpvD8s5ip4nEB3kEsreAnchuDf";
const UNCOMPRESSED_P2PKH: &str = "1EHNa6Q4Jz2uvNExL497mE43ikXhwF6kZm";

const NAME: &str = "Bitcoin WIF key";

#[test]
fn the_bitcoin_wif_round_trips() {
    let exported = ENTRY.export_key(&key_at("m/84'/0'/0'/0/0")).unwrap();
    assert_eq!(exported.as_str(), BIP84_WIF);

    let imported = ENTRY.import_key(BIP84_WIF, None).unwrap();
    assert_eq!(imported.named_script, None);
    assert_eq!(ENTRY.address(&imported.material, Some(ScriptKind::P2wpkh)).unwrap(), BIP84_ADDRESS);
}

#[test]
fn an_uncompressed_wif_never_shows_the_compressed_keys_address() {
    let oracle = PrivateKey::from_wif(UNCOMPRESSED_WIF).unwrap();
    assert!(!oracle.compressed, "the fixture is an uncompressed wif");
    assert_eq!(
        Address::p2pkh(oracle.public_key(signing_context()), Network::Bitcoin).to_string(),
        UNCOMPRESSED_P2PKH
    );
    // Refusing the key is also correct. Showing a different address is not.
    if let Ok(imported) = ENTRY.import_key(UNCOMPRESSED_WIF, None) {
        assert_eq!(
            ENTRY.address(&imported.material, Some(ScriptKind::P2pkh)).unwrap(),
            UNCOMPRESSED_P2PKH
        );
    }
}

#[test]
fn electrum_script_prefixes_name_the_address_type() {
    let key = [7u8; 32];
    let wif = wif_encode(&key, 0x80);
    for (input, script) in [
        (format!("p2pkh:{}", wif.as_str()), ScriptKind::P2pkh),
        (format!(" P2WPKH-P2SH: {} ", wif.as_str()), ScriptKind::P2shP2wpkh),
        (format!("p2tr:{}", wif.as_str()), ScriptKind::P2tr),
        (format!("p2wpkh:{}", wif.as_str()), ScriptKind::P2wpkh),
    ] {
        let imported = ENTRY.import_key(&input, None).unwrap();
        assert_eq!(imported.named_script, Some(script), "{script:?}");
        imported.material.with_bytes(|bytes| assert_eq!(bytes, key));
        assert_eq!(ENTRY.recognize_key(&input), Some(NAME));
    }

    let prefixed = ENTRY.import_key(&format!("p2wpkh:{BIP84_WIF}"), None).unwrap();
    assert_eq!(ENTRY.address(&prefixed.material, prefixed.named_script).unwrap(), BIP84_ADDRESS);

    let hex_key = hex::encode(key);
    for input in [
        format!("p2wsh:{}", wif.as_str()),
        format!("key:{}", wif.as_str()),
        format!("p2wpkh:{hex_key}"),
        String::from("p2wpkh:"),
    ] {
        assert!(matches!(ENTRY.import_key(&input, None), Err(KeyError::UnknownFormat)), "{input}");
        assert_eq!(ENTRY.recognize_key(&input), None, "{input}");
    }
}

#[test]
fn electrum_3_version_byte_offsets_name_the_address_type() {
    let key = [7u8; 32];
    for (version, script) in [(0x81, ScriptKind::P2wpkh), (0x82, ScriptKind::P2shP2wpkh)] {
        let wif = wif_encode(&key, version);
        let imported = ENTRY.import_key(&wif, None).unwrap();
        assert_eq!(imported.named_script, Some(script), "{version:#x}");
        assert_eq!(ENTRY.recognize_key(&wif), Some(NAME));
        // Electrum refuses a prefix on a key whose version byte already names a type.
        let prefixed = format!("p2wpkh:{}", wif.as_str());
        assert!(matches!(ENTRY.import_key(&prefixed, None), Err(KeyError::UnknownFormat)));
        assert_eq!(ENTRY.recognize_key(&prefixed), None);
    }
}

#[test]
fn a_version_byte_names_only_its_own_network() {
    let key = [7u8; 32];
    // Bitcoin's P2PKH byte, an offset Electrum never assigned, and Litecoin's and
    // Dogecoin's WIF bytes.
    for version in [0x00, 0x83, 0xb0, 0x9e] {
        let wif = wif_encode(&key, version);
        assert!(
            matches!(ENTRY.import_key(&wif, None), Err(KeyError::UnknownFormat)),
            "{version:#x}"
        );
        assert_eq!(ENTRY.recognize_key(&wif), None, "{version:#x}");
    }
}
