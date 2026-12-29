use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, KeyMaterial, ScriptKind,
    test_util::{MARKER, MARKER_PHRASE, assert_redacted},
};
use jelly_keypair::{
    PathTemplate, Secp256k1Key, parse_path,
    test_util::{BIP84_WIF, test_seed, uncompressed_wif},
    wif_encode,
};
use jelly_zcash::{ENTRY, SPEC};
use zeroize::Zeroizing;

use crate::common::{CHAIN, OWNER, RECIPIENT, SCRIPT_HASH, SECRET};

const P2PKH: Option<ScriptKind> = Some(ScriptKind::P2pkh);

#[test]
fn trust_wallets_key_vector_pays_its_p2pkh_address_and_round_trips_through_a_wif() {
    let key = ENTRY.import_key(SECRET, None).unwrap();
    assert_eq!(key.named_script, None);
    assert_eq!(ENTRY.address(&key.material, P2PKH).unwrap(), OWNER);
    let exported = ENTRY.export_key(&key.material).unwrap();
    assert!(exported.starts_with(['K', 'L']));
    let imported = ENTRY.import_key(&exported, None).unwrap();
    assert_eq!(ENTRY.address(&imported.material, P2PKH).unwrap(), OWNER);
    for kind in [ScriptKind::P2tr, ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh] {
        assert!(matches!(
            SPEC.resolve_script(None, Some(kind)),
            Err(KeyError::ScriptUnsupported { chain: ChainId::Zcash, .. })
        ));
        assert!(matches!(
            ENTRY.address(&key.material, Some(kind)),
            Err(KeyError::ScriptUnsupported { chain: ChainId::Zcash, .. })
        ));
    }
    assert_eq!(
        PathTemplate::parse(SPEC.default_path).path_at(0).unwrap().to_string(),
        "44'/133'/0'/0/0"
    );
}

#[test]
fn transparent_p2pkh_p2sh_and_tex_have_the_right_scripts() {
    let script = ENTRY.script_pubkey(OWNER).unwrap();
    assert_eq!(hex::encode(&script), "76a9148c6f453157897ce2e6de413f329d995fe0d8f90288ac");
    assert_eq!(ENTRY.address_of(&script).as_deref(), Some(OWNER));
    let script = ENTRY.script_pubkey(SCRIPT_HASH).unwrap();
    assert_eq!(script.len(), 23);
    assert_eq!(ENTRY.address_of(&script).as_deref(), Some(SCRIPT_HASH));
    let tex = "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte";
    assert_eq!(ENTRY.validate_address(tex).unwrap().value(), tex);
    assert_eq!(ENTRY.validate_address(&tex.to_uppercase()).unwrap().value(), tex);
    assert_eq!(ENTRY.script_pubkey(tex).unwrap(), ENTRY.script_pubkey(RECIPIENT).unwrap());
    assert_eq!(ENTRY.address_of(&[0x6a, 0x01, 0x00]), None);
}

#[test]
fn a_unified_address_pays_its_transparent_receiver_and_keeps_its_spelling() {
    // Published in librustzcash's `test_vectors.rs`, with P2PKH and Sapling receivers.
    let unified = "u1l8xunezsvhq8fgzfl7404m450nwnd76zshscn6nfys7vyz2ywyh4cc5daaq0c7q2su5lqfh23sp7f\
                   kf3kt27ve5948mzpfdvckzaect2jtte308mkwlycj2u0eac077wu70vqcetkxf";
    let script = ENTRY.script_pubkey(unified).unwrap();
    assert_eq!(hex::encode(script), "76a9147bb83570b8fae146e03c5331a020b1e0892f631d88ac");
    assert_eq!(ENTRY.validate_address(unified).unwrap().value(), unified);
}

#[test]
fn only_transparent_mainnet_addresses_and_requests_jelly_can_honor_are_read() {
    let invalid = AddressError::Invalid { chain: CHAIN };
    let wrong_network = AddressError::WrongNetwork { chain: CHAIN };
    let unsupported = AddressError::UnsupportedRequest { chain: CHAIN };
    for (value, refusal) in [
        ("", AddressError::Empty { chain: CHAIN }),
        ("   ", AddressError::Empty { chain: CHAIN }),
        ("t1RygJmrLdNGgi98gUgEJDTVaELTAYWoMBz", invalid),
        ("1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa", invalid),
        ("tm9iMLAuYMzJ6jtFLcA7rzUmfreGuKvr7Ma", wrong_network),
        ("textest1qyqszqgpqyqszqgpqyqszqgpqyqszqgpfcjgfy", wrong_network),
        (
            "zc8E5gYid86n4bo2Usdq1cpr7PpfoJGzttwBHEEgGhGkLUg7SPPVFNB2AkRFXZ7usfphup5426dt1buMmY3fk\
             YeRrQGLa8y",
            AddressError::Shielded,
        ),
        (
            "u1ddnjsdcpm36r6aq79n3s68shjweksnmwtdltrh046s8m6xcws9ygyawalxx8n6hg6vegk0wh8zjnafxgh6m\
             sppjsljvyt0ynece3lvm0",
            AddressError::Shielded,
        ),
    ] {
        assert_eq!(ENTRY.validate_address(value), Err(refusal), "{value}");
    }
    for uri in [
        format!("zcash:{OWNER}?amount=1.25&label=Payment"),
        format!("ZCASH:{OWNER}?message=Thanks"),
        format!("zcash:?address={OWNER}&amount=1.25"),
        format!("zcash:{OWNER}?amount=1&other=x"),
        format!("  {OWNER}\n"),
    ] {
        assert_eq!(ENTRY.validate_address(&uri).unwrap().value(), OWNER, "{uri}");
    }
    for query in [
        "memo=AAAA",
        "memo.1=AAAA",
        "memo%2E1=AAAA",
        "address.1=unused",
        "req-memo=AAAA",
        "address=duplicate",
    ] {
        assert_eq!(
            ENTRY.validate_address(&format!("zcash:{OWNER}?{query}")),
            Err(unsupported),
            "{query}"
        );
    }
    for uri in ["zcash:", "zcash:?amount=1", "zcash:?address=", "zcash:?address=a&address=b"] {
        assert_eq!(ENTRY.validate_address(uri), Err(unsupported), "{uri}");
    }
    ENTRY.validate_address(&format!("bitcoin:{OWNER}")).unwrap_err();
}

#[test]
fn an_uppercase_shielded_address_is_refused_as_shielded_like_its_lowercase_spelling() {
    let sapling = "zs10lpewlejk9lvdnnx4jwf7vssstcag2whqxj8e6s38kdwu6xtsh85d25fhqcrt6fz9wpxvsw0nsl";
    assert_eq!(
        ENTRY.validate_address(sapling),
        Err(AddressError::Shielded),
        "the lowercase spelling is refused as shielded"
    );
    let refused = ENTRY.validate_address(&sapling.to_uppercase());
    assert_eq!(
        refused,
        Err(AddressError::Shielded),
        "expected the uppercase spelling bech32 allows to be refused as shielded, like the \
         lowercase one, got {refused:?}"
    );
}

#[test]
fn a_bitcoin_wif_and_bare_hex_import_and_name_their_formats() {
    let from_wif = ENTRY.import_key(BIP84_WIF, None).unwrap();
    assert_eq!(ENTRY.recognize_key(BIP84_WIF), Some("Bitcoin WIF key"));
    let derived = test_seed().secp256k1_at(&parse_path("m/84'/0'/0'/0/0").unwrap()).unwrap();
    let secret = derived.with_secret_bytes(|bytes| hex::encode(bytes));
    from_wif.material.with_bytes(|bytes| assert_eq!(hex::encode(bytes), secret));
    for input in [secret.clone(), format!(" 0x{} ", secret.to_uppercase())] {
        assert_eq!(ENTRY.recognize_key(&input), Some("32-byte hex key"));
        let from_hex = ENTRY.import_key(&input, None).unwrap();
        assert_eq!(ENTRY.export_key(&from_hex.material).unwrap().as_str(), BIP84_WIF);
    }
}

#[test]
fn an_uncompressed_wif_is_refused_and_another_networks_wif_is_not_read() {
    let secret = [7u8; 32];
    let uncompressed = uncompressed_wif(&secret, 0x80);
    assert!(matches!(ENTRY.import_key(&uncompressed, None), Err(KeyError::UncompressedKey)));
    assert_eq!(ENTRY.recognize_key(&uncompressed), Some("Bitcoin WIF key"));
    // Litecoin's, Dogecoin's, and Electrum 3.0's segwit version bytes belong to other
    // chains.
    for version in [0xb0, 0x9e, 0x81, 0x82] {
        let wif = wif_encode(&secret, version);
        assert!(
            matches!(ENTRY.import_key(&wif, None), Err(KeyError::UnknownFormat)),
            "{version:#x}"
        );
        assert_eq!(ENTRY.recognize_key(&wif), None, "{version:#x}");
    }
    let mut corrupted = String::from(BIP84_WIF);
    corrupted.pop();
    corrupted.push('X');
    assert!(matches!(ENTRY.import_key(&corrupted, None), Err(KeyError::UnknownFormat)));
    assert_eq!(ENTRY.recognize_key(&corrupted), None);
}

#[test]
fn input_in_no_key_format_is_refused() {
    for input in ["", "   ", "0x1234", "hello world there", MARKER] {
        assert!(matches!(ENTRY.import_key(input, None), Err(KeyError::UnknownFormat)), "{input:?}");
        assert_eq!(ENTRY.recognize_key(input), None, "{input:?}");
    }
    assert!(matches!(ENTRY.import_key(&"ff".repeat(32), None), Err(KeyError::InvalidSecretKey)));
}

#[test]
fn key_material_of_another_kind_is_refused() {
    let other = Secp256k1Key::from_secret_bytes(&[7; 32]).unwrap().key_material();
    let monero = KeyMaterial::new(
        KeyKind::MoneroSpend,
        other.with_bytes(|bytes| Zeroizing::new(bytes.to_vec())),
    );
    ENTRY.address(&monero, P2PKH).unwrap_err();
    ENTRY.export_key(&monero).unwrap_err();
    assert!(matches!(
        ENTRY.subaddress(&other, 0, 1),
        Err(KeyError::NoSubaddresses { chain: ChainId::Zcash })
    ));
}

#[test]
fn a_rejected_key_or_address_never_appears_in_its_error() {
    for input in [MARKER, MARKER_PHRASE] {
        let refused = ENTRY.import_key(input, None).expect_err("not a key");
        assert_redacted("import_key", input, &refused);
        let refused = ENTRY.validate_address(input).expect_err("not an address");
        assert_redacted("validate_address", input, &KeyError::from(refused));
    }
}
