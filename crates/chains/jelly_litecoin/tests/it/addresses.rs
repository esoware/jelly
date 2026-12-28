use jelly_core::{
    AddressError, ChainId, KeyError, KeyKind, ScriptKind, test_util::key_material_of,
};
use jelly_litecoin::ENTRY;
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

/// Both encode two public keys, 66 bytes, as Litecoin Core's `key_io.cpp` does. The length alone
/// makes any bech32 decoder refuse them.
const MWEB_ADDRESSES: [&str; 2] = [
    "ltcmweb1qqfwtmurydewmf64rnrektuh20g8r6svm0cpnpcuuay4ammw2cnumcqmhftnlsk9fgy09aapyddcvvk4v2eyeszl9c9ufrwlvz7y4mgqgev6am6al",
    "ltcmweb1qqfumuen7l8wthtz45p3ftn58pvrs9xlumvkuu2xet8egzkcklqtesqnehen8a7wuhwk9tgrzjh8gwzc8q2dlekedec5djk0js9d3d7qhnqat7pqw",
];
/// LIP-0002's anyone-can-spend `ExtAddr`, this one from block 3235608.
const MWEB_EXTENSION: &str = "ltc1g7gus7ahr39y36jvc6309uqv68zqtwm94tfd4nx0kgm5p23k296msh38ugn";

#[test]
fn bug_an_mweb_address_is_refused_by_name_wherever_it_is_entered() {
    for address in MWEB_ADDRESSES.into_iter().chain([MWEB_EXTENSION]) {
        for spelling in [
            address.to_owned(),
            address.to_uppercase(),
            format!("  {address}  "),
            format!("litecoin:{address}?amount=1"),
        ] {
            for refused in [
                ENTRY.validate_address(&spelling).unwrap_err(),
                ENTRY.payment_target(&spelling).unwrap_err(),
                ENTRY.contact_address(&spelling).unwrap_err(),
            ] {
                assert!(matches!(refused, AddressError::Refused { .. }), "{spelling}: {refused}");
                assert!(refused.to_string().contains("MWEB"), "{spelling}: {refused}");
            }
        }
        assert_eq!(ENTRY.codec().script_pubkey(address), None, "nothing pays {address}");
    }
}
