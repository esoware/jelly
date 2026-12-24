use jelly_avalanche::{PARAMS, SPEC, build};
use jelly_evm::test_util::{ListedPayment, assert_one_pass_lists};

/// A payment on the C-Chain's first day, 23 September 2020.
const PAYMENT: ListedPayment = ListedPayment {
    txid: "0xf2842bb5762dced8c3ea4995fef202b719d909a325698b9a5aab9a6655c8fed4",
    block: 5,
    timestamp: "1600866891",
    from: "0xfa76df8588c1033b671d1861e0e5bde3c26040c7",
    to: "0xB8b5A87d1C05676F1F966Da49151fA54DbE68c33",
    value: "100000000000000000",
    gas_price: "470000000000",
};

#[tokio::test]
async fn bug_avax_received_before_the_oldest_listed_token_is_in_the_history() {
    assert_one_pass_lists(&SPEC, &PARAMS, build, 0x0632_bbd3, PAYMENT).await;
}
