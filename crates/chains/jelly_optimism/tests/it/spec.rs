use jelly_core::TokenId;
use jelly_optimism::PARAMS;

#[test]
fn op_mainnet_charges_an_l1_data_fee() {
    const { assert!(PARAMS.has_l1_data_fee, "the OP Stack charges L1 data apart from gas") };
}

#[test]
fn no_token_is_a_bridged_copy() {
    let bridged = [
        "0x7F5c764cBc14f9669B88837ca1490cCa17c31607",
        "0x94b008aA00579c1307B0EF2c499aD98a8ce58e58",
    ];
    for token in TokenId::on(PARAMS.chain) {
        assert!(!bridged.contains(&token.contract()), "{token:?} is the bridged USDC.e or USDT");
    }
}
