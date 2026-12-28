use std::sync::Arc;

use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    FeeLevel, FeeRate, KeyKind, ScanStream, ScriptKind, SearchPath, Transport,
};
use jelly_net::{Endpoint, Network, ProbeReport};
use jelly_utxo::{
    AddressRefusal, Auction, Base58Versions, BlockProof, BumpMethod, DustRule, FeeMarket,
    KnownBlock, UtxoCodec, UtxoEntry, UtxoParams, WifFormat,
};

const FEE_RATE_UNIT: &str = "sat/vB";

pub const SPEC: ChainSpec = ChainSpec {
    chain: ChainId::Bitcoin,
    slip44: 0,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/84'/0'/0'/0/{index}",
    search_paths: &[
        SearchPath::new("m/84'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/86'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2tr)),
        SearchPath::new("m/49'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2shP2wpkh)),
        SearchPath::new("m/44'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2pkh)),
        // The rest are the others in Electrum's `bip39_wallet_formats.json`.
        SearchPath::new("m/{account}'/{change}/{index}", Some(ScriptKind::P2pkh)),
        SearchPath::new("m/{account}'/{change}/{index}", Some(ScriptKind::P2shP2wpkh)),
        SearchPath::new("m/{account}'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/84'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2pkh)),
        SearchPath::new("m/84'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2shP2wpkh)),
        SearchPath::new("m/49'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2pkh)),
        SearchPath::new("m/49'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/44'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/44'/0'/{account}'/{change}/{index}", Some(ScriptKind::P2shP2wpkh)),
        // Samourai's: change of a mix, before and after a mix, and Ricochet.
        SearchPath::new("m/84'/0'/2147483644'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/84'/0'/2147483645'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/84'/0'/2147483646'/{change}/{index}", Some(ScriptKind::P2wpkh)),
        SearchPath::new("m/44'/0'/2147483647'/{change}/{index}", Some(ScriptKind::P2pkh)),
        SearchPath::new("m/49'/0'/2147483647'/{change}/{index}", Some(ScriptKind::P2shP2wpkh)),
        SearchPath::new("m/84'/0'/2147483647'/{change}/{index}", Some(ScriptKind::P2wpkh)),
    ],
    script_kinds: &[
        ScriptKind::P2tr,
        ScriptKind::P2wpkh,
        ScriptKind::P2shP2wpkh,
        ScriptKind::P2pkh,
    ],
    default_script: Some(ScriptKind::P2wpkh),
    settled_confirmations: 6,
    poll_secs: 30,
    review_secs: 300,
    fee_rate_unit: Some(FEE_RATE_UNIT),
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::Rate),
    // About $2.
    high_fee: Amount::from_base_units(2_500),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "bitcoin",
    address_family: ChainId::Bitcoin,
    address_prefixes: &["bc1q", "bc1p", "1", "3"],
    explorer_tx_url: Some("https://mempool.space/tx/{txid}"),
    explorer_address_url: Some("https://mempool.space/address/{address}"),
    transports: &[Transport::ElectrumSsl, Transport::FeeApi],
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

const LIGHTNING: &str =
    "This is a Lightning invoice, which Jelly cannot pay. Ask for a Bitcoin address.";

const CODEC: UtxoCodec = UtxoCodec {
    chain: SPEC.chain,
    refusals: &[
        AddressRefusal { prefix: "lightning:", message: LIGHTNING },
        AddressRefusal { prefix: "lnbc", message: LIGHTNING },
        AddressRefusal {
            prefix: "sp1",
            message: "This is a silent payment address, which Jelly cannot pay. Ask for a regular Bitcoin address.",
        },
    ],
    segwit_hrp: Some("bc"),
    base58: Base58Versions { p2pkh: 0x00, p2sh: 0x05, superseded_p2sh: None },
};

/// Rates are per kwu, a quarter of Core's per-kvB figures.
///
/// Core's 3000 sat/kvB dust relay fee is 750, and its 100 sat/kvB minimum and incremental relay
/// fees since 29.1 are 25. The server's reported floors raise both, so a node on the old 1000
/// sat/kvB defaults is never offered less than it takes.
pub const PARAMS: UtxoParams = UtxoParams {
    chain: SPEC.chain,
    codec: &CODEC,
    script_kinds: SPEC.script_kinds,
    fee_rate_unit: FEE_RATE_UNIT,
    genesis: [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x19, 0xd6, 0x68, 0x9c, 0x08, 0x5a, 0xe1, 0x65, 0x83, 0x1e,
        0x93, 0x4f, 0xf7, 0x63, 0xae, 0x46, 0xa2, 0xa6, 0xc1, 0x72, 0xb3, 0xf1, 0xb6, 0x0a, 0x8c,
        0xe2, 0x6f,
    ],
    // It follows every fork that still runs servers: Bitcoin Cash from 478559, Bitcoin Gold
    // from 491407, and eCash (ECX) from 973728.
    checkpoint: Some(KnownBlock {
        height: 975_000,
        hash: [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xbe, 0x5a, 0x79, 0xad,
            0xba, 0x90, 0x6d, 0x80, 0xe7, 0x5f, 0x34, 0xb8, 0xfe, 0x8b, 0x42, 0x98, 0x3b, 0xa1,
            0x27, 0xfa, 0xef, 0xd0,
        ],
    }),
    is_merge_mined: false,
    // 13 public servers gave this root on 2026-12-28, running Fulcrum, ElectrumX, and Blockstream's
    // electrs. The blocks Electrum ships the hashes of are under it.
    block_proof: Some(BlockProof {
        height: 975_000,
        root: [
            0xe6, 0x35, 0x39, 0x05, 0xd4, 0x7d, 0x84, 0x47, 0xa4, 0x63, 0xb8, 0x41, 0x3e, 0x57,
            0x76, 0x89, 0x6c, 0x0c, 0x09, 0xc5, 0x53, 0xc6, 0x19, 0xfc, 0x9c, 0xc1, 0xa4, 0x03,
            0x3b, 0x34, 0x5a, 0x87,
        ],
        // 64 times as easy as the next block.
        max_target: 0x1779_6b00,
        has_short_txs: true,
    }),
    scan_stream: ScanStream::BitcoinElectrumStatus,
    dust: DustRule::RelayFee(FeeRate::from_sat_per_kwu(750)),
    min_relay_fee: FeeRate::from_sat_per_kwu(25),
    incremental_relay_fee: FeeRate::from_sat_per_kwu(25),
    max_stated_floor: FeeRate::from_sat_per_kwu(12_500),
    max_money: Amount::from_base_units(21_000_000 * 100_000_000),
    // Core's `DEFAULT_TRANSACTION_MINFEE` of 1000 sat/kvB.
    min_tx_fee: FeeRate::from_sat_per_kwu(250),
    fee_market: FeeMarket::Auction(Auction {
        // Match `hourFee`, `halfHourFee`, and `fastestFee`. Core answers a one-block
        // target with its two-block estimate.
        target_blocks: [6, 3, 1],
        // Thousandths of a sat/vB. Older deployments serve only the whole-number fallback.
        api_route: "/v1/fees/precise",
        api_fallback_route: Some("/v1/fees/recommended"),
    }),
    // Core 28 replaces a payment whether or not it signals. Signaling lets older nodes
    // take the user's own bump.
    should_signal_replacement: true,
    // What nodes from before Core 29.1 want a replacement to add.
    bump_method: Some(BumpMethod::Replace { level_step: FeeRate::from_sat_per_kwu(250) }),
    has_height_locktime: true,
    has_fork_id: false,
    has_cash_tokens: false,
    has_slp_tokens: false,
    message_magic: "Bitcoin Signed Message:\n",
    block_interval_seconds: 600,
    coinbase_maturity: 100,
    pegout_maturity: 0,
    address_notes: &[],
    // Core's `-maxtxfee` default.
    fee_ceiling: Amount::from_base_units(10_000_000),
    // Core's `consolidatefeerate` of 10 sat/vB.
    long_term_fee_rate: FeeRate::from_sat_per_kwu(2_500),
};

pub const ENTRY: &dyn ChainEntry = &UtxoEntry {
    spec: &SPEC,
    params: &PARAMS,
    wif: WifFormat { version: 0x80, has_script_versions: true, name: "Bitcoin WIF key" },
    xpub_version: [0x04, 0x88, 0xb2, 0x1e],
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
