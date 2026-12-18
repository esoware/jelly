use std::collections::BTreeSet;
use std::time::Duration;

use jelly_bsc::{ENTRY, PARAMS, SPEC};
use jelly_core::{ChainId, TokenId, Transport};
use jelly_net::DefaultEndpoints;

#[test]
fn the_spec_declares_bnb_smart_chain_as_the_rest_of_the_wallet_sees_it() {
    assert_eq!(SPEC.chain, ChainId::Bsc);
    assert_eq!(SPEC.settled_confirmations, 3);
    assert_eq!(SPEC.explorer_tx_url, Some("https://bscscan.com/tx/{txid}"));
    assert_eq!(SPEC.explorer_address_url, Some("https://bscscan.com/address/{address}"));
    assert_eq!(*ENTRY.spec(), SPEC);
}

#[test]
fn the_params_carry_the_eip_155_chain_id_and_bnb_smart_chains_figures() {
    assert_eq!(PARAMS.chain, SPEC.chain);
    assert_eq!(PARAMS.chain_id, 56, "0x38, as the endpoint file says");
    assert_eq!(PARAMS.symbol(), "BNB", "the ticker, never the string BSC");
    assert_eq!(PARAMS.token_standard, "BEP-20");
    assert_eq!(PARAMS.block_millis, 450);
    assert_eq!(PARAMS.confirmations_target, 15);
    assert_eq!(PARAMS.indexer_lag_blocks(), 8_000);
    assert_eq!(PARAMS.watch_floor, Duration::from_secs(6));
    assert_eq!(
        PARAMS.tokens,
        [
            TokenId::LinkBep20,
            TokenId::WethBep20,
            TokenId::EnaBep20,
            TokenId::UsdtBep20,
            TokenId::UsdcBep20,
            TokenId::XautBep20
        ]
    );
    for token in PARAMS.tokens {
        assert_eq!(token.chain(), ChainId::Bsc, "{token:?}");
    }
    const { assert!(!PARAMS.has_native_transfer_logs, "BNB moves without a log") };
    const { assert!(!PARAMS.has_l1_data_fee, "every cost is gas") };
    const { assert!(!PARAMS.has_keyless_history, "Etherscan serves BNB Smart Chain with a key") };

    assert_eq!(PARAMS.fee_history_blocks, 100);
    assert_eq!(PARAMS.min_priority_fee_wei, 50_000_000);
    assert_eq!(PARAMS.max_priority_fee_wei, None);
    assert_eq!(PARAMS.backfill_floor, 176_416);
    assert_eq!(PARAMS.log_window_blocks, 1_000);
}

#[test]
fn the_shipped_endpoints_use_exactly_the_specs_transports() {
    let file: DefaultEndpoints = serde_json::from_str(ENTRY.default_endpoints()).unwrap();
    assert_eq!(file.chain, SPEC.chain);
    let used: BTreeSet<Transport> =
        file.endpoints.iter().map(|endpoint| endpoint.transport).collect();
    let declared: BTreeSet<Transport> = SPEC.transports.iter().copied().collect();
    assert_eq!(used, declared);
}
