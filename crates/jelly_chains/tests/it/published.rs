use jelly_chains::chains;
use jelly_core::{ChainId, KeyKind, ScriptKind, test_util::key_material};
use jelly_keypair::{Secp256k1Key, parse_path};
use jelly_mnemonic::Mnemonic;

/// From wallet-core's `CoinAddressDerivationTests.cpp`, whose key is 32 bytes of 0x46. It has no
/// Monero address.
const fn address_of_the_shared_key(chain: ChainId) -> Option<(&'static str, Option<ScriptKind>)> {
    let row = match chain {
        ChainId::Bitcoin => "bc1qhkfq3zahaqkkzx5mjnamwjsfpq2jk7z00ppggv",
        ChainId::Litecoin => "ltc1qhkfq3zahaqkkzx5mjnamwjsfpq2jk7z0tamvsu",
        ChainId::Dogecoin => "DNRTC6GZ5evmM7BZWwPqF54fyDqUqULMyu",
        ChainId::BitcoinCash => "bitcoincash:qz7eyzytkl5z6cg6nw20hd62pyyp22mcfuardfd2vn",
        ChainId::Zcash => "t1b9xfAk3kZp5Qk3rinDPq7zzLkJGHTChDS",
        ChainId::Ethereum
        | ChainId::Arbitrum
        | ChainId::Base
        | ChainId::Optimism
        | ChainId::Bsc
        | ChainId::Polygon
        | ChainId::Avalanche => "0x9d8A62f656a8d1615C1294fd71e9CFb3E4855A4F",
        ChainId::Solana => "H4JcMPicKkHcxxDjkyyrLoQj7Kcibd9t815ak4UvTr9M",
        ChainId::Tron => "TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp",
        ChainId::Xrp => "rJHMeqKu8Ep7Fazx8MQG6JunaafBXz93YQ",
        ChainId::Ton => {
            let address = "UQAoYT8nMLfeNh6h0uIoK_wLm9JkvxiGxJDr6GRXJGu2Zked";
            return Some((address, Some(ScriptKind::TonV4r2)));
        }
        ChainId::Monero => return None,
    };
    Some((row, None))
}

#[test]
fn one_private_key_gives_wallet_cores_address_on_every_chain() {
    for chain in ChainId::ALL {
        let Some((address, script)) = address_of_the_shared_key(chain) else {
            continue;
        };
        let spec = chains().spec(chain);
        let script = spec.resolve_script(None, script).unwrap();
        let derived = chains().entry(chain).address(&key_material(spec.key_kind, 0x46), script);
        assert_eq!(derived.unwrap(), address, "{chain:?}");
    }
}

/// From wallet-core's `TWDogeTests.cpp`, `TWLitecoinTests.cpp`, and `TWZcashAddressTests.cpp`.
#[test]
fn published_addresses_give_their_published_scripts() {
    for (chain, address, script) in [
        (
            ChainId::Dogecoin,
            "DLSSSUS3ex7YNDACJDxMER1ZMW579Vy8Zy",
            "76a914a7d191ec42aa113e28cd858cceaa7c733ba2f77788ac",
        ),
        (
            ChainId::Dogecoin,
            "AETZJzedcmLM2rxCM6VqCGF3YEMUjA3jMw",
            "a914f191149f72f235548746654f5b473c58258f7fb687",
        ),
        (
            ChainId::Litecoin,
            "LgKiekick9Ka7gYoYzAWGrEq8rFBJzYiyf",
            "76a914e771c6695c5dd189ccc4ef00cd0f3db3096d79bd88ac",
        ),
        (
            ChainId::Litecoin,
            "MHhghmmCTASDnuwpgsPUNJVPTFaj61GzaG",
            "a9146b85b3dac9340f36b9d32bbacf2ffcb0851ef17987",
        ),
        (
            ChainId::Zcash,
            "t1bjVPEY8NbpGxT2PgayX3HevfJ2YU5X2DS",
            "76a914c3e968851fdb2bb943662befdb8b8573ecd4d08e88ac",
        ),
        (
            ChainId::Zcash,
            "t3gQDEavk5VzAAHK8TrQu2BWDLxEiF1unBm",
            "a914ef8b3e86db855eb48bcf0b7585a90b6b9ece75c087",
        ),
    ] {
        let paid = chains().entry(chain).codec().script_pubkey(address).unwrap();
        assert_eq!(hex::encode(paid), script, "{address}");
        assert_eq!(chains().validate_address(chain, address).unwrap().value(), address);
    }
}

/// From wallet-core's `solana_address.rs`. A Solana address has no checksum, so these are all the
/// checks there are.
#[test]
fn a_solana_address_is_checked_by_its_length_and_alphabet() {
    let valid = "2gVkYWexTHR5Hb2aLeQN3tnngvWzisFKXDUPrgMHpdST";
    let validated = chains().validate_address(ChainId::Solana, valid).unwrap();
    assert_eq!(validated.value(), valid);
    assert_eq!(
        hex::encode(bs58::decode(valid).into_vec().unwrap()),
        "18f9d8d877393bbbe8d697a8a2e52879cc7e84f467656d1cce6bab5a8d2637ec"
    );
    for invalid in [
        "2gVkYWexTHR5Hb2aLeQN3tnngvWzisFKXDUPrgMHpdSl",
        "2gVkYWexTHR5Hb2aLeQN3tnngvWzisFKXDUPrgMHpd",
    ] {
        let refused = chains().validate_address(ChainId::Solana, invalid);
        assert!(refused.is_err(), "{invalid}: {refused:?}");
    }
}

/// From xrpl.js's `wallet/index.test.ts`.
#[test]
fn the_phrase_xrpl_js_publishes_gives_its_key_at_the_default_path() {
    const PHRASE: &str =
        "assault rare scout seed design extend noble drink talk control guitar quote";
    let spec = chains().spec(ChainId::Xrp);
    let path = parse_path(&spec.default_path.replace("{index}", "0")).unwrap();
    assert_eq!(path.to_string(), "44'/144'/0'/0/0");
    let seed = Mnemonic::parse(PHRASE).unwrap().to_seed("");
    let key = seed.key_material_at(spec.key_kind, &path).unwrap();
    assert_eq!(
        key.with_bytes(|secret| hex::encode_upper(secret)),
        "13FC461CA5799F1357C8130AF703CBA7E9C28E072C6CA8F7DEF8601CDE98F394"
    );
    assert_eq!(
        hex::encode_upper(Secp256k1Key::try_from(&key).unwrap().public_compressed()),
        "035953FCD81D001CF634EB44A87940F3F98ADF2483D09C914BAED0539BE50F385D"
    );
}

/// From wallet-core's `HDWalletTests.cpp`. The key at `m/44'` starts with a zero byte, and
/// dropping it gives another address.
#[test]
fn a_parent_key_with_a_leading_zero_byte_keeps_it() {
    const PHRASE: &str = "name dash bleak force moral disease shine response menu rescue more will";
    let seed = Mnemonic::parse(PHRASE).unwrap().to_seed("");
    let key_at =
        |path: &str| seed.key_material_at(KeyKind::Secp256k1, &parse_path(path).unwrap()).unwrap();
    assert!(key_at("m/44'").with_bytes(|secret| secret[0] == 0), "the vector tests nothing");
    assert_eq!(
        chains().entry(ChainId::Ethereum).address(&key_at("m/44'/60'"), None).unwrap(),
        "0x0ba17e928471c64AaEaf3ABfB3900EF4c27b380D"
    );
}
