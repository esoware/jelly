use jelly_arbitrum::ENTRY;
use jelly_core::{AddressError, ChainId};
use jelly_evm::test_util::PAYEE;

#[test]
fn a_payment_request_pays_its_address_only_on_arbitrum() {
    for uri in [
        format!("ethereum:{}", PAYEE.to_lowercase()),
        format!("ethereum:pay-{PAYEE}@42161?value=1e18"),
        format!("ethereum:{PAYEE}@0xa4b1"),
    ] {
        let address = ENTRY.validate_address(&uri).unwrap();
        assert_eq!(address.value(), PAYEE, "{uri}");
        assert_eq!(address.chain(), ChainId::Arbitrum, "{uri}");
    }
    assert_eq!(
        ENTRY.validate_address(&format!("ethereum:{PAYEE}@1")),
        Err(AddressError::WrongNetwork { chain: ChainId::Arbitrum })
    );
    assert_eq!(
        ENTRY.validate_address("0x5aAeb6053f3E94C9b9A09f33669435E7Ef1BeAed"),
        Err(AddressError::Checksum { chain: ChainId::Arbitrum }),
        "one character's case flipped"
    );
}
