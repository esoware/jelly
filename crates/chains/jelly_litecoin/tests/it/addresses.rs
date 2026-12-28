use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, ScriptKind, test_util::key_material_of,
};
use jelly_litecoin::{ENTRY, PARAMS};
use jelly_utxo::test_util::{address_at, assert_address_vectors};

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

#[test]
fn each_address_vector_gives_its_recorded_result() {
    assert_address_vectors(ENTRY, VECTORS_JSON, 5, 12);
}

#[test]
fn litecoin_pays_taproot_without_deriving_it() {
    let refused = |result: Result<String, KeyError>| {
        matches!(
            result,
            Err(KeyError::ScriptUnsupported { chain: ChainId::Litecoin, script: ScriptKind::P2tr })
        )
    };
    assert!(refused(address_at(ENTRY, "m/86'/2'/0'/0/0", None)));
    let key = key_material_of(KeyKind::Secp256k1, vec![0x46; 32]);
    assert!(refused(ENTRY.address(&key, Some(ScriptKind::P2tr))));
}

#[test]
fn a_bech32_address_is_read_in_either_case_and_written_in_lower() {
    let lower = "ltc1qjmxnz78nmc8nq77wuxh25n2es7rzm5c2rkk4wh";
    for spelling in [lower.to_owned(), lower.to_uppercase()] {
        assert_eq!(ENTRY.validate_address(&spelling).unwrap().value(), lower);
    }
    let mixed = format!("LTC1{}", &lower[4..]);
    assert_eq!(
        ENTRY.validate_address(&mixed),
        Err(AddressError::Malformed { chain: ChainId::Litecoin, position: 4 })
    );
}

/// LIP-0002's anyone-can-spend `ExtAddr`, this one from block 3235608.
#[test]
fn bug_an_mweb_extension_address_is_refused_as_a_recipient() {
    let extension = "ltc1g7gus7ahr39y36jvc6309uqv68zqtwm94tfd4nx0kgm5p23k296msh38ugn";
    assert!(PARAMS.canonical(extension).is_err(), "{extension} should be refused");
}
