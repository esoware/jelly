use jelly_bitcoin::ENTRY;
use jelly_core::{AddressError, ChainId};
use jelly_utxo::test_util::assert_address_vectors;

const VECTORS_JSON: &str = include_str!("../vectors/addresses.json");

#[test]
fn each_address_vector_gives_its_recorded_result() {
    assert_address_vectors(ENTRY, VECTORS_JSON, 8, 11);
}

#[test]
fn bitcoin_tells_a_bad_checksum_from_another_networks_address() {
    let checksum = AddressError::Checksum { chain: ChainId::Bitcoin };
    let network = AddressError::WrongNetwork { chain: ChainId::Bitcoin };
    for (address, want) in [
        ("bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyv", checksum),
        ("1LqBGSKuX5yYUonjxT5qGfpUsXKYYWeabB", checksum),
        ("ltc1qjmxnz78nmc8nq77wuxh25n2es7rzm5c2rkk4wh", network),
        ("LUWPbpM43E2p7ZSh8cyTBEkvpHmr3cB8Ez", network),
    ] {
        assert_eq!(ENTRY.validate_address(address), Err(want), "{address}");
    }
}
