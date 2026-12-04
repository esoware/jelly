use jelly_bitcoin_cash::ENTRY;
use jelly_core::{ChainId, KeyError, ScriptKind};
use jelly_keypair::{
    test_util::{BIP84_WIF, key_at},
    wif_encode,
};
use jelly_utxo::test_util::address_at;

/// `m/44'/145'/0'/0/0`, reproduced by `bip_utils`.
const BITCOIN_CASH_WIF: &str = "KxbEv3FeYig2afQp7QEA9R3gwqdTBFwAJJ6Ma7j1SkmZoxC9bAXZ";

const NAME: &str = "Bitcoin WIF key";

#[test]
fn the_bitcoin_cash_wif_round_trips() {
    let exported = ENTRY.export_key(&key_at("m/44'/145'/0'/0/0")).unwrap();
    assert_eq!(exported.as_str(), BITCOIN_CASH_WIF);
    let imported = ENTRY.import_key(BITCOIN_CASH_WIF, None).unwrap();
    assert_eq!(imported.named_script, None);
    assert_eq!(
        ENTRY.address(&imported.material, None).unwrap(),
        address_at(ENTRY, "m/44'/145'/0'/0/0", None).unwrap()
    );
    assert_eq!(ENTRY.recognize_key(BITCOIN_CASH_WIF), Some(NAME));
}

#[test]
fn a_bitcoin_wif_imports() {
    let imported = ENTRY.import_key(BIP84_WIF, None).unwrap();
    assert_eq!(imported.named_script, None);
    ENTRY.address(&imported.material, None).unwrap();
    assert_eq!(ENTRY.recognize_key(BIP84_WIF), Some(NAME));
}

#[test]
fn a_segwit_wif_names_a_flavor_the_chain_refuses() {
    let wif = wif_encode(&[7u8; 32], 0x81);
    let imported = ENTRY.import_key(&wif, None).unwrap();
    assert_eq!(imported.named_script, Some(ScriptKind::P2wpkh));
    assert!(matches!(
        ENTRY.address(&imported.material, imported.named_script),
        Err(KeyError::ScriptUnsupported {
            chain: ChainId::BitcoinCash,
            script: ScriptKind::P2wpkh
        })
    ));
}

#[test]
fn a_version_byte_names_only_its_own_network() {
    let key = [7u8; 32];
    for version in [0x00, 0x83, 0x9e, 0xb0] {
        let wif = wif_encode(&key, version);
        assert!(
            matches!(ENTRY.import_key(&wif, None), Err(KeyError::UnknownFormat)),
            "{version:#x}"
        );
        assert_eq!(ENTRY.recognize_key(&wif), None, "{version:#x}");
    }
}
