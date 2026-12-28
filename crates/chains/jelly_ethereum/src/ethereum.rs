use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    TokenId,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams, EvmSpec};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = jelly_evm::chain_spec(EvmSpec {
    chain: ChainId::Ethereum,
    settled_confirmations: 12,
    poll_secs: 12,
    custom_fee: CustomFee::FeeCap,
    // About $2.
    high_fee: Amount::from_base_units(900_000_000_000_000),
    explorer_tx_url: "https://etherscan.io/tx/{txid}",
    explorer_address_url: "https://etherscan.io/address/{address}",
});

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 1,
    custom_fee: SPEC.custom_fee,
    tokens: &[
        TokenId::LinkErc20,
        TokenId::WbtcErc20,
        TokenId::WethErc20,
        TokenId::UniErc20,
        TokenId::ShibErc20,
        TokenId::EnaErc20,
        TokenId::AaveErc20,
        TokenId::OndoErc20,
        TokenId::PepeErc20,
        TokenId::ArbErc20,
        TokenId::UsdtErc20,
        TokenId::UsdcErc20,
        TokenId::UsdsErc20,
        TokenId::DaiErc20,
        TokenId::UsdgErc20,
        TokenId::PyusdErc20,
        TokenId::XautErc20,
        TokenId::PaxgErc20,
    ],
    token_standard: "ERC-20",
    weth9: Some("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
    block_millis: 12_000,
    watch_floor: Duration::from_secs(5),
    fee_history_blocks: 20,
    // Builders skip a transaction tipping under about 0.1 gwei.
    min_priority_fee_wei: 100_000_000,
    max_priority_fee_wei: 100_000_000_000,
    // EIP-8037's 64 bytes at 1,530 gas each, from Glamsterdam on, which mainnet activates on
    // 26 January 2027. It is 20,000 until then.
    new_slot_gas: 97_920,
    max_tx_gas: Some(16_777_216),
    // Covers a short reorg and a public node lagging the one that reported the tip.
    confirmations_target: 12,
    reads_balances_at_tip: false,
    max_rescan_blocks: None,
    log_window_blocks: 1_000,
    // LINK's deployment, the oldest listed contract.
    backfill_floor: 4_281_611,
    has_native_transfer_logs: false,
    has_l1_data_fee: false,
    has_keyless_history: true,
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
