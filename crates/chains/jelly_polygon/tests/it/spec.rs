use std::collections::BTreeSet;
use std::time::Duration;

use jelly_core::{ChainId, TokenId, Transport};
use jelly_net::DefaultEndpoints;
use jelly_polygon::{ENTRY, PARAMS, SPEC};

#[test]
fn the_spec_declares_polygon_as_the_rest_of_the_wallet_sees_it() {
    assert_eq!(SPEC.chain, ChainId::Polygon);
    assert_eq!(SPEC.settled_confirmations, 5);
    assert_eq!(SPEC.explorer_tx_url, Some("https://polygonscan.com/tx/{txid}"));
    assert_eq!(SPEC.explorer_address_url, Some("https://polygonscan.com/address/{address}"));
    assert_eq!(*ENTRY.spec(), SPEC);
}

#[test]
fn the_params_carry_the_eip_155_chain_id_and_polygons_figures() {
    assert_eq!(PARAMS.chain, SPEC.chain);
    assert_eq!(PARAMS.chain_id, 137, "0x89, as the endpoint file says");
    assert_eq!(PARAMS.symbol(), "POL", "the coin MATIC became, never the string MATIC");
    assert_eq!(PARAMS.token_standard, "ERC-20");
    assert_eq!(PARAMS.block_millis, 1_500);
    assert_eq!(PARAMS.confirmations_target, 16);
    assert_eq!(PARAMS.indexer_lag_blocks(), 2_400);
    assert_eq!(PARAMS.watch_floor, Duration::from_secs(6));
    const { assert!(PARAMS.has_native_transfer_logs, "Bor logs every native transfer") };
    const { assert!(!PARAMS.has_l1_data_fee, "every cost is gas") };
    const { assert!(!PARAMS.has_keyless_history, "Etherscan serves Polygon with a key") };

    assert_eq!(PARAMS.fee_history_blocks, 40);
    assert_eq!(PARAMS.min_priority_fee_wei, 25_000_000_000, "Bor's 25 gwei floor");
    assert_eq!(PARAMS.max_priority_fee_wei, None);
    assert_eq!(PARAMS.backfill_floor, 0, "native history reaches genesis");
    assert_eq!(PARAMS.log_window_blocks, 10_000);
}

#[test]
fn the_tokens_are_coins_carried_elsewhere_with_no_bridged_real_world_asset() {
    assert_eq!(
        PARAMS.tokens,
        [
            TokenId::LinkPolygon,
            TokenId::WethPolygon,
            TokenId::UsdtPolygon,
            TokenId::UsdcPolygon,
            TokenId::PyusdPolygon,
            TokenId::XautPolygon
        ]
    );
    for token in PARAMS.tokens {
        assert_eq!(token.chain(), ChainId::Polygon, "{token:?}");
        assert!(
            TokenId::ALL
                .iter()
                .any(|other| other.chain() != ChainId::Polygon && other.coin() == token.coin()),
            "{token:?} is carried on another network too"
        );
    }
    let bridged = [
        "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174",
        "0x8f3Cf7ad23Cd3CaDbD9735AFf958023239c6A063",
        "0x553d3D295e0f695B9228246232eDF400ed3560B5",
    ];
    for token in PARAMS.tokens {
        assert!(!bridged.contains(&token.contract()), "{token:?} is a bridged copy");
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
