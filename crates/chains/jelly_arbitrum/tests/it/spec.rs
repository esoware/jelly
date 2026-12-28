use jelly_arbitrum::PARAMS;
use jelly_core::TokenId;

#[test]
fn no_token_is_the_bridged_usdc() {
    let bridged_usdc = "0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8";
    for token in TokenId::on(PARAMS.chain) {
        assert_ne!(token.contract(), bridged_usdc, "{token:?} is the bridged USDC.e");
    }
}
