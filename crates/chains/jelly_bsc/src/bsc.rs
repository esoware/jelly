use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    FeeLevel, KeyKind, TokenId, Transport,
};
use jelly_evm::{EvmCodec, EvmEntry, EvmParams};
use jelly_net::{Endpoint, Network, ProbeReport};

pub const SPEC: ChainSpec = ChainSpec {
    chain: ChainId::Bsc,
    // Ethereum's coin type, not BNB's, so a seed gives the same address as on Ethereum.
    slip44: 60,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/44'/60'/0'/0/{index}",
    script_kinds: &[],
    default_script: None,
    // Fast finality makes a block final once the next two carry validator votes.
    settled_confirmations: 3,
    poll_secs: 8,
    fee_rate_unit: None,
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::GasPrice),
    // About $2.
    high_fee: Amount::from_base_units(2_700_000_000_000_000),
    can_pin_nonce: true,
    can_carry_data: true,
    uri_scheme: "ethereum",
    explorer_tx_url: Some("https://bscscan.com/tx/{txid}"),
    explorer_address_url: Some("https://bscscan.com/address/{address}"),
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
    chain_id: 56,
    request_timeout: Duration::from_secs(10),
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
    // Since the Fermi hard fork of 14 January 2026.
    block_millis: 450,
    watch_floor: Duration::from_secs(6),
    fee_history_blocks: 100,
    // The base fee is near zero, so the tip decides inclusion.
    min_priority_fee_wei: 50_000_000,
    max_priority_fee_wei: None,
    // Past finality, plus room for a public node lagging the one that reported the tip.
    confirmations_target: 15,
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
