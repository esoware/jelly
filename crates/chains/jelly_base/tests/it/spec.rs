use std::collections::BTreeSet;
use std::time::Duration;

use jelly_base::{ENTRY, PARAMS, SPEC};
use jelly_core::{ChainId, TokenId, Transport};
use jelly_net::DefaultEndpoints;

#[test]
fn the_spec_declares_base_as_the_rest_of_the_wallet_sees_it() {
    assert_eq!(SPEC.chain, ChainId::Base);
    assert_eq!(SPEC.settled_confirmations, 1);
    assert_eq!(SPEC.explorer_tx_url, Some("https://basescan.org/tx/{txid}"));
    assert_eq!(SPEC.explorer_address_url, Some("https://basescan.org/address/{address}"));
    assert_eq!(*ENTRY.spec(), SPEC);
}

#[test]
fn the_params_carry_the_eip_155_chain_id_and_bases_figures() {
    assert_eq!(PARAMS.chain, SPEC.chain);
    assert_eq!(PARAMS.chain_id, 8_453, "0x2105, as the endpoint file says");
    assert_eq!(PARAMS.symbol(), "ETH", "gas is paid in ether");
    assert_eq!(PARAMS.token_standard, "ERC-20");
    assert_eq!(PARAMS.block_millis, 2_000);
    assert_eq!(PARAMS.confirmations_target, 10);
    assert_eq!(PARAMS.indexer_lag_blocks(), 1_800);
    assert_eq!(PARAMS.watch_floor, Duration::from_secs(6));
    const { assert!(!PARAMS.has_native_transfer_logs, "ether moves without a log") };
    const { assert!(PARAMS.has_l1_data_fee, "the OP Stack charges L1 data apart from gas") };
    const { assert!(!PARAMS.has_keyless_history, "Etherscan serves Base with a key") };

    assert_eq!(PARAMS.fee_history_blocks, 30);
    assert_eq!(PARAMS.min_priority_fee_wei, 1_000_000, "op-geth's suggested 0.001 gwei");
    assert_eq!(PARAMS.max_priority_fee_wei, None);
    assert_eq!(PARAMS.backfill_floor, 0, "the WETH predeploy is in genesis");
    assert_eq!(PARAMS.log_window_blocks, 10_000);
}

/// Base has made a block every 200 milliseconds since its Denim upgrade of 5 November 2026.
#[test]
fn bug_an_hour_of_blocks_is_read_again_for_a_transfer_the_service_lists_late() {
    let reread = Duration::from_millis(200 * PARAMS.indexer_lag_blocks());
    assert!(reread >= Duration::from_hours(1), "an hour should be read again, not {reread:?}");
}

#[test]
fn the_tokens_are_coins_carried_elsewhere_with_no_bridged_real_world_asset() {
    assert_eq!(
        PARAMS.tokens,
        [
            TokenId::LinkBase,
            TokenId::WethBase,
            TokenId::EnaBase,
            TokenId::UsdcBase,
            TokenId::UsdsBase
        ]
    );
    for token in PARAMS.tokens {
        assert_eq!(token.chain(), ChainId::Base, "{token:?}");
        assert!(
            TokenId::ALL
                .iter()
                .any(|other| other.chain() != ChainId::Base && other.coin() == token.coin()),
            "{token:?} is carried on another network too"
        );
    }
    let bridged_usdc = "0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA";
    for token in PARAMS.tokens {
        assert_ne!(token.contract(), bridged_usdc, "{token:?} is the bridged USDbC");
    }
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
