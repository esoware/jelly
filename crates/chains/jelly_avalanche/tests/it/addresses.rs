use jelly_avalanche::ENTRY;
use jelly_core::{AddressError, ChainId};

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
