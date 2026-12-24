use std::sync::Arc;

use bitcoin::Weight;
use jelly_core::{
    Amount, BuildError, BuildRequest, ChainAdapter, ChainEntry, ChainId, ChainSpec, CustomFee,
    FeeLevel, FeeRate, KeyKind, ScanStream, ScriptKind, Transport, TxWarningKind,
};
use jelly_net::{Endpoint, Network, ProbeReport};
use jelly_utxo::{
    AddressNote, AddressRefusal, Auction, Base58Versions, BumpMethod, DustRule, FeeMarket,
    KnownBlock, Replacement, UtxoCodec, UtxoEntry, UtxoParams, WifFormat,
};

/// Abbreviates the litoshi as litecoinspace.org does.
const FEE_RATE_UNIT: &str = "lit/vB";

/// Pays to taproot but doesn't derive it, since no other Litecoin wallet does.
pub const SPEC: ChainSpec = ChainSpec {
    chain: ChainId::Litecoin,
    slip44: 2,
    key_kind: KeyKind::Secp256k1,
    default_path: "m/84'/2'/0'/0/{index}",
    script_kinds: &[ScriptKind::P2wpkh, ScriptKind::P2shP2wpkh, ScriptKind::P2pkh],
    default_script: Some(ScriptKind::P2wpkh),
    settled_confirmations: 6,
    poll_secs: 30,
    fee_rate_unit: Some(FEE_RATE_UNIT),
    fee_levels: &FeeLevel::ALL,
    custom_fee: Some(CustomFee::Rate),
    // About $2. The 0.02 LTC fee ceiling refuses any fee before it gets here.
    high_fee: Amount::from_base_units(3_500_000),
    can_pin_nonce: false,
    can_carry_data: false,
    uri_scheme: "litecoin",
    explorer_tx_url: Some("https://litecoinblockexplorer.net/tx/{txid}"),
    explorer_address_url: Some("https://litecoinblockexplorer.net/address/{address}"),
    transports: &[Transport::ElectrumSsl, Transport::FeeApi],
    primary_transport: Transport::ElectrumSsl,
    can_bump_fee: true,
    can_cancel: false,
    can_track_sends: false,
    can_delete_account: false,
    has_destination_tags: false,
    has_comments: false,
    has_subaddresses: false,
    has_tokens: false,
    needs_account_key: false,
};

/// Litecoin Core still decodes the superseded P2SH byte, Bitcoin's 0x05, so a `3...`
/// address is valid on both chains.
const CODEC: UtxoCodec = UtxoCodec {
    chain: SPEC.chain,
    segwit_hrp: Some("ltc"),
    base58: Base58Versions { p2pkh: 0x30, p2sh: 0x32, superseded_p2sh: Some(0x05) },
};

/// Rates are per kwu, a quarter of Litecoin Core's per-kvB figures. Its 30000 lit/kvB dust
/// relay fee is 7500, and its 1000 lit/kvB minimum and incremental relay fees are 250.
pub const PARAMS: UtxoParams = UtxoParams {
    chain: SPEC.chain,
    codec: &CODEC,
    script_kinds: SPEC.script_kinds,
    fee_rate_unit: FEE_RATE_UNIT,
    genesis: [
        0x12, 0xa7, 0x65, 0xe3, 0x1f, 0xfd, 0x40, 0x59, 0xba, 0xda, 0x1e, 0x25, 0x19, 0x0f, 0x6e,
        0x98, 0xc9, 0x9d, 0x97, 0x14, 0xd3, 0x34, 0xef, 0xa4, 0x1a, 0x19, 0x5a, 0x7e, 0x7e, 0x04,
        0xbf, 0xe2,
    ],
    // The third halving. It follows every chain sharing Litecoin's genesis, Feathercoin
    // from block one and Litecoin Cash from 1371111.
    checkpoint: Some(KnownBlock {
        height: 2_520_000,
        hash: [
            0x54, 0xcd, 0x0e, 0xf4, 0x8a, 0x97, 0x7c, 0x5b, 0xb9, 0xc8, 0x45, 0xe0, 0xc6, 0x7a,
            0x4e, 0x9d, 0x17, 0xa5, 0x89, 0x4b, 0x08, 0x4a, 0xea, 0x4b, 0xf7, 0xe5, 0x94, 0x12,
            0x2f, 0x5c, 0x0d, 0xc1,
        ],
    }),
    is_merge_mined: false,
    has_segwit: true,
    scan_stream: ScanStream::LitecoinElectrumStatus,
    dust: DustRule::RelayFee(FeeRate::from_sat_per_kwu(7_500)),
    min_relay_fee: FeeRate::from_sat_per_kwu(250),
    incremental_relay_fee: FeeRate::from_sat_per_kwu(250),
    max_money: Amount::from_base_units(84_000_000 * 100_000_000),
    max_standard_weight: Weight::from_wu(400_000),
    // Litecoin Core's `DEFAULT_TRANSACTION_MINFEE` of 10000 lit/kvB.
    min_tx_fee: FeeRate::from_sat_per_kwu(2_500),
    fee_market: FeeMarket::Auction(Auction {
        // An hour, Litecoin Core's `DEFAULT_TX_CONFIRM_TARGET`, and two blocks, at 2.5
        // minutes a block.
        target_blocks: [24, 6, 2],
        block_vsize: 1_000_000,
        // Only the whole-number route, which every mempool.space deployment serves.
        api_route: "/v1/fees/recommended",
        api_fallback_route: None,
    }),
    // Litecoin Core relays replacements only with `-mempoolreplacement`, off by default.
    replacement: Replacement::WhenConfigured,
    bump_method: Some(BumpMethod::ChildPaysForParent),
    has_height_locktime: true,
    sighash_fork_id: None,
    has_cash_tokens: false,
    has_slp_tokens: false,
    confirmation_watch_depth: 6,
    block_interval_seconds: 150,
    coinbase_maturity: 100,
    pegout_maturity: 6,
    address_notes: &[AddressNote {
        prefix: "3",
        kind: TxWarningKind::AmbiguousAddress,
        message: "This legacy 3... address is valid on both Litecoin and Bitcoin. Confirm the recipient expects Litecoin before sending.",
    }],
    // An MWEB address isn't an output script, and Electrum's scripthash index can't see
    // its extension block. `g` and `f` are witness versions 8 and 9, Litecoin Core's
    // `MWEB_HOG_ADDR_WITNESS_VERSION` and `MWEB_PEGIN_WITNESS_VERSION`. No key signs for
    // either.
    address_refusals: &[
        AddressRefusal {
            prefix: "ltcmweb",
            message: "Jelly cannot send to or scan Litecoin MWEB addresses. Use a regular Litecoin address.",
        },
        AddressRefusal {
            prefix: "ltc1g",
            message: "This address belongs to Litecoin's MWEB, and nobody holds a key to it. A payment to it would be lost. Use a regular Litecoin address.",
        },
        AddressRefusal {
            prefix: "ltc1f",
            message: "This address moves coins into Litecoin's MWEB, which Jelly cannot do. Use a regular Litecoin address.",
        },
    ],
    fee_ceiling: Amount::from_base_units(2_000_000),
    // The relay floor, not Core's higher consolidation rate, so coin selection
    // doesn't overprice change.
    long_term_fee_rate: FeeRate::from_sat_per_kwu(250),
};

pub const ENTRY: &dyn ChainEntry = &UtxoEntry {
    spec: &SPEC,
    params: &PARAMS,
    wif: WifFormat { version: 0xb0, has_script_offsets: true, name: "Litecoin WIF key" },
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
