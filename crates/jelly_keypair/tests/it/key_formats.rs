use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use jelly_core::{ChainId, KeyError, KeyKind, test_util::key_material};
use jelly_keypair::{
    decode_secret_hex, encode_secret_hex, export_web3_key, import_web3_key, is_secret_hex,
    recognize_web3_key,
    test_util::{BIP84_WIF, uncompressed_wif},
    wif_decode, wif_encode, wif_version,
};
use zeroize::Zeroizing;

const SECRET_HEX: &str = "4646464646464646464646464646464646464646464646464646464646464646";

#[test]
fn a_wif_round_trips_through_its_version_and_compression() {
    let decoded = wif_decode(BIP84_WIF).expect("a wif");
    assert_eq!(decoded.version, 0x80);
    assert!(decoded.is_compressed);
    let secret = Zeroizing::new(decoded.key.with_secret_bytes(|secret| *secret));
    assert_eq!(wif_encode(&secret, 0x80).as_str(), BIP84_WIF);
    let uncompressed = uncompressed_wif(&secret, 0xb0);
    let again = wif_decode(&uncompressed).expect("a wif");
    assert_eq!(again.version, 0xb0);
    assert!(!again.is_compressed);
    again.key.with_secret_bytes(|again| assert_eq!(again, &*secret));
}

#[test]
fn other_text_is_not_a_wif() {
    for text in ["", "abc", "0x11", &"1".repeat(51)] {
        assert!(matches!(wif_decode(text), Err(KeyError::UnknownFormat)), "{text}");
        assert_eq!(wif_version(text), None, "{text}");
    }
}

/// From Electrum-LTC's `electrum_ltc/tests/test_bitcoin.py`. Its checksum is valid and it ends in
/// 0xcb.
#[test]
fn a_key_whose_compression_byte_is_not_one_is_not_a_wif() {
    let text = "T35S1qU6BBimysGNP3HG2FbQg9Mox1UbMDgGw5vfsgJakYaq8SfU";
    assert!(matches!(wif_decode(text), Err(KeyError::UnknownFormat)));
    assert_eq!(wif_version(text), None);
}

#[test]
fn a_wif_outside_the_curve_order_is_refused() {
    assert!(matches!(wif_decode(&wif_encode(&[0xff; 32], 0x80)), Err(KeyError::InvalidSecretKey)));
}

#[test]
fn the_wif_version_is_read_from_the_shape_without_the_key() {
    assert_eq!(wif_version(BIP84_WIF), Some(0x80));
    assert_eq!(wif_version(&format!(" {BIP84_WIF} ")), Some(0x80));
    assert_eq!(wif_version(&uncompressed_wif(&[7; 32], 0xb0)), Some(0xb0));
    assert_eq!(wif_version(&wif_encode(&[0xff; 32], 0x9e)), Some(0x9e));
}

#[test]
fn hex_round_trips_with_or_without_a_prefix() {
    let encoded = encode_secret_hex(&[0xabu8; 32]);
    assert_eq!(encoded.len(), 64);
    let prefixed = format!(" 0X{} ", encoded.as_str());
    assert!(is_secret_hex(&encoded));
    assert!(is_secret_hex(&prefixed));
    assert_eq!(*decode_secret_hex(&encoded).expect("hex"), [0xab; 32]);
    assert_eq!(*decode_secret_hex(&prefixed).expect("hex"), [0xab; 32]);
}

#[test]
fn other_lengths_and_characters_are_not_hex_keys() {
    for input in ["ab".repeat(31), "ab".repeat(33), "zz".repeat(32)] {
        assert!(!is_secret_hex(&input), "{input}");
        assert!(decode_secret_hex(&input).is_none(), "{input}");
    }
}

#[test]
fn a_hex_key_is_named_imported_and_exported_back() {
    assert_eq!(recognize_web3_key(SECRET_HEX), Some("32-byte hex key"));
    let imported = import_web3_key(&format!(" 0x{SECRET_HEX} "), None).expect("import");
    assert_eq!(imported.named_script, None);
    let exported = export_web3_key(&imported.material, ChainId::Ethereum).expect("export");
    assert_eq!(exported.as_str(), SECRET_HEX);
}

#[test]
fn a_keystore_is_named_by_its_shape_and_needs_its_password() {
    let document = r#"{"crypto":{},"version":3}"#;
    assert_eq!(recognize_web3_key(document), Some("keystore file"));
    assert!(matches!(import_web3_key(document, None), Err(KeyError::PasswordRequired)));
}

#[test]
fn other_text_and_other_curves_are_refused() {
    assert_eq!(recognize_web3_key("0x1234"), None);
    assert!(matches!(import_web3_key("0x1234", None), Err(KeyError::UnknownFormat)));
    let ed25519 = key_material(KeyKind::Ed25519Seed, 7);
    assert!(matches!(
        export_web3_key(&ed25519, ChainId::Tron),
        Err(KeyError::WrongKeyKind { chain: ChainId::Tron })
    ));
}

#[test]
fn bug_text_far_longer_than_a_wif_is_refused_without_decoding_it() {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let text = "1".repeat(4_000_000);
        sender.send((wif_decode(&text).is_err(), wif_version(&text)))
    });
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(5)),
        Ok((true, None)),
        "the time to decode base58 grows with the square of its length"
    );
}
