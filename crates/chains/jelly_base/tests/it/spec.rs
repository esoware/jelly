use std::time::Duration;

use jelly_base::PARAMS;
use jelly_core::TokenId;

#[test]
fn bug_an_hour_of_blocks_is_read_again_for_a_transfer_the_service_lists_late() {
    let reread = Duration::from_millis(200 * PARAMS.indexer_lag_blocks());
    assert!(reread >= Duration::from_hours(1), "an hour should be read again, not {reread:?}");
}

#[test]
fn no_token_is_the_bridged_usdc() {
    let bridged_usdc = "0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA";
    for token in TokenId::on(PARAMS.chain) {
        assert_ne!(token.contract(), bridged_usdc, "{token:?} is the bridged USDbC");
    }
}
