use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    FeeLevel, KeyKind, TokenId, Transport,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = ChainSpec {
    chain: ChainId::Avalanche,
    // Not Avalanche's 9000, which only the X-Chain and P-Chain use. Core and MetaMask
    // derive the C-Chain at 60 too.
    slip44: 60,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/44'/60'/0'/0/{index}",
    script_kinds: &[],
    default_script: None,
    // An accepted block never reorgs, and a node has a receipt only once the block has run.
    settled_confirmations: 1,
    poll_secs: 8,
    fee_rate_unit: None,
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::FeeCap),
    // About $2.
    high_fee: Amount::from_base_units(220_000_000_000_000_000),
    can_pin_nonce: true,
    can_carry_data: true,
    uri_scheme: "ethereum",
    explorer_tx_url: Some("https://snowtrace.io/tx/{txid}"),
    explorer_address_url: Some("https://snowtrace.io/address/{address}"),
    transports: &[Transport::HttpJsonrpc, Transport::WsJsonrpc, Transport::HistoryApi],
    primary_transport: Transport::HttpJsonrpc,
    can_bump_fee: true,
    can_cancel: true,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_subaddresses: false,
    needs_account_key: false,
};

pub const PARAMS: EvmParams = EvmParams {
    chain: SPEC.chain,
    chain_id: 43_114,
    request_timeout: Duration::from_secs(10),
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
    // Since Granite made the minimum block delay dynamic.
    block_millis: 1_000,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 60,
    min_priority_fee_wei: 0,
    // The most the node's fee oracle suggests.
    max_priority_fee_wei: Some(150),
    // Execution settles at least five seconds after a block runs. The rest covers a
    // public node lagging the one that reported the tip.
    confirmations_target: 10,
    // Every shipped endpoint that serves old logs accepts this width.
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
