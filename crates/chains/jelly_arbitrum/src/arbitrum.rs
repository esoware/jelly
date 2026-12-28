use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    TokenId,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams, EvmSpec};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = jelly_evm::chain_spec(EvmSpec {
    chain: ChainId::Arbitrum,
    // A sequencer block stands unless its batch fails to post to Ethereum.
    settled_confirmations: 1,
    poll_secs: 6,
    custom_fee: CustomFee::FeeCap,
    // About $2.
    high_fee: Amount::from_base_units(900_000_000_000_000),
    explorer_tx_url: "https://arbiscan.io/tx/{txid}",
    explorer_address_url: "https://arbiscan.io/address/{address}",
});

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 42_161,
    custom_fee: SPEC.custom_fee,
    // Issuer deployments, not the bridged USDC.e. LINK and WETH are the canonical bridge's.
    tokens: &[
        TokenId::LinkArbitrum,
        TokenId::WethArbitrum,
        TokenId::EnaArbitrum,
        TokenId::ArbArbitrum,
        TokenId::UsdtArbitrum,
        TokenId::UsdcArbitrum,
        TokenId::UsdsArbitrum,
        TokenId::UsdgArbitrum,
        TokenId::PyusdArbitrum,
        TokenId::XautArbitrum,
    ],
    token_standard: "ERC-20",
    // WETH here logs a wrap and an unwrap as transfers.
    weth9: None,
    block_millis: 250,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 20,
    // The sequencer ignores tips.
    min_priority_fee_wei: 0,
    max_priority_fee_wei: 10_000_000_000,
    new_slot_gas: 20_000,
    // ArbOS caps the gas a transaction can use and refunds a limit above that.
    max_tx_gas: None,
    // Covers a public node lagging the one that reported the tip.
    confirmations_target: 20,
    // Offchain Labs' endpoint trails the others by a few blocks.
    reads_balances_at_tip: false,
    // PublicNode calls a log window that starts about 100 blocks back an archive request, and the
    // blocks since the last pass are part of it.
    max_rescan_blocks: Some(64),
    // The shipped endpoints that serve old logs accept this width.
    log_window_blocks: 50_000,
    // WETH's first transfers are in block 56.
    backfill_floor: 0,
    has_native_transfer_logs: false,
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
