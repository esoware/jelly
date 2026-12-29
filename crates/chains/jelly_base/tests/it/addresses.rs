use jelly_base::ENTRY;
use jelly_core::{AddressError, ChainId};
use jelly_evm::test_util::PAYEE;

#[test]
fn a_payment_request_pays_its_address_only_on_base() {
    for uri in [
        format!("ethereum:{}", PAYEE.to_lowercase()),
        format!("ethereum:pay-{PAYEE}@8453?value=1e18"),
        format!("ethereum:{PAYEE}@0x2105"),
    ] {
        let address = ENTRY.validate_address(&uri).unwrap();
        assert_eq!(address.value(), PAYEE, "{uri}");
        assert_eq!(address.chain(), ChainId::Base, "{uri}");
    }
    assert_eq!(
        ENTRY.validate_address(&format!("ethereum:{PAYEE}@1")),
        Err(AddressError::WrongNetwork { chain: ChainId::Base })
    );
    assert_eq!(
        ENTRY.validate_address("0x5aAeb6053f3E94C9b9A09f33669435E7Ef1BeAed"),
        Err(AddressError::Checksum { chain: ChainId::Base }),
        "one character's case flipped"
    );
}
