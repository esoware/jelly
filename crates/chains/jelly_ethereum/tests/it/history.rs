use jelly_ethereum::{PARAMS, SPEC, build};
use jelly_evm::test_util::{ListedPayment, assert_one_pass_lists};

/// Ethereum's first transaction, of 7 August 2015.
const PAYMENT: ListedPayment = ListedPayment {
    txid: "0x5c504ed432cb51138bcf09aa5e8a410dd4a1e204ef84bfed1be16dfba1b22060",
    block: 46_147,
    timestamp: "1438918233",
    from: "0xa1e4380a3b1f749673e270229993ee55f35663b4",
    to: "0x5DF9B87991262F6BA471F09758CDE1c0FC1De734",
    value: "31337",
    gas_price: "50000000000000",
};

#[tokio::test]
async fn bug_ether_received_before_the_oldest_listed_token_is_in_the_history() {
    assert_one_pass_lists(&SPEC, &PARAMS, build, 0x0197_6d63, PAYMENT).await;
}
