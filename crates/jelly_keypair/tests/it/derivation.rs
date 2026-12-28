use jelly_core::{KeyError, KeyKind};
use jelly_keypair::{Seed, parse_path, test_util::test_seed};
use serde::Deserialize;

#[derive(Deserialize)]
struct PublishedKeys {
    account_xprv_path: String,
    account_xpub: String,
    bip84_pubkey_path: String,
    bip84_pubkey: String,
    bip86_x_only_path: String,
    bip86_x_only: String,
}

#[test]
fn the_seed_derives_the_published_bip84_and_bip86_keys() {
    let suite: PublishedKeys =
        serde_json::from_str(include_str!("../vectors/bip84_bip86.json")).unwrap();
    let seed = test_seed();
    assert_eq!(
        seed.xpub_at(&parse_path(&suite.account_xprv_path).unwrap()).unwrap(),
        suite.account_xpub
    );

    let bip84 = seed.secp256k1_at(&parse_path(&suite.bip84_pubkey_path).unwrap()).unwrap();
    assert_eq!(hex::encode(bip84.public_compressed()), suite.bip84_pubkey);
    let bip86 = seed.secp256k1_at(&parse_path(&suite.bip86_x_only_path).unwrap()).unwrap();
    assert_eq!(hex::encode(&bip86.public_compressed()[1..]), suite.bip86_x_only);
}

#[test]
fn each_kind_derives_thirty_two_bytes_of_its_own_scheme() {
    let seed = test_seed();
    let secp256k1 =
        seed.key_material_at(KeyKind::Secp256k1, &parse_path("m/44'/0'/0'/0/0").unwrap()).unwrap();
    let ed25519 = seed
        .key_material_at(KeyKind::Ed25519Seed, &parse_path("m/44'/501'/0'/0'").unwrap())
        .unwrap();
    let monero =
        seed.key_material_at(KeyKind::MoneroSpend, &parse_path("m/44'/128'/0'").unwrap()).unwrap();
    for (material, kind) in [
        (&secp256k1, KeyKind::Secp256k1),
        (&ed25519, KeyKind::Ed25519Seed),
        (&monero, KeyKind::MoneroSpend),
    ] {
        assert_eq!(material.kind(), kind);
        assert_eq!(material.len(), 32);
    }
    // Computed outside this crate.
    monero.with_bytes(|bytes| {
        assert_eq!(
            hex::encode(bytes),
            "8f2d521d4334f4d5d174c47aacb346e7633516416fae089d74ecfd0c389a6b08"
        );
    });
}

/// Trezor's scheme, from monero's `tests/trezor/trezor_tests.cpp`. The seeds are those of its
/// `m_device_seed` phrase, without a passphrase and with `a`.
#[test]
fn monero_derives_the_spend_keys_a_trezor_derives() {
    for (seed, spend) in [
        (
            "019a688cb29a48235e6b92dc557798eab567e60916e60711b87fceb15f2e26b7d52066515c1d14fdba5b92e44ee33b74b0cfebba1d545e61b34822410dd76cdd",
            "14821d0bc5659b24cafbc889dc4fc60785ee08b65d71c525f81eeaba4f3a570f",
        ),
        (
            "ca23c96aa8552adf211ebbe1d23f78670b5ffb541b5276e26db1b2c7943ae7b354b013805b1836390187a1a3d5915f109a0f7a67c4e4603bb451a5df12bb5931",
            "0b86cf0e71204ca3cdc389daf0bb1cf654ac7d54edfed68a9faf921ba140a708",
        ),
    ] {
        let bytes: [u8; Seed::LEN] = hex::decode(seed).unwrap().try_into().unwrap();
        let key = Seed::from_boxed(Box::new(bytes))
            .key_material_at(KeyKind::MoneroSpend, &parse_path("m/44'/128'/0'").unwrap())
            .unwrap();
        key.with_bytes(|bytes| assert_eq!(hex::encode(bytes), spend));
    }
}

#[test]
fn custom_paths_are_accepted_on_every_curve() {
    let seed = test_seed();
    for (kind, text) in [
        (KeyKind::Secp256k1, "m/1'/2/3'/4/5/6/7"),
        (KeyKind::Secp256k1, "m/44'/60'/9'/1/999"),
        (KeyKind::Ed25519Seed, "m/1'/2'/3'"),
        (KeyKind::MoneroSpend, "m/9'"),
        (KeyKind::Secp256k1, "m"),
    ] {
        let custom = seed.key_material_at(kind, &parse_path(text).unwrap()).expect("a key");
        let reference =
            seed.key_material_at(kind, &parse_path("m/44'/0'/0'").unwrap()).expect("a key");
        custom.with_bytes(|a| reference.with_bytes(|b| assert_ne!(a, b, "{kind:?} {text}")));
    }
}

#[test]
fn only_secp256k1_derives_through_a_normal_component() {
    let soft = parse_path("m/44'/501'/0'/0").unwrap();
    let seed = test_seed();
    for kind in [KeyKind::Ed25519Seed, KeyKind::MoneroSpend] {
        assert!(
            matches!(
                seed.key_material_at(kind, &soft),
                Err(KeyError::PathNotHardened { component: 3 })
            ),
            "{kind:?}"
        );
    }
    assert!(matches!(
        seed.key_material_at(KeyKind::Ed25519Seed, &parse_path("m/44'/607'/0").unwrap()),
        Err(KeyError::PathNotHardened { component: 2 })
    ));
    seed.key_material_at(KeyKind::Secp256k1, &soft).expect("a secp256k1 key");
}
