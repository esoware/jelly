use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    TokenId,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams, EvmSpec};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = jelly_evm::chain_spec(EvmSpec {
    chain: ChainId::Base,
    // A sequencer block stands unless its batch fails to post to Ethereum.
    settled_confirmations: 1,
    poll_secs: 6,
    custom_fee: CustomFee::FeeCap,
    // About $2.
    high_fee: Amount::from_base_units(900_000_000_000_000),
    explorer_tx_url: "https://basescan.org/tx/{txid}",
    explorer_address_url: "https://basescan.org/address/{address}",
});

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 8_453,
    custom_fee: SPEC.custom_fee,
    // Issuer deployments, not the bridged USDbC. WETH is the OP Stack predeploy.
    tokens: &[
        TokenId::LinkBase,
        TokenId::WethBase,
        TokenId::EnaBase,
        TokenId::UsdcBase,
        TokenId::UsdsBase,
    ],
    token_standard: "ERC-20",
    weth9: Some("0x4200000000000000000000000000000000000006"),
    // Since the Denim upgrade of 5 November 2026.
    block_millis: 200,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 300,
    // The tip op-geth suggests when blocks have room.
    min_priority_fee_wei: 1_000_000,
    max_priority_fee_wei: 10_000_000_000,
    new_slot_gas: 20_000,
    max_tx_gas: Some(16_777_216),
    // Covers a public node lagging the one that reported the tip. Base's nodes run reth, which
    // keeps the state a nonce read this deep needs.
    confirmations_target: 100,
    reads_balances_at_tip: true,
    max_rescan_blocks: None,
    // Every shipped endpoint that serves old logs accepts this width.
    log_window_blocks: 10_000,
    // The WETH predeploy is in genesis.
    backfill_floor: 0,
    has_native_transfer_logs: false,
    has_l1_data_fee: true,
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
