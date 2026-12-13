use jelly_core::{ChainId, KeyError, ScriptKind};
use jelly_dogecoin::ENTRY;
use jelly_keypair::{
    test_util::{BIP84_WIF, key_at},
    wif_encode,
};
use jelly_utxo::test_util::address_at;

/// `m/44'/3'/0'/0/0`, reproduced by `bip_utils`.
const DOGECOIN_WIF: &str = "QPkeC1ZfHx3c9g7WTj9cQ8gnvk2iSAfAcbq1aVAWjNTwDAKfZUzx";

const NAME: &str = "Dogecoin WIF key";

#[test]
fn the_dogecoin_wif_round_trips() {
    let exported = ENTRY.export_key(&key_at("m/44'/3'/0'/0/0")).unwrap();
    assert_eq!(exported.as_str(), DOGECOIN_WIF);
    let imported = ENTRY.import_key(DOGECOIN_WIF, None).unwrap();
    assert_eq!(imported.named_script, None);
    assert_eq!(
        ENTRY.address(&imported.material, None).unwrap(),
        address_at(ENTRY, "m/44'/3'/0'/0/0", None).unwrap()
    );
    assert_eq!(ENTRY.recognize_key(DOGECOIN_WIF), Some(NAME));
}

#[test]
fn dogecoins_version_byte_carries_no_script_offset() {
    let key = [7u8; 32];
    for version in [0x9f, 0xa0] {
        let wif = wif_encode(&key, version);
        assert!(
            matches!(ENTRY.import_key(&wif, None), Err(KeyError::UnknownFormat)),
            "{version:#x}"
        );
        assert_eq!(ENTRY.recognize_key(&wif), None, "{version:#x}");
    }
}

#[test]
fn an_electrum_prefix_names_a_flavor_the_chain_then_resolves() {
    let wif = wif_encode(&[7u8; 32], 0x9e);
    let legacy = ENTRY.import_key(&format!("p2pkh:{}", wif.as_str()), None).unwrap();
    assert_eq!(legacy.named_script, Some(ScriptKind::P2pkh));
    ENTRY.address(&legacy.material, legacy.named_script).unwrap();

    let segwit = ENTRY.import_key(&format!("p2wpkh:{}", wif.as_str()), None).unwrap();
    assert!(matches!(
        ENTRY.address(&segwit.material, segwit.named_script),
        Err(KeyError::ScriptUnsupported { chain: ChainId::Dogecoin, script: ScriptKind::P2wpkh })
    ));
}

/// Refusing another chain's WIF lets the chain table name the chain it belongs to.
#[test]
fn a_version_byte_names_only_its_own_network() {
    let key = [7u8; 32];
    for version in [0x00, 0x80, 0xb0] {
        let wif = wif_encode(&key, version);
        assert!(
            matches!(ENTRY.import_key(&wif, None), Err(KeyError::UnknownFormat)),
            "{version:#x}"
        );
        assert_eq!(ENTRY.recognize_key(&wif), None, "{version:#x}");
    }
    assert!(matches!(ENTRY.import_key(BIP84_WIF, None), Err(KeyError::UnknownFormat)));
    assert_eq!(ENTRY.recognize_key(BIP84_WIF), None);
}
