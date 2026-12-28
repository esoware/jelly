use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    TokenId,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams, EvmSpec};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = jelly_evm::chain_spec(EvmSpec {
    chain: ChainId::Polygon,
    // Milestones finalize a block within about five seconds.
    settled_confirmations: 5,
    poll_secs: 6,
    custom_fee: CustomFee::FeeCap,
    // About $2.
    high_fee: Amount::from_base_units(22_000_000_000_000_000_000),
    explorer_tx_url: "https://polygonscan.com/tx/{txid}",
    explorer_address_url: "https://polygonscan.com/address/{address}",
});

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 137,
    custom_fee: SPEC.custom_fee,
    // Issuer deployments, not bridged copies such as USDC.e and the PoS DAI. LINK and WETH
    // are the PoS bridge's copies, not the ERC-677 LINK from Chainlink's PegSwap.
    tokens: &[
        TokenId::LinkPolygon,
        TokenId::WethPolygon,
        TokenId::UsdtPolygon,
        TokenId::UsdcPolygon,
        TokenId::PyusdPolygon,
        TokenId::XautPolygon,
    ],
    token_standard: "ERC-20",
    weth9: Some("0x0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270"),
    // Since the second stage of PIP-86.
    block_millis: 1_500,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 40,
    // Bor refuses a tip under 25 gwei on mainnet.
    min_priority_fee_wei: 25_000_000_000,
    max_priority_fee_wei: 1_000_000_000_000,
    new_slot_gas: 20_000,
    // Bor doubles the cap of EIP-7825.
    max_tx_gas: Some(33_554_432),
    // Past milestone finality, plus room for a public node lagging the one that reported
    // the tip.
    confirmations_target: 16,
    reads_balances_at_tip: false,
    max_rescan_blocks: None,
    // Every shipped endpoint that serves logs accepts this width.
    log_window_blocks: 10_000,
    // Bor logs native transfers from genesis.
    backfill_floor: 0,
    has_native_transfer_logs: true,
    has_l1_data_fee: false,
    has_keyless_history: false,
};

pub const ENTRY: &dyn ChainEntry = &EvmEntry {
    spec: &SPEC,
    params: &PARAMS,
    codec: &EvmCodec::new(SPEC.chain),
    default_endpoints: include_str!("../endpoints.json"),
};

pub async fn build(
    network: &Network,
    request: &BuildRequest,
) -> Result<Arc<dyn ChainAdapter>, BuildError> {
    jelly_evm::build(&SPEC, &PARAMS, network, request).await
}

pub async fn probe(network: &Network, endpoint: &Endpoint) -> ProbeReport {
    jelly_evm::probe(&PARAMS, network, endpoint).await
}
