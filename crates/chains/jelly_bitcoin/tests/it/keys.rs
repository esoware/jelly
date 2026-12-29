use jelly_bitcoin::ENTRY;
use jelly_core::{KeyError, ScriptKind};
use jelly_keypair::{
    test_util::{BIP84_WIF, key_at},
    wif_encode,
};

/// BIP-84's published address for `m/84'/0'/0'/0/0`.
const BIP84_ADDRESS: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";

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

/// From `Test_keyImport` in Electrum's `tests/test_bitcoin.py`.
#[test]
fn keys_electrum_exported_give_their_published_addresses() {
    for (key, named_script, address) in [
        (
            "L8g5V8kFFeg2WbecahRSdobARbHz2w2STH9S8ePHVSY4fmia7Rsj",
            Some(ScriptKind::P2wpkh),
            "bc1qqmpt7u5e9hfznljta5gnvhyvfd2kdd0r90hwue",
        ),
        (
            "p2wpkh:KyDWy5WbjLA58Zesh1o8m3pADGdJ3v33DKk4m7h8BD5zDKDmDFwo",
            Some(ScriptKind::P2wpkh),
            "bc1qpakeeg4d9ydyjxd8paqrw4xy9htsg532xzxn50",
        ),
        (
            "LHJnnvRzsdrTX2j5QeWVsaBkabK7gfMNqNNqxnbBVRaJYfk24iJz",
            Some(ScriptKind::P2shP2wpkh),
            "3GeVJB3oKr7psgKR6BTXSxKtWUkfsHHhk7",
        ),
        (
            "p2wpkh-p2sh:L3CZH1pm87X4bbE6mSGvZnAZ1KcFDRomBudUkrkBG7EZhDtBVXMW",
            Some(ScriptKind::P2shP2wpkh),
            "3C79goMwT7zSTjXnPoCg6VFGAnUpZAkyus",
        ),
        (
            "p2pkh:Kzj8VjwpZ99bQqVeUiRXrKuX9mLr1o6sWxFMCBJn1umC38BMiQTD",
            Some(ScriptKind::P2pkh),
            "1GXgZ5Qi6gmXTHVSpUPZLy4Ci2nbfb3ZNb",
        ),
        (
            "KzMFjMC2MPadjvX5Cd7b8AKKjjpBSoRKUTpoAtN6B3J9ezWYyXS6",
            None,
            "17azqT8T16coRmWKYFj3UjzJuxiYrYFRBR",
        ),
    ] {
        let imported = ENTRY.import_key(key, None).unwrap();
        assert_eq!(imported.named_script, named_script, "{key}");
        let script = named_script.or(Some(ScriptKind::P2pkh));
        assert_eq!(ENTRY.address(&imported.material, script).unwrap(), address, "{key}");
        assert_eq!(ENTRY.recognize_key(key), Some(NAME), "{key}");
    }
}

#[test]
fn a_key_with_a_wrong_compression_byte_or_without_one_is_refused() {
    for key in [
        "KwFAa6AumokBD2dVqQLPou42jHiVsvThY1n25HJ8Ji8REf1wxAQb",
        "p2wpkh-p2sh:5JKXxT3wAZHcybJ9YNkuHur9vou6uuAnorBV9A8vVxGNFH5wvTW",
        "5Hxn5C4SQuiV6e62A1MtZmbSeQyrLFhu5uYks62pU5VBUygK2KD",
    ] {
        ENTRY.import_key(key, None).unwrap_err();
    }
}
