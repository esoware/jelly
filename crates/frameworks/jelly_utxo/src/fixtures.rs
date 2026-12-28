use std::sync::LazyLock;

use bitcoin::consensus::deserialize;
use bitcoin::hashes::Hash as _;
use bitcoin::{OutPoint, ScriptBuf, Transaction, Txid};
use jelly_core::{Address, AddressError, Amount, FeeRate, ScriptKind, SendAmount};

use crate::address::AddressCodec;
use crate::build::{BuildRequest, BuiltTx, Source, build_tx};
use crate::cpfp::Waiting;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::{
    AddressNote, Auction, BumpMethod, DustRule, FeeMarket, KnownBlock, UtxoParams,
};
use crate::preview::PreviewQuote;
use crate::select::{HeldCoins, LeftOut, Selection, SelectionRequest, select_coins};
use crate::sign::sign_tx;
use crate::test_util::{TIP, TestKey, fixture_txid, test_key, tx_paying, tx_spending, units};
use crate::utxo::{Origin, Utxo};

pub(crate) static BITCOIN: LazyLock<UtxoParams> = LazyLock::new(|| shipped(&jelly_bitcoin::PARAMS));
pub(crate) static LITECOIN: LazyLock<UtxoParams> =
    LazyLock::new(|| shipped(&jelly_litecoin::PARAMS));
pub(crate) static BITCOIN_CASH: LazyLock<UtxoParams> =
    LazyLock::new(|| shipped(&jelly_bitcoin_cash::PARAMS));
pub(crate) static DOGECOIN: LazyLock<UtxoParams> =
    LazyLock::new(|| shipped(&jelly_dogecoin::PARAMS));

pub(crate) const FUNDED_SAT: u64 = 200_000;
pub(crate) const RECEIVED_SAT: u64 = 190_000;

pub(crate) const ONE_PER_VB: FeeRate = FeeRate::from_sat_per_kwu(250);
pub(crate) const TEN_PER_VB: FeeRate = FeeRate::from_sat_per_kwu(2_500);

pub(crate) const FLOOR_QUOTE: PreviewQuote = PreviewQuote {
    fast: ONE_PER_VB,
    slow_market: ONE_PER_VB,
    is_market_read: true,
    evicted: 0,
    waiting: Waiting::Nothing,
    left_out: LeftOut {
        held: HeldCoins {
            unconfirmed: Amount::ZERO,
            maturing: Amount::ZERO,
            blocks_left: 0,
            with_tokens: Amount::ZERO,
            below_fee: Amount::ZERO,
        },
        overflow_count: 0,
        overflow: Amount::ZERO,
    },
};

#[derive(Debug)]
struct ShippedCodec(&'static dyn jelly_utxo::AddressCodec);

impl AddressCodec for ShippedCodec {
    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        self.0.validate(value)
    }

    fn script_pubkey(&self, value: &str) -> Option<Vec<u8>> {
        self.0.script_pubkey(value)
    }

    fn address_of(&self, script_pubkey: &[u8]) -> Option<String> {
        self.0.address_of(script_pubkey)
    }
}

/// The chain crates link this crate's library build, whose `UtxoParams` is a different
/// type from the one these tests see.
fn shipped(params: &jelly_utxo::UtxoParams) -> UtxoParams {
    let jelly_utxo::UtxoParams {
        chain,
        codec,
        script_kinds,
        fee_rate_unit,
        genesis,
        checkpoint,
        is_merge_mined,
        scan_stream,
        dust,
        min_relay_fee,
        incremental_relay_fee,
        max_stated_floor,
        max_money,
        min_tx_fee,
        fee_market,
        should_signal_replacement,
        bump_method,
        has_height_locktime,
        has_fork_id,
        has_cash_tokens,
        has_slp_tokens,
        message_magic,
        block_interval_seconds,
        coinbase_maturity,
        pegout_maturity,
        address_notes,
        fee_ceiling,
        long_term_fee_rate,
        // The fakes serve blocks nobody mined.
        ..
    } = *params;
    UtxoParams {
        chain,
        codec: Box::leak(Box::new(ShippedCodec(codec))),
        script_kinds,
        fee_rate_unit,
        genesis,
        checkpoint: checkpoint
            .map(|jelly_utxo::KnownBlock { height, hash }| KnownBlock { height, hash }),
        is_merge_mined,
        block_proof: None,
        scan_stream,
        dust: match dust {
            jelly_utxo::DustRule::RelayFee(rate) => DustRule::RelayFee(rate),
            jelly_utxo::DustRule::Fixed(limit) => DustRule::Fixed(limit),
        },
        min_relay_fee,
        incremental_relay_fee,
        max_stated_floor,
        max_money,
        min_tx_fee,
        fee_market: match fee_market {
            jelly_utxo::FeeMarket::Auction(jelly_utxo::Auction {
                target_blocks,
                api_route,
                api_fallback_route,
            }) => FeeMarket::Auction(Auction { target_blocks, api_route, api_fallback_route }),
            jelly_utxo::FeeMarket::Flat => FeeMarket::Flat,
        },
        should_signal_replacement,
        bump_method: bump_method.map(|method| match method {
            jelly_utxo::BumpMethod::Replace { level_step } => BumpMethod::Replace { level_step },
            jelly_utxo::BumpMethod::ChildPaysForParent => BumpMethod::ChildPaysForParent,
        }),
        has_height_locktime,
        has_fork_id,
        has_cash_tokens,
        has_slp_tokens,
        message_magic,
        block_interval_seconds,
        coinbase_maturity,
        pegout_maturity,
        address_notes: address_notes
            .iter()
            .map(|&jelly_utxo::AddressNote { prefix, message }| AddressNote { prefix, message })
            .collect::<Vec<_>>()
            .leak(),
        fee_ceiling,
        long_term_fee_rate,
    }
}

fn utxo(key: &TestKey, seed: u8, value: u64, height: Option<u32>, origin: Origin) -> Utxo {
    Utxo::new(
        OutPoint { txid: fixture_txid(usize::from(seed)), vout: u32::from(seed) },
        units(value),
        key.script().clone(),
        height,
        origin,
    )
}

pub(crate) fn confirmed(key: &TestKey, seed: u8, value: u64) -> Utxo {
    utxo(key, seed, value, Some(TIP), Origin::Ordinary)
}

pub(crate) fn unconfirmed(key: &TestKey, seed: u8, value: u64) -> Utxo {
    utxo(key, seed, value, None, Origin::Own)
}

pub(crate) fn incoming(key: &TestKey, seed: u8, value: u64) -> Utxo {
    utxo(key, seed, value, None, Origin::Ordinary)
}

#[derive(Debug)]
pub(crate) struct Scene {
    pub(crate) params: UtxoParams,
    pub(crate) ours: TestKey,
    pub(crate) theirs: TestKey,
}

/// Every change figure in the tests assumes this long-term rate.
pub(crate) fn scene(params: &UtxoParams, kind: ScriptKind) -> Scene {
    Scene {
        params: UtxoParams { long_term_fee_rate: ONE_PER_VB.max(params.min_relay_fee), ..*params },
        ours: test_key(params, kind, 1),
        theirs: test_key(params, kind, 2),
    }
}

pub(crate) fn bitcoin_scene() -> Scene {
    scene(&BITCOIN, ScriptKind::P2wpkh)
}

pub(crate) fn litecoin_scene() -> Scene {
    scene(&LITECOIN, ScriptKind::P2wpkh)
}

pub(crate) fn bitcoin_cash_scene() -> Scene {
    scene(&BITCOIN_CASH, ScriptKind::P2pkh)
}

impl Scene {
    pub(crate) fn coins(&self, values: &[u64]) -> Vec<Utxo> {
        values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let seed = u8::try_from(index + 1).expect("a scene names at most 255 coins");
                confirmed(&self.ours, seed, *value)
            })
            .collect()
    }

    /// A seed byte names at most 255 fixture coins, so these share one txid that
    /// `fixture_txid` never returns.
    pub(crate) fn many_coins(&self, count: u32, value: impl Fn(u32) -> u64) -> Vec<Utxo> {
        let txid = Txid::from_byte_array([0xcc; 32]);
        (0..count)
            .map(|vout| {
                Utxo::new(
                    OutPoint { txid, vout },
                    units(value(vout)),
                    self.ours.script().clone(),
                    Some(TIP),
                    Origin::Ordinary,
                )
            })
            .collect()
    }

    pub(crate) fn request<'a>(
        &'a self,
        amount: Option<u64>,
        rate: FeeRate,
        coins: &'a [Utxo],
    ) -> BuildRequest<'a> {
        BuildRequest {
            sources: self.own_source().to_vec(),
            to: self.theirs.address(),
            to_script: self.theirs.script().script_pubkey(),
            amount: amount
                .map_or(SendAmount::Max, |value| SendAmount::Exact { value: units(value) }),
            fee_rate: rate,
            coins,
            tip_height: TIP,
            relay_floor: self.params.min_relay_fee,
        }
    }

    pub(crate) fn own_source(&self) -> [Source<'_>; 1] {
        [Source { address: self.ours.address(), script: self.ours.script() }]
    }

    pub(crate) fn build(
        &self,
        amount: Option<u64>,
        rate: FeeRate,
        coins: &[Utxo],
    ) -> Result<BuiltTx, UtxoError> {
        build_tx(&self.params, &self.request(amount, rate, coins))
    }

    pub(crate) fn build_from(
        &self,
        keys: &[&TestKey],
        amount: Option<u64>,
        rate: FeeRate,
        coins: &[Utxo],
    ) -> Result<BuiltTx, UtxoError> {
        let sources = keys
            .iter()
            .map(|key| Source { address: key.address(), script: key.script() })
            .collect();
        let request = BuildRequest { sources, ..self.request(amount, rate, coins) };
        build_tx(&self.params, &request)
    }

    pub(crate) fn selection(&self, target: u64, rate: FeeRate) -> SelectionRequest<'_> {
        SelectionRequest {
            amount: SendAmount::Exact { value: units(target) },
            fee_rate: rate,
            long_term_fee_rate: ONE_PER_VB,
            recipient_script_pubkey: self.theirs.script().script_pubkey(),
            tip_height: TIP,
        }
    }

    pub(crate) fn send_max(&self, rate: FeeRate) -> SelectionRequest<'_> {
        SelectionRequest { amount: SendAmount::Max, ..self.selection(0, rate) }
    }

    pub(crate) fn select(
        &self,
        request: &SelectionRequest<'_>,
        coins: &[Utxo],
    ) -> Result<Selection, UtxoError> {
        select_coins(&self.params, request, coins)
    }
}

pub(crate) struct Received {
    pub(crate) ours: TestKey,
    pub(crate) theirs: TestKey,
    pub(crate) funding: Transaction,
    pub(crate) payment: Transaction,
}

pub(crate) fn received() -> Received {
    let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
    let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);
    let funding = tx_paying(&[(theirs.script_pubkey(), FUNDED_SAT)]);
    let payment = tx_spending(&funding, 0, &[(ours.script_pubkey(), RECEIVED_SAT)]);
    Received { ours, theirs, funding, payment }
}

pub(crate) fn sent_original(
    scene: &Scene,
    amount: Option<u64>,
    rate: FeeRate,
    funded: u64,
) -> Original {
    sent_original_from(scene, amount, rate, &[confirmed(&scene.ours, 1, funded)])
}

pub(crate) fn sent_original_from(
    scene: &Scene,
    amount: Option<u64>,
    rate: FeeRate,
    coins: &[Utxo],
) -> Original {
    let built = scene.build(amount, rate, coins).expect("the scene builds the send");
    let signed = sign_tx(&scene.params, &built.payload, &[scene.ours.material()])
        .expect("the scene's own key signs");
    let spent: Vec<(ScriptBuf, u64)> = built
        .payload
        .prevouts()
        .into_iter()
        .map(|txout| (txout.script_pubkey, txout.value.to_sat()))
        .collect();
    let funding = [tx_paying(&spent)];
    // The inputs have to name the funding fixture's outpoints for the original to
    // resolve.
    let mut tx: Transaction = deserialize(&signed.raw).expect("a signed transaction decodes");
    for (vout, txin) in (0..).zip(&mut tx.input) {
        txin.previous_output = OutPoint { txid: funding[0].compute_txid(), vout };
    }
    Original::new(tx, &funding).expect("the original resolves against its funding")
}
