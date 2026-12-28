//! Every expectation here comes from a published specification, a chain's own
//! constants, or two independent implementations agreeing.

use bitcoin::hashes::Hash as _;
use bitcoin::opcodes::all::{OP_EQUAL, OP_HASH256};
use bitcoin::{Network, ScriptBuf, WScriptHash};
use jelly_core::{Amount, ScriptKind};
use jelly_utxo::{DustRule, UtxoParams, test_util::test_key};
use serde::Deserialize;

use crate::common::{BITCOIN, BITCOIN_CASH, DOGECOIN, LITECOIN, TABLES};

const DUST: &str = include_str!("../vectors/dust.json");

fn params_of(name: &str) -> Option<UtxoParams> {
    match name {
        "bitcoin" => Some(BITCOIN),
        "litecoin" => Some(LITECOIN),
        "bitcoin_cash" => Some(BITCOIN_CASH),
        "dogecoin" => Some(DOGECOIN),
        _ => None,
    }
}

fn scripts() -> Vec<(&'static str, ScriptBuf)> {
    let mut scripts = Vec::new();
    for (name, kind) in [
        ("p2pkh", ScriptKind::P2pkh),
        ("p2sh", ScriptKind::P2shP2wpkh),
        ("p2wpkh", ScriptKind::P2wpkh),
    ] {
        scripts.push((name, test_key(&BITCOIN, kind, 1).script_pubkey()));
    }
    scripts.push(("p2wsh", ScriptBuf::new_p2wsh(&WScriptHash::hash(&[0x51]))));
    scripts.push(("p2tr", test_key(&BITCOIN, ScriptKind::P2tr, 1).script_pubkey()));
    scripts
}

fn p2sh32() -> ScriptBuf {
    ScriptBuf::builder()
        .push_opcode(OP_HASH256)
        .push_slice([0x51; 32])
        .push_opcode(OP_EQUAL)
        .into_script()
}

mod dust {
    use super::*;

    #[derive(Deserialize)]
    struct File {
        chains: Vec<Chain>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Chain {
        #[serde(rename = "chain")]
        id: String,
        dust_relay_sat_per_kwu: Option<u64>,
        fixed_dust: Option<u64>,
        thresholds: Vec<Threshold>,
    }

    #[derive(Deserialize)]
    struct Threshold {
        script: String,
        value: u64,
    }

    #[test]
    fn the_dust_table_matches_every_chain() {
        let file: File = serde_json::from_str(DUST).unwrap();
        assert_eq!(file.chains.len(), 4);
        let mut scripts = scripts();
        scripts.push(("p2sh32", p2sh32()));
        for chain in &file.chains {
            let params = params_of(&chain.id).expect("a chain the fixtures know");
            match params.dust {
                DustRule::RelayFee(rate) => {
                    assert_eq!(
                        Some(rate.sat_per_kwu()),
                        chain.dust_relay_sat_per_kwu,
                        "{}",
                        chain.id
                    );
                }
                DustRule::Fixed(limit) => {
                    let fixed = chain.fixed_dust.map(u128::from);
                    assert_eq!(Some(limit.base_units()), fixed, "{}", chain.id);
                }
            }
            assert!(!chain.thresholds.is_empty(), "{}", chain.id);
            for entry in &chain.thresholds {
                let script = scripts
                    .iter()
                    .find(|(name, _)| *name == entry.script)
                    .map(|(_, script)| script)
                    .expect("a script the fixtures know");
                let address = params.address_of(script.as_script()).expect("the chain pays it");
                assert_eq!(params.script_pubkey(&address).unwrap(), *script, "{}", chain.id);
                assert_eq!(
                    params.dust_threshold(script.as_script()),
                    Amount::from(entry.value),
                    "{} {}",
                    chain.id,
                    entry.script
                );
            }
        }
    }
}

mod addresses {
    use super::*;

    #[test]
    fn bitcoin_renders_every_standard_script_the_way_the_bitcoin_crate_does() {
        for (name, script) in scripts() {
            let expected =
                bitcoin::Address::from_script(script.as_script(), Network::Bitcoin).unwrap();
            assert_eq!(
                BITCOIN.address_of(script.as_script()),
                Some(expected.to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn the_chains_without_segwit_render_their_own_forms_and_no_witness_program() {
        let scripts = scripts();
        let script = |name: &str| {
            scripts.iter().find(|(entry, _)| *entry == name).map(|(_, script)| script.clone())
        };
        for name in ["p2wpkh", "p2wsh", "p2tr"] {
            let witness = script(name).unwrap();
            assert_eq!(BITCOIN_CASH.address_of(witness.as_script()), None, "{name}");
            assert_eq!(DOGECOIN.address_of(witness.as_script()), None, "{name}");
        }
        let rendered = |params: &UtxoParams, script: &ScriptBuf| {
            let address = params.address_of(script.as_script()).unwrap();
            assert_eq!(params.script_pubkey(&address).unwrap(), *script, "{address}");
            address
        };
        assert!(rendered(&BITCOIN_CASH, &script("p2pkh").unwrap()).starts_with("bitcoincash:q"));
        assert!(rendered(&BITCOIN_CASH, &script("p2sh").unwrap()).starts_with("bitcoincash:p"));
        assert!(rendered(&BITCOIN_CASH, &p2sh32()).starts_with("bitcoincash:p"));
        assert!(rendered(&DOGECOIN, &script("p2pkh").unwrap()).starts_with('D'));
        let script_hash = rendered(&DOGECOIN, &script("p2sh").unwrap());
        assert!(script_hash.starts_with(['9', 'A']), "{script_hash}");
        assert_eq!(DOGECOIN.address_of(p2sh32().as_script()), None);
        assert_eq!(BITCOIN.address_of(p2sh32().as_script()), None);
    }

    /// From Electrum-LTC's and Electron Cash's `test_transaction.py`.
    const NEAR_MISSES: [(&str, &str); 5] = [
        ("0013751e76e8199196d454941c45d1b3a323f1433b", "a 19-byte version zero program"),
        ("76a9130000000000000000000000000000000000000088ac", "a 19-byte P2PKH hash"),
        ("a912f47c8954e421031ad04ecd8e7752c947920687", "an 18-byte P2SH hash"),
        ("76a94c14aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa88ac", "a non-minimal P2PKH push"),
        ("a94c14aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa87", "a non-minimal P2SH push"),
    ];

    #[test]
    fn a_script_with_no_address_renders_as_nothing() {
        let mut scripts = vec![
            (ScriptBuf::new(), "an empty script"),
            (ScriptBuf::new_op_return([1u8, 2, 3]), "a data output"),
            (ScriptBuf::from(vec![0x51, 0x51]), "two opcodes"),
        ];
        scripts.extend(
            NEAR_MISSES.map(|(script, name)| (ScriptBuf::from(hex::decode(script).unwrap()), name)),
        );
        for params in TABLES {
            for (script, name) in &scripts {
                assert_eq!(params.address_of(script), None, "{}: {name}", params.chain);
            }
        }
    }
}
