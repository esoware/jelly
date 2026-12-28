use jelly_core::{KeyError, ScriptKind};
use jelly_dogecoin::ENTRY;
use jelly_keypair::{test_util::key_at, wif_encode};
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
}

/// From libdogecoin's `test/address_tests.c`.
#[test]
fn keys_libdogecoin_exported_give_their_published_addresses() {
    for (key, address) in [
        (
            "QWgNKvA5LPD1HpopRFghjz6jPipHRAUrLjqTt7paxYX8cTbu5eRs",
            "D7AM5jDQ7xRRK7bMCZ87e4BsFxHxCdDbXd",
        ),
        (
            "QNvtKnf9Qi7jCRiPNsHhvibNo6P5rSHR1zsg3MvaZVomB2J3VnAG",
            "DCm7oSg95sxwn3sWxYUDHgKKbB2mDmuR3B",
        ),
        (
            "QUcBMYx22178giKAWQxJV6qyRT5PMiRuTCW4JkKA7FNeWpj3PwZF",
            "D91jVi3CVGhRmyt83fhMdL4UJWtDuiTZET",
        ),
    ] {
        let imported = ENTRY.import_key(key, None).unwrap();
        assert_eq!(ENTRY.address(&imported.material, None).unwrap(), address, "{key}");
        assert_eq!(ENTRY.recognize_key(key), Some(NAME), "{key}");
    }
}
