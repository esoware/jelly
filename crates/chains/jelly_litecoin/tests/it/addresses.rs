use jelly_core::{AddressError, ChainId};
use jelly_litecoin::ENTRY;
use jelly_utxo::test_util::assert_address_vectors;

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

#[test]
fn each_address_vector_gives_its_recorded_result() {
    assert_address_vectors(ENTRY, VECTORS_JSON, 6, 8);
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
        Err(AddressError::Malformed { chain: ChainId::Litecoin })
    );
}

/// The first has the 66 bytes of an MWEB address, and the length alone makes any bech32 decoder refuse
/// it. The other is LIP-0002's anyone-can-spend `ExtAddr`, this one from block 3235608.
#[test]
fn bug_an_mweb_address_is_refused_by_name() {
    for address in [
        "ltcmweb1qqfwtmurydewmf64rnrektuh20g8r6svm0cpnpcuuay4ammw2cnumcqmhftnlsk9fgy09aapyddcvvk4v2eyeszl9c9ufrwlvz7y4mgqgev6am6al",
        "ltc1g7gus7ahr39y36jvc6309uqv68zqtwm94tfd4nx0kgm5p23k296msh38ugn",
    ] {
        for spelling in [address.to_uppercase(), format!("litecoin:{address}?amount=1")] {
            let refused = ENTRY.validate_address(&spelling).unwrap_err();
            assert!(matches!(refused, AddressError::Refused { .. }), "{spelling}: {refused}");
            assert!(refused.to_string().contains("MWEB"), "{spelling}: {refused}");
        }
    }
}
