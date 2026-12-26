use jelly_core::{ChainId, KeyError, ScriptKind};
use jelly_dogecoin::ENTRY;
use jelly_utxo::test_util::{address_at, assert_address_vectors};

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

#[test]
fn each_address_vector_gives_its_recorded_result() {
    assert_address_vectors(ENTRY, VECTORS_JSON, 3, 2);
}

#[test]
fn p2pkh_is_the_only_flavor() {
    for (text, script) in [
        ("m/84'/3'/0'/0/0", ScriptKind::P2wpkh),
        ("m/49'/3'/0'/0/0", ScriptKind::P2shP2wpkh),
        ("m/86'/3'/0'/0/0", ScriptKind::P2tr),
    ] {
        assert!(
            matches!(
                address_at(ENTRY, text, None),
                Err(KeyError::ScriptUnsupported { chain: ChainId::Dogecoin, script: refused })
                    if refused == script
            ),
            "{text}"
        );
    }
}
