use std::sync::Arc;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    FeeLevel, FeeRate, KeyKind, ScanStream, ScriptKind, SearchPath, Transport,
};
use jelly_net::{Endpoint, Network, ProbeReport};
use jelly_utxo::{
    Base58Versions, BumpMethod, DustRule, FeeMarket, UtxoCodec, UtxoEntry, UtxoParams, WifFormat,
};

const FEE_RATE_UNIT: &str = "koinu/B";

pub const SPEC: ChainSpec = ChainSpec {
    chain: ChainId::Dogecoin,
    slip44: 3,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/44'/3'/0'/0/{index}",
    search_paths: &[SearchPath::new(
        "m/44'/3'/{account}'/{change}/{index}",
        Some(ScriptKind::P2pkh),
    )],
    script_kinds: &[ScriptKind::P2pkh],
    default_script: Some(ScriptKind::P2pkh),
    settled_confirmations: 6,
    poll_secs: 30,
    review_secs: 300,
    fee_rate_unit: Some(FEE_RATE_UNIT),
    fee_levels: &[FeeLevel::Normal],
    custom_fee: Some(CustomFee::Rate),
    // About $2.
    high_fee: Amount::from_base_units(2_500_000_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "dogecoin",
    address_family: ChainId::Dogecoin,
    address_prefixes: &["D", "9", "A"],
    explorer_tx_url: Some("https://dogechain.com/tx/{txid}"),
    explorer_address_url: Some("https://dogechain.com/address/{address}"),
    transports: &[Transport::ElectrumSsl],
    can_bump_fee: true,
    can_cancel: true,
    can_sign_messages: true,
    can_reread_history: false,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_payment_links: true,
    has_subaddresses: false,
    has_tokens: false,
    needs_account_key: false,
};

const CODEC: UtxoCodec = UtxoCodec {
    chain: SPEC.chain,
    refusals: &[],
    segwit_hrp: None,
    base58: Base58Versions { p2pkh: 0x1e, p2sh: 0x16, superseded_p2sh: None },
};

/// Rates are per kwu, from Dogecoin Core 1.14.6's fee recommendation.
///
/// The reference wallet pays 0.01 DOGE/kB and miners include at it by default. Nodes relay down to
/// a tenth of that, and a replacement must add a tenth of the relay floor.
pub const PARAMS: UtxoParams = UtxoParams {
    chain: SPEC.chain,
    codec: &CODEC,
    script_kinds: SPEC.script_kinds,
    fee_rate_unit: FEE_RATE_UNIT,
    genesis: [
        0x1a, 0x91, 0xe3, 0xda, 0xce, 0x36, 0xe2, 0xbe, 0x3b, 0xf0, 0x30, 0xa6, 0x56, 0x79, 0xfe,
        0x82, 0x1a, 0xa1, 0xd6, 0xef, 0x92, 0xe7, 0xc9, 0x90, 0x2e, 0xb3, 0x18, 0x18, 0x2c, 0x35,
        0x56, 0x91,
    ],
    checkpoint: None,
    is_merge_mined: true,
    block_proof: None,
    scan_stream: ScanStream::DogecoinElectrumStatus,
    // Dogecoin Core's 0.01 DOGE soft dust limit. An output below it costs that much
    // again in fee, so the reference wallet never writes one.
    dust: DustRule::Fixed(Amount::from_base_units(1_000_000)),
    min_relay_fee: FeeRate::from_sat_per_kwu(25_000),
    incremental_relay_fee: FeeRate::from_sat_per_kwu(2_500),
    max_stated_floor: FeeRate::from_sat_per_kwu(1_250_000),
    // `MAX_MONEY` bounds one transaction's outputs. Dogecoin has no supply cap.
    max_money: Amount::from_base_units(10_000_000_000 * 100_000_000),
    min_tx_fee: FeeRate::from_sat_per_kwu(250_000),
    // Server estimates swing by two orders of magnitude between neighboring targets,
    // and Dogecoin Core's wallet pays the recommended rate anyway.
    fee_market: FeeMarket::Flat,
    // Dogecoin Core 1.14 relays BIP-125 replacements by default.
    should_signal_replacement: true,
    // Dogecoin Core's `WALLET_INCREMENTAL_RELAY_FEE`, ten times what its node asks for.
    bump_method: Some(BumpMethod::Replace { level_step: FeeRate::from_sat_per_kwu(25_000) }),
    has_height_locktime: true,
    has_fork_id: false,
    has_cash_tokens: false,
    has_slp_tokens: false,
    message_magic: "Dogecoin Signed Message:\n",
    block_interval_seconds: 60,
    // `COINBASE_MATURITY` has been 240 since block 145000.
    coinbase_maturity: 240,
    pegout_maturity: 0,
    address_notes: &[],
    // Dogecoin Core's `-maxtxfee` default of 100 DOGE.
    fee_ceiling: Amount::from_base_units(10_000_000_000),
    long_term_fee_rate: FeeRate::from_sat_per_kwu(250_000),
};

pub const ENTRY: &dyn ChainEntry = &UtxoEntry {
    spec: &SPEC,
    params: &PARAMS,
    // Without segwit, Electrum never wrote a script type into this byte.
    wif: WifFormat { version: 0x9e, has_script_versions: false, name: "Dogecoin WIF key" },
    // `dgub`.
    xpub_version: [0x02, 0xfa, 0xca, 0xfd],
    is_scheme_prefix: false,
    default_endpoints: include_str!("../endpoints.json"),
};

pub async fn build(
    network: &Network,
    request: &BuildRequest,
) -> Result<Arc<dyn ChainAdapter>, BuildError> {
    jelly_utxo::build(&SPEC, &PARAMS, network, request).await
}

pub async fn probe(network: &Network, endpoint: &Endpoint) -> ProbeReport {
    jelly_utxo::probe(&PARAMS, network, endpoint).await
}
