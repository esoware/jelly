use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    TokenId,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams, EvmSpec};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = jelly_evm::chain_spec(EvmSpec {
    chain: ChainId::Bsc,
    // Fast finality makes a block final once the next two carry validator votes.
    settled_confirmations: 3,
    poll_secs: 8,
    custom_fee: CustomFee::GasPrice,
    // About $2.
    high_fee: Amount::from_base_units(2_700_000_000_000_000),
    explorer_tx_url: "https://bscscan.com/tx/{txid}",
    explorer_address_url: "https://bscscan.com/address/{address}",
});

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 56,
    custom_fee: SPEC.custom_fee,
    // LINK and WETH are Binance's own copies, which exchanges trade, not the ERC-677 LINK
    // from Chainlink's PegSwap.
    tokens: &[
        TokenId::LinkBep20,
        TokenId::WethBep20,
        TokenId::EnaBep20,
        TokenId::UsdtBep20,
        TokenId::UsdcBep20,
        TokenId::XautBep20,
    ],
    token_standard: "BEP-20",
    weth9: Some("0xbb4CdB9CBd36B01bD1cBaEBF2De08d9173bc095c"),
    // Since the Fermi hard fork of 14 January 2026.
    block_millis: 450,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 100,
    // The base fee is near zero, so the tip decides inclusion.
    min_priority_fee_wei: 50_000_000,
    max_priority_fee_wei: 50_000_000_000,
    new_slot_gas: 20_000,
    max_tx_gas: Some(16_777_216),
    // Past finality, plus room for a public node lagging the one that reported the tip.
    confirmations_target: 15,
    max_rescan_blocks: None,
    log_window_blocks: 1_000,
    // USDT's deployment, the oldest supported contract.
    backfill_floor: 176_416,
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
