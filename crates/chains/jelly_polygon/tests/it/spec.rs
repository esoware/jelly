use jelly_core::TokenId;
use jelly_polygon::PARAMS;

#[test]
fn the_lowest_priority_fee_is_bors_floor() {
    assert_eq!(PARAMS.min_priority_fee_wei, 25_000_000_000, "Bor's 25 gwei floor");
}

#[test]
fn no_token_is_a_bridged_copy() {
    let bridged = [
        "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174",
        "0x8f3Cf7ad23Cd3CaDbD9735AFf958023239c6A063",
        "0x553d3D295e0f695B9228246232eDF400ed3560B5",
    ];
    for token in TokenId::on(PARAMS.chain) {
        assert!(!bridged.contains(&token.contract()), "{token:?} is a bridged copy");
    }
}
