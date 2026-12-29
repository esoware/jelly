use jelly_core::{AddressError, ChainId};
use jelly_evm::test_util::PAYEE;
use jelly_optimism::ENTRY;

#[test]
fn a_payment_request_pays_its_address_only_on_op_mainnet() {
    for uri in [
        format!("ethereum:{}", PAYEE.to_lowercase()),
        format!("ethereum:pay-{PAYEE}@10?value=1e18"),
        format!("ethereum:{PAYEE}@0xa"),
    ] {
        let address = ENTRY.validate_address(&uri).unwrap();
        assert_eq!(address.value(), PAYEE, "{uri}");
        assert_eq!(address.chain(), ChainId::Optimism, "{uri}");
    }
    assert_eq!(
        ENTRY.validate_address(&format!("ethereum:{PAYEE}@1")),
        Err(AddressError::WrongNetwork { chain: ChainId::Optimism })
    );
    assert_eq!(
        ENTRY.validate_address("0x5aAeb6053f3E94C9b9A09f33669435E7Ef1BeAed"),
        Err(AddressError::Checksum { chain: ChainId::Optimism }),
        "one character's case flipped"
    );
}
