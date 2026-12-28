use jelly_core::{Amount, ChainId, ChainSpec, CustomFee, FeeLevel, KeyKind, SearchPath, Transport};

const SEARCH_PATHS: &[SearchPath] = &[
    SearchPath::new("m/44'/60'/0'/0/{index}", None),
    // Ledger's accounts, now and before.
    SearchPath::new("m/44'/60'/{index}'/0/0", None),
    SearchPath::new("m/44'/60'/0'/{index}", None),
];

#[derive(Debug, Clone, Copy)]
pub struct EvmSpec {
    pub chain: ChainId,
    pub settled_confirmations: u32,
    pub poll_secs: u32,
    pub custom_fee: CustomFee,
    pub high_fee: Amount,
    pub explorer_tx_url: &'static str,
    pub explorer_address_url: &'static str,
}

pub const fn chain_spec(network: EvmSpec) -> ChainSpec {
    let EvmSpec {
        chain,
        settled_confirmations,
        poll_secs,
        custom_fee,
        high_fee,
        explorer_tx_url,
        explorer_address_url,
    } = network;
    ChainSpec {
        chain,
        // Ethereum's coin type on every network, so a seed gives the same address as on
        // Ethereum. Not BNB's, Polygon's 966, or Avalanche's 9000, which only the X-Chain and
        // P-Chain use. Core and MetaMask derive the C-Chain at 60 too.
        slip44: 60,
        key_kind: KeyKind::Secp256k1,
        default_path: "m/44'/60'/0'/0/{index}",
        search_paths: SEARCH_PATHS,
        script_kinds: &[],
        default_script: None,
        settled_confirmations,
        poll_secs,
        review_secs: 300,
        fee_rate_unit: None,
        fee_levels: &FeeLevel::ALL,
        custom_fee: Some(custom_fee),
        high_fee,
        can_pin_nonce: true,
        can_carry_data: true,
        // EIP-681 names every EVM network `ethereum` and tells them apart by chain id.
        uri_scheme: "ethereum",
        address_family: ChainId::Ethereum,
        address_prefixes: &["0x"],
        explorer_tx_url: Some(explorer_tx_url),
        explorer_address_url: Some(explorer_address_url),
        transports: &[Transport::HttpJsonrpc, Transport::WsJsonrpc, Transport::HistoryApi],
        can_bump_fee: true,
        can_cancel: true,
        can_sign_messages: true,
        can_reread_history: true,
        can_delete_account: false,
        has_destination_tags: false,
        has_comments: false,
        has_payment_links: false,
        has_subaddresses: false,
        has_tokens: true,
        needs_account_key: false,
    }
}
