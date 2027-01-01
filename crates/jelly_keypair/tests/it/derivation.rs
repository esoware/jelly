use jelly_core::{AccountKeyFormat, KeyError, KeyKind};
use jelly_keypair::{
    Secp256k1Key, Seed, parse_path,
    test_util::{key_at, test_seed},
};
use serde::Deserialize;

const TEST_PHRASE_SEED: &str = "5eb00bbddcf069084889a8ab9155568165f5c453ccb85e70811aaed6f6da5fc19a5ac40b389cd370d086206dec8aa6c43daea6690f20ad3d8d48b2d2ce9e38e4";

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

    let bip84 = Secp256k1Key::try_from(&key_at(&suite.bip84_pubkey_path)).unwrap();
    assert_eq!(hex::encode(bip84.public_compressed()), suite.bip84_pubkey);
    let bip86 = Secp256k1Key::try_from(&key_at(&suite.bip86_x_only_path)).unwrap();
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

fn account_key(seed_hex: &str, path: &str, format: AccountKeyFormat) -> String {
    let mut bytes = Box::new([0; Seed::LEN]);
    hex::decode_to_slice(seed_hex, bytes.as_mut_slice()).expect("a seed is hex");
    let account = parse_path(path).expect("a path");
    Seed::from_boxed(bytes).account_key_at(&account, format).expect("an account key")
}

/// Each seed is the BIP-39 seed of the phrase its source gives.
#[test]
fn an_account_key_names_its_address_type_as_other_wallets_do() {
    for (seed, path, version, account_key_text) in [
        // BIP-84.
        (
            TEST_PHRASE_SEED,
            "m/84'/0'/0'",
            [0x04, 0xb2, 0x47, 0x46],
            "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs",
        ),
        // `test_bip39_seed_bip49_p2sh_segwit` in Electrum's `test_wallet_vertical.py`.
        (
            "1bd2baff3222cf0a49835007588c6a7f2895f1560b58356023c4bf92ed75107856fc6819558f260a9ccddf9511251cb398f5487ec2938d355a93a0ae50823eb9",
            "m/49'/0'/0'",
            [0x04, 0x9d, 0x7c, 0xb2],
            "ypub6XDth9u8DzXV1tcpDtoDKMf6kVMaVMn1juVWEesTshcX4zUVvfNgjPJLXrD9N7AdTLnbHFL64KmBn3SNaTe69iZYbYCqLCCNPZKbLz9niQ4",
        ),
        // `HDWallet.DeriveDoge` in wallet-core's `TWHDWalletTests.cpp`.
        (
            "7ae6f661157bda6492f6162701e570097fc726b6235011ea5ad09bf04986731ed4d92bc43cbdee047b60ea0dd1b1fa4274377c9bf5bd14ab1982c272d8076f29",
            "m/44'/3'/0'",
            [0x02, 0xfa, 0xca, 0xfd],
            "dgub8rjvUmFc6cqR6NRBEj2FBZCHUDUrykPyv24Vea6bCsPex5PzNFrRtr4KN37XgwuVzzC2MikJRW2Ddcp99Ehsqp2iaU4eerNCJVruKxz6Gci",
        ),
    ] {
        assert_eq!(account_key(seed, path, AccountKeyFormat::Xpub { version }), account_key_text);
    }
}

/// The account key is BIP-86's.
#[test]
fn a_taproot_account_is_a_descriptor() {
    assert_eq!(
        account_key(
            TEST_PHRASE_SEED,
            "m/86'/0'/0'",
            AccountKeyFormat::Xpub { version: [0x04, 0x88, 0xb2, 0x1e] }
        ),
        "xpub6BgBgsespWvERF3LHQu6CnqdvfEvtMcQjYrcRzx53QJjSxarj2afYWcLteoGVky7D3UKDP9QyrLprQ3VCECoY49yfdDEHGCtMMj92pReUsQ"
    );
    assert_eq!(
        account_key(TEST_PHRASE_SEED, "m/86'/0'/0'", AccountKeyFormat::TaprootDescriptor),
        "tr([73c5da0a/86'/0'/0']xpub6BgBgsespWvERF3LHQu6CnqdvfEvtMcQjYrcRzx53QJjSxarj2afYWcLteoGVky7D3UKDP9QyrLprQ3VCECoY49yfdDEHGCtMMj92pReUsQ/<0;1>/*)#kjk9q86c"
    );
}
