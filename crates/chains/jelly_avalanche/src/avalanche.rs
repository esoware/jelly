use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    TokenId,
};
use jelly_evm::{EvmEntry, EvmParams, EvmSpec};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = jelly_evm::chain_spec(EvmSpec {
    chain: ChainId::Avalanche,
    // An accepted block never reorgs, and a node has a receipt only once the block has run.
    settled_confirmations: 1,
    poll_secs: 6,
    custom_fee: CustomFee::FeeCap,
    // About $2.
    high_fee: Amount::from_base_units(220_000_000_000_000_000),
    explorer_tx_url: "https://snowtrace.io/tx/{txid}",
    explorer_address_url: "https://snowtrace.io/address/{address}",
});

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 43_114,
    // Issuer deployments, not bridged copies such as USDC.e. PYUSD0 is out because
    // LayerZero issues it, not Paxos. LINK and WETH have no issuer deployment here, so
    // they're the Avalanche Bridge's LINK.e and WETH.e.
    tokens: &[
        TokenId::LinkAvalanche,
        TokenId::WethAvalanche,
        TokenId::UsdtAvalanche,
        TokenId::UsdcAvalanche,
        TokenId::UsdsAvalanche,
        TokenId::XautAvalanche,
    ],
    token_standard: "ERC-20",
    weth9: Some("0xB31f66AA3C1e785363F0875A1B74E27b85FD66c7"),
    // Since Granite made the minimum block delay dynamic.
    block_millis: 1_000,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 60,
    min_priority_fee_wei: 0,
    // The most the node's fee oracle suggests.
    max_priority_fee_wei: Some(150),
    // Only the block's own limit applies.
    max_tx_gas: None,
    // The network charges at least half the gas limit, so more than this would raise the fee.
    new_slot_gas: 20_000,
    // Execution settles at least five seconds after a block runs. The rest covers a
    // public node lagging the one that reported the tip.
    confirmations_target: 10,
    balance_depth_blocks: None,
    // Every shipped endpoint that serves old logs accepts this width, except Sentio's.
    log_window_blocks: 10_000,
    // LINK.e's deployment, the oldest supported contract.
    backfill_floor: 2_749_890,
    has_native_transfer_logs: false,
    has_l1_data_fee: false,
    has_keyless_history: true,
};

pub const ENTRY: &dyn ChainEntry = &EvmEntry {
    spec: &SPEC,
    params: &PARAMS,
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
