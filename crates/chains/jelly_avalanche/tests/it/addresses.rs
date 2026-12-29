use jelly_avalanche::ENTRY;
use jelly_core::{AddressError, ChainId};
use jelly_evm::test_util::PAYEE;

#[test]
fn a_payment_request_pays_its_address_only_on_the_c_chain() {
    for uri in [
        format!("ethereum:{}", PAYEE.to_lowercase()),
        format!("ethereum:pay-{PAYEE}@43114?value=1e18"),
        format!("ethereum:{PAYEE}@0xa86a"),
    ] {
        let address = ENTRY.validate_address(&uri).unwrap();
        assert_eq!(address.value(), PAYEE, "{uri}");
        assert_eq!(address.chain(), ChainId::Avalanche, "{uri}");
    }
    assert_eq!(
        ENTRY.validate_address(&format!("ethereum:{PAYEE}@1")),
        Err(AddressError::WrongNetwork { chain: ChainId::Avalanche })
    );
    assert_eq!(
        ENTRY.validate_address("0x5aAeb6053f3E94C9b9A09f33669435E7Ef1BeAed"),
        Err(AddressError::Checksum { chain: ChainId::Avalanche }),
        "one character's case flipped"
    );
}

#[test]
fn an_x_chain_or_p_chain_address_is_refused() {
    let bech32 = "avax1npvwllfr9dqr8erajqqr6s0vxnk2ak55ujlzx8";
    for input in [format!("X-{bech32}"), format!("P-{bech32}"), bech32.to_owned()] {
        assert_eq!(
            ENTRY.validate_address(&input),
            Err(AddressError::WrongLength { chain: ChainId::Avalanche }),
            "{input}"
        );
    }
}
