use std::collections::BTreeSet;
use std::time::Duration;

use jelly_arbitrum::{ENTRY, PARAMS, SPEC};
use jelly_core::{ChainId, TokenId, Transport};
use jelly_net::DefaultEndpoints;

#[test]
fn the_spec_declares_arbitrum_as_the_rest_of_the_wallet_sees_it() {
    assert_eq!(SPEC.chain, ChainId::Arbitrum);
    assert_eq!(SPEC.settled_confirmations, 1);
    assert_eq!(SPEC.explorer_tx_url, Some("https://arbiscan.io/tx/{txid}"));
    assert_eq!(SPEC.explorer_address_url, Some("https://arbiscan.io/address/{address}"));
    assert_eq!(*ENTRY.spec(), SPEC);
}

#[test]
fn the_params_carry_the_eip_155_chain_id_and_arbitrums_figures() {
    assert_eq!(PARAMS.chain, SPEC.chain);
    assert_eq!(PARAMS.chain_id, 42_161, "0xa4b1, as the endpoint file says");
    assert_eq!(PARAMS.symbol(), "ETH", "gas is paid in ether");
    assert_eq!(PARAMS.token_standard, "ERC-20");
    assert_eq!(PARAMS.block_millis, 250);
    assert_eq!(PARAMS.confirmations_target, 20);
    assert_eq!(PARAMS.indexer_lag_blocks(), 14_400);
    assert_eq!(PARAMS.watch_floor, Duration::from_secs(6));
    const { assert!(!PARAMS.has_native_transfer_logs, "ether moves without a log") };
    const { assert!(!PARAMS.has_l1_data_fee, "the L1 data fee is charged in gas") };
    const { assert!(!PARAMS.has_keyless_history, "Etherscan serves Arbitrum One with a key") };

    assert_eq!(PARAMS.fee_history_blocks, 20);
    assert_eq!(PARAMS.min_priority_fee_wei, 0, "the sequencer ignores tips");
    assert_eq!(PARAMS.max_priority_fee_wei, None);
    assert_eq!(PARAMS.backfill_floor, 0, "WETH moved in the first blocks");
    assert_eq!(PARAMS.log_window_blocks, 50_000);
}

#[test]
fn the_tokens_are_coins_carried_elsewhere_with_no_bridged_real_world_asset() {
    assert_eq!(
        PARAMS.tokens,
        [
            TokenId::LinkArbitrum,
            TokenId::WethArbitrum,
            TokenId::EnaArbitrum,
            TokenId::ArbArbitrum,
            TokenId::UsdtArbitrum,
            TokenId::UsdcArbitrum,
            TokenId::UsdsArbitrum,
            TokenId::UsdgArbitrum,
            TokenId::PyusdArbitrum,
            TokenId::XautArbitrum
        ]
    );
    for token in PARAMS.tokens {
        assert_eq!(token.chain(), ChainId::Arbitrum, "{token:?}");
        assert!(
            TokenId::ALL
                .iter()
                .any(|other| other.chain() != ChainId::Arbitrum && other.coin() == token.coin()),
            "{token:?} is carried on another network too"
        );
    }
    let bridged_usdc = "0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8";
    for token in PARAMS.tokens {
        assert_ne!(token.contract(), bridged_usdc, "{token:?} is the bridged USDC.e");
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
