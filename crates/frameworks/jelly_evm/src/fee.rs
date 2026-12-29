use alloy::primitives::Bytes;
use jelly_core::{FeeLevel, FeeSelection, TxRequest};

use crate::error::EvmError;
use crate::params::EvmParams;
use crate::rpc::FeeHistory;
use crate::units;

/// What the OP Stack charges apart from gas. A network off it charges neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StackFees {
    pub(crate) l1_data_wei: u128,
    pub(crate) operator: OperatorFee,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OperatorFee {
    pub(crate) expected_wei: u128,
    /// For the whole gas limit. The network returns what the gas left unused had cost.
    pub(crate) max_wei: u128,
}

impl StackFees {
    pub(crate) fn expected_wei(self) -> Result<u128, EvmError> {
        self.l1_data_wei
            .checked_add(self.operator.expected_wei)
            .ok_or(EvmError::FeeOverflow { field: "network fee" })
    }

    pub(crate) fn max_wei(self) -> Result<u128, EvmError> {
        self.l1_data_wei
            .checked_add(self.operator.max_wei)
            .ok_or(EvmError::FeeOverflow { field: "network fee" })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FeePair {
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
}

impl FeePair {
    pub(crate) const ZERO: Self = Self { max_fee_per_gas: 0, max_priority_fee_per_gas: 0 };

    pub(crate) const fn new(
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> Result<Self, EvmError> {
        if max_priority_fee_per_gas > max_fee_per_gas {
            return Err(EvmError::TipAboveCap {
                tip_wei_per_gas: max_priority_fee_per_gas,
                cap_wei_per_gas: max_fee_per_gas,
            });
        }
        Ok(Self { max_fee_per_gas, max_priority_fee_per_gas })
    }

    pub(crate) const fn max_fee_per_gas(self) -> u128 {
        self.max_fee_per_gas
    }

    pub(crate) const fn max_priority_fee_per_gas(self) -> u128 {
        self.max_priority_fee_per_gas
    }

    /// The node requires the balance to cover this, so a send-max subtracts it.
    pub(crate) fn max_cost_wei(self, gas_limit: u64) -> Result<u128, EvmError> {
        units::cost("max fee", self.max_fee_per_gas, gas_limit)
    }

    pub(crate) fn expected_cost_wei(
        self,
        gas_limit: u64,
        base_fee_per_gas: u128,
    ) -> Result<u128, EvmError> {
        let per_gas = base_fee_per_gas
            .checked_add(self.max_priority_fee_per_gas)
            .ok_or(EvmError::FeeOverflow { field: "expected fee" })?
            .min(self.max_fee_per_gas);
        units::cost("expected fee", per_gas, gas_limit)
    }

    /// Geth and its forks require both halves at least 10 percent higher, and one wei
    /// short is a refusal. An equal half is one too, zero included.
    pub(crate) fn replacement_floor(self) -> Result<Self, EvmError> {
        let raised = |field, wei| Ok(units::scale_pct_up(field, wei, 110)?.max(1));
        Self::new(
            raised("max fee per gas", self.max_fee_per_gas)?,
            raised("max priority fee per gas", self.max_priority_fee_per_gas)?,
        )
    }

    /// Neither tip is above its own cap, so the higher tip is never above the higher cap.
    #[must_use]
    pub(crate) fn raised_to(self, floor: Self) -> Self {
        Self {
            max_fee_per_gas: self.max_fee_per_gas.max(floor.max_fee_per_gas),
            max_priority_fee_per_gas: self
                .max_priority_fee_per_gas
                .max(floor.max_priority_fee_per_gas),
        }
    }

    pub(crate) const fn clears(self, floor: Self) -> bool {
        self.max_fee_per_gas >= floor.max_fee_per_gas
            && self.max_priority_fee_per_gas >= floor.max_priority_fee_per_gas
    }

    pub(crate) fn custom(self, gas_limit: u64) -> FeeSelection {
        FeeSelection::Evm {
            gas_limit: Some(gas_limit.to_string()),
            max_fee_per_gas: Some(self.max_fee_per_gas.to_string()),
            max_priority_fee_per_gas: Some(self.max_priority_fee_per_gas.to_string()),
        }
    }
}

/// After `MetaMask`'s `eth_feeHistory` estimator. Its tip floors of one to two gwei suit
/// only Ethereum, so each network's own floor and ceiling bound the tip instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LevelTuning {
    percentile: u8,
    tip_pct: u64,
}

/// In [`FeeLevel::ALL`] order, which is also the order of the reward columns.
const LEVELS: [LevelTuning; 3] = [
    LevelTuning { percentile: 10, tip_pct: 94 },
    LevelTuning { percentile: 20, tip_pct: 97 },
    LevelTuning { percentile: 30, tip_pct: 98 },
];

pub(crate) const REWARD_PERCENTILES: [u8; 3] =
    [LEVELS[0].percentile, LEVELS[1].percentile, LEVELS[2].percentile];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FeeMarket {
    base_fee_per_gas: u128,
    levels: [FeePair; 3],
}

impl FeeMarket {
    pub(crate) fn from_history(history: &FeeHistory, params: &EvmParams) -> Result<Self, EvmError> {
        let base_fee_per_gas = history.predicted_base_fee()?;
        let mut levels = [FeePair::ZERO; 3];
        for (column, (slot, tuning)) in levels.iter_mut().zip(LEVELS).enumerate() {
            let sampled =
                units::scale_pct("priority fee", median(&history.column(column)?), tuning.tip_pct)?
                    .max(params.min_priority_fee_wei);
            let tip = params.max_priority_fee_wei.map_or(sampled, |ceiling| sampled.min(ceiling));
            // Full blocks double the base fee in 72 seconds on Ethereum and in 35 on Base.
            let cap = units::scale_pct_up("max fee per gas", base_fee_per_gas, 200)?
                .checked_add(tip)
                .ok_or(EvmError::FeeOverflow { field: "max fee per gas" })?;
            *slot = FeePair::new(cap, tip)?;
        }
        Ok(Self { base_fee_per_gas, levels })
    }

    pub(crate) const fn base_fee_per_gas(self) -> u128 {
        self.base_fee_per_gas
    }

    pub(crate) const fn level(self, level: FeeLevel) -> FeePair {
        level.pick(self.levels)
    }

    pub(crate) fn levels(self) -> impl Iterator<Item = (FeeLevel, FeePair)> {
        FeeLevel::ALL.into_iter().zip(self.levels)
    }
}

/// Adds half the gap instead of halving the sum, which could overflow.
fn median(values: &[u128]) -> u128 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        return sorted[middle];
    }
    let (lower, upper) = (sorted[middle - 1], sorted[middle]);
    lower + (upper - lower) / 2
}

/// Shown in the preview, because a hand-set limit was never checked against the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GasSource {
    Estimated,
    UserOverride,
}

const TRANSFER_GAS: u64 = 21_000;

/// The estimate reflects state now, not at inclusion.
const GAS_PADDING_PCT: u64 = 20;

/// What an ERC-20 transfer costs more once the recipient's balance has emptied. This is EIP-8037's
/// price, which Ethereum charges from 26 January 2027 on. It is 20,000 elsewhere.
const NEW_SLOT_GAS: u64 = 97_920;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GasLimit {
    limit: u64,
    /// Unpadded. Unused gas is refunded, so this, not the limit, prices the expected fee.
    expected: u64,
    source: GasSource,
}

impl GasLimit {
    pub(crate) const fn new(
        limit: u64,
        source: GasSource,
        params: &EvmParams,
    ) -> Result<Self, EvmError> {
        if let Some(cap_gas) = params.max_tx_gas
            && limit > cap_gas
        {
            return Err(EvmError::GasAboveCap { gas_limit: limit, cap_gas });
        }
        Ok(Self { limit, expected: limit, source })
    }

    /// Only a payment that runs no code costs exactly 21,000, under EIP-2780 too.
    pub(crate) fn estimated(
        estimate: u64,
        is_token_transfer: bool,
        params: &EvmParams,
    ) -> Result<Self, EvmError> {
        let gas = Self::new(estimate, GasSource::Estimated, params)?;
        let padding_pct = if estimate == TRANSFER_GAS { 0 } else { GAS_PADDING_PCT };
        let new_slot = if is_token_transfer { NEW_SLOT_GAS } else { 0 };
        let padding = (estimate.saturating_mul(padding_pct) / 100).max(new_slot);
        let padded = estimate.saturating_add(padding);
        Ok(Self { limit: params.max_tx_gas.map_or(padded, |cap_gas| padded.min(cap_gas)), ..gas })
    }

    pub(crate) const fn limit(self) -> u64 {
        self.limit
    }

    pub(crate) const fn expected(self) -> u64 {
        self.expected
    }

    pub(crate) const fn source(self) -> GasSource {
        self.source
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Overrides {
    pub(crate) level: FeeLevel,
    pub(crate) gas_limit: Option<u64>,
    pub(crate) max_fee_per_gas: Option<u128>,
    pub(crate) max_priority_fee_per_gas: Option<u128>,
    pub(crate) nonce: Option<u64>,
    pub(crate) calldata: Option<Bytes>,
}

impl Overrides {
    pub(crate) fn of(request: &TxRequest) -> Result<Self, EvmError> {
        let calldata = request
            .data
            .as_deref()
            .map(|text| units::parse_hex("calldata", text).map(Bytes::from))
            .transpose()?
            .filter(|calldata| !calldata.is_empty());
        Ok(Self { nonce: request.nonce, calldata, ..Self::price_of(&request.fee)? })
    }

    pub(crate) fn price_of(selection: &FeeSelection) -> Result<Self, EvmError> {
        match *selection {
            FeeSelection::Level { level } => Ok(Self { level, ..Self::AUTOMATIC }),
            FeeSelection::Evm {
                ref gas_limit,
                ref max_fee_per_gas,
                ref max_priority_fee_per_gas,
            } => {
                let max_fee_per_gas = max_fee_per_gas
                    .as_deref()
                    .map(|text| units::parse_integer("max fee per gas", text))
                    .transpose()?;
                let max_priority_fee_per_gas = max_priority_fee_per_gas
                    .as_deref()
                    .map(|text| units::parse_integer("max priority fee per gas", text))
                    .transpose()?;
                let gas_limit = gas_limit
                    .as_deref()
                    .map(|text| units::parse_gas("gas limit", text))
                    .transpose()?;
                Ok(Self { gas_limit, max_fee_per_gas, max_priority_fee_per_gas, ..Self::AUTOMATIC })
            }
            FeeSelection::Rate { .. }
            | FeeSelection::Solana { .. }
            | FeeSelection::Total { .. } => Err(EvmError::ForeignFeeSelection),
        }
    }

    pub(crate) const AUTOMATIC: Self = Self {
        level: FeeLevel::Normal,
        gas_limit: None,
        max_fee_per_gas: None,
        max_priority_fee_per_gas: None,
        nonce: None,
        calldata: None,
    };

    pub(crate) const fn pins_the_fee(&self) -> bool {
        self.max_fee_per_gas.is_some() && self.max_priority_fee_per_gas.is_some()
    }

    pub(crate) fn pair(
        &self,
        automatic: FeePair,
        floor: Option<FeePair>,
    ) -> Result<FeePair, EvmError> {
        let default = match floor {
            Some(floor) => automatic.raised_to(floor),
            None => automatic,
        };
        FeePair::new(
            self.max_fee_per_gas.unwrap_or_else(|| default.max_fee_per_gas()),
            self.max_priority_fee_per_gas.unwrap_or_else(|| default.max_priority_fee_per_gas()),
        )
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{Amount, AssetId, ChainId, test_util::TxRequestBuilder};

    use super::*;
    use crate::fixtures::{AVALANCHE, BASE, BSC, ETHEREUM, NETWORKS, POLYGON};

    const GWEI: u128 = 1_000_000_000;

    fn history(body: &str) -> FeeHistory {
        serde_json::from_str(body).expect("the recorded answer decodes")
    }

    #[test]
    fn a_pair_refuses_a_tip_above_its_cap() {
        FeePair::new(30 * GWEI, GWEI).unwrap();
        let refused = FeePair::new(GWEI, 30 * GWEI).expect_err("the tip is above the cap");
        assert_eq!(
            refused.to_string(),
            "The priority fee of 30 gwei per gas exceeds the maximum fee of 1 gwei per gas."
        );
    }

    #[test]
    fn the_worst_case_uses_the_cap_and_the_estimate_uses_the_base_fee() {
        let pair = FeePair::new(30 * GWEI, 2 * GWEI).expect("a pair");
        assert_eq!(pair.max_cost_wei(21_000).expect("cost"), 30 * GWEI * 21_000);
        assert_eq!(pair.expected_cost_wei(21_000, 10 * GWEI).expect("cost"), 12 * GWEI * 21_000);
        assert_eq!(
            pair.expected_cost_wei(21_000, 100 * GWEI).expect("cost"),
            30 * GWEI * 21_000,
            "the estimate never rises above the cap"
        );
    }

    #[test]
    fn a_replacement_floor_is_a_tenth_higher_on_both_halves_and_rounds_up() {
        let original = FeePair::new(101, 11).expect("a pair");
        let floor = original.replacement_floor().expect("a floor");
        assert_eq!(floor.max_fee_per_gas(), 112, "101 * 1.1 rounded up");
        assert_eq!(floor.max_priority_fee_per_gas(), 13, "11 * 1.1 rounded up");
        assert!(floor.clears(floor));
        assert!(!original.clears(floor));
        assert!(FeePair::new(112, 13).expect("a pair").clears(floor));
        assert!(!FeePair::new(112, 12).expect("a pair").clears(floor), "both halves must clear");
    }

    const RISING: &str = r#"{
        "baseFeePerGas":["0x2540be400","0x28fa6ae00","0x2cb417800","0x2cb417800"],
        "reward":[
            ["0x3b9aca00","0x77359400","0xb2d05e00"],
            ["0x3b9aca00","0x77359400","0xee6b2800"],
            ["0x77359400","0xb2d05e00","0x12a05f200"]
        ]
    }"#;

    #[test]
    fn the_levels_follow_metamask_and_ask_for_their_percentiles_in_level_order() {
        assert_eq!(REWARD_PERCENTILES, [10, 20, 30]);
        assert!(LEVELS.array_windows().all(|[slower, faster]| {
            slower.percentile < faster.percentile && slower.tip_pct <= faster.tip_pct
        }));
    }

    #[test]
    fn each_level_scales_the_median_of_its_percentile_and_the_next_base_fee() {
        let market = FeeMarket::from_history(&history(RISING), &ETHEREUM).expect("a market");
        assert_eq!(market.base_fee_per_gas(), 12 * GWEI);

        let slow = market.level(FeeLevel::Slow);
        assert_eq!(slow.max_priority_fee_per_gas(), 940_000_000, "94 percent of one gwei");
        assert_eq!(slow.max_fee_per_gas(), 24 * GWEI + 940_000_000, "twice twelve");

        let normal = market.level(FeeLevel::Normal);
        assert_eq!(normal.max_priority_fee_per_gas(), 1_940_000_000, "97 percent of two gwei");
        assert_eq!(normal.max_fee_per_gas(), 24 * GWEI + 1_940_000_000);

        let fast = market.level(FeeLevel::Fast);
        assert_eq!(fast.max_priority_fee_per_gas(), 3_920_000_000, "98 percent of four gwei");
        assert_eq!(fast.max_fee_per_gas(), 24 * GWEI + 3_920_000_000);

        let listed: Vec<(FeeLevel, FeePair)> = market.levels().collect();
        assert_eq!(
            listed,
            vec![(FeeLevel::Slow, slow), (FeeLevel::Normal, normal), (FeeLevel::Fast, fast)]
        );
    }

    /// The blocks and the medium and high tips of `MetaMask`'s own estimator test, whose slowest
    /// tip has a higher floor.
    #[test]
    fn the_levels_sample_blocks_whose_columns_are_out_of_order() {
        let body = r#"{
            "baseFeePerGas":["0x45d964b800","0x174876e800","0x2e90edd000"],
            "reward":[
                ["0x0","0x3b9aca00","0x0"],
                ["0x1dcd6500","0x5f5e1000","0xb2d05e00"],
                ["0x1dcd6500","0x77359400","0xb2d05e00"]
            ]
        }"#;
        let market = FeeMarket::from_history(&history(body), &ETHEREUM).expect("a market");
        for (level, tip, cap) in [
            (FeeLevel::Slow, 470_000_000, 400_470_000_000),
            (FeeLevel::Normal, 1_552_000_000, 401_552_000_000),
            (FeeLevel::Fast, 2_940_000_000, 402_940_000_000),
        ] {
            let pair = market.level(level);
            assert_eq!(pair.max_priority_fee_per_gas(), tip, "{level}");
            assert_eq!(pair.max_fee_per_gas(), cap, "{level}");
        }
    }

    /// The highest rise of the base fee per block, in ten-thousandths: EIP-1559's denominator of 8,
    /// Base's elasticity of 5 over 1,000, and Bor's denominator of 64 at a 65 percent target.
    #[test]
    fn every_level_stays_payable_through_half_a_minute_of_full_blocks() {
        for (params, rise) in [(ETHEREUM, 1_250), (BASE, 40), (POLYGON, 84)] {
            let body = r#"{"baseFeePerGas":["0x174876e800","0x174876e800"]}"#;
            let market = FeeMarket::from_history(&history(body), &params).expect("a market");
            let mut base_fee = market.base_fee_per_gas();
            for _ in 0..30_000 / params.block_millis {
                base_fee += base_fee * rise / 10_000;
            }
            for (level, pair) in market.levels() {
                let cap = pair.max_fee_per_gas();
                assert!(cap > base_fee, "{:?} {level}: {cap} is under {base_fee}", params.chain);
            }
        }
    }

    #[test]
    fn a_tip_no_market_asks_for_is_not_taken_from_a_node() {
        let body = r#"{"baseFeePerGas":["0x0","0x0"],
            "reward":[["0x48c27395000","0x48c27395000","0x48c27395000"]]}"#;
        for params in NETWORKS {
            let market = FeeMarket::from_history(&history(body), &params).expect("a market");
            for (level, pair) in market.levels() {
                let fee_wei = pair.max_cost_wei(TRANSFER_GAS).expect("a fee");
                let chain = params.chain;
                assert!(fee_wei < 25_000_000_000_000_000, "{chain:?} {level}: {fee_wei}");
            }
        }
    }

    #[test]
    fn a_faster_level_never_pays_less_than_a_slower_one() {
        let lopsided = r#"{
            "baseFeePerGas":["0x1","0x5"],
            "reward":[["0x0","0x0","0x9"],["0x2","0x2","0x2"],["0x1","0x64","0x3e8"]]
        }"#;
        for params in NETWORKS {
            for body in [RISING, lopsided] {
                let market = FeeMarket::from_history(&history(body), &params).expect("a market");
                let pairs: Vec<FeePair> = market.levels().map(|(_, pair)| pair).collect();
                assert!(
                    pairs.array_windows().all(|[slower, faster]| faster.clears(*slower)),
                    "{:?}: {pairs:?}",
                    params.chain
                );
            }
        }
    }

    #[test]
    fn empty_blocks_and_a_missing_reward_matrix_fall_back_to_the_network_floor() {
        for params in NETWORKS {
            for body in [
                r#"{"baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"reward":[["0x0","0x0","0x0"]]}"#,
                r#"{"baseFeePerGas":["0x3b9aca00","0x3b9aca00"]}"#,
                "{}",
            ] {
                let market = FeeMarket::from_history(&history(body), &params).expect("a market");
                for (level, pair) in market.levels() {
                    assert_eq!(
                        pair.max_priority_fee_per_gas(),
                        params.min_priority_fee_wei,
                        "{level}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_level_is_held_under_the_network_ceiling() {
        let body = r#"{
            "baseFeePerGas":["0x12a05f200","0x12a05f200"],
            "reward":[["0x306252700","0x306252700","0x306252700"]]
        }"#;
        let market = FeeMarket::from_history(&history(body), &AVALANCHE).expect("a market");
        for (level, pair) in market.levels() {
            assert_eq!(pair.max_priority_fee_per_gas(), 150, "{level}");
        }
        assert_eq!(market.level(FeeLevel::Slow).max_fee_per_gas(), 10 * GWEI + 150);

        let quiet =
            r#"{"baseFeePerGas":["0x12a05f200","0x12a05f200"],"reward":[["0x64","0x64","0x64"]]}"#;
        let market = FeeMarket::from_history(&history(quiet), &AVALANCHE).expect("a market");
        assert_eq!(
            market.level(FeeLevel::Fast).max_priority_fee_per_gas(),
            98,
            "a tip under the ceiling is kept"
        );
    }

    #[test]
    fn a_chain_without_a_base_fee_prices_every_level_as_a_gas_price() {
        let body = r#"{
            "baseFeePerGas":["0x0","0x0"],
            "reward":[["0x2faf080","0x5f5e100","0xbebc200"]]
        }"#;
        let market = FeeMarket::from_history(&history(body), &BSC).expect("a market");
        for (level, pair) in market.levels() {
            assert_eq!(pair.max_fee_per_gas(), pair.max_priority_fee_per_gas(), "{level}");
        }
        assert_eq!(
            market.level(FeeLevel::Slow).max_priority_fee_per_gas(),
            50_000_000,
            "94 percent of the floor is held at the floor"
        );
        assert_eq!(market.level(FeeLevel::Normal).max_priority_fee_per_gas(), 97_000_000);
        assert_eq!(market.level(FeeLevel::Fast).max_priority_fee_per_gas(), 196_000_000);
    }

    #[test]
    fn a_median_ignores_arrival_order_and_averages_the_even_case_without_overflow() {
        assert_eq!(median(&[]), 0);
        assert_eq!(median(&[7]), 7);
        assert_eq!(median(&[10, 20, 30, 40]), 25);
        assert_eq!(median(&[40, 10, 30, 20]), 25, "the order it arrives in does not matter");
        assert_eq!(median(&[u128::MAX, u128::MAX]), u128::MAX, "two maxima do not overflow");
    }

    #[test]
    fn a_gas_limit_is_padded_and_capped_at_the_eip_7825_ceiling() {
        const MAX_TX_GAS: u64 = 16_777_216;
        let gas = GasLimit::estimated(65_000, false, &ETHEREUM).expect("a limit");
        assert_eq!(gas.limit(), 78_000);
        assert_eq!(gas.expected(), 65_000, "the fee to expect is priced on the estimate");
        assert_eq!(gas.source(), GasSource::Estimated);

        let transfer = GasLimit::estimated(21_000, false, &ETHEREUM).expect("a limit");
        assert_eq!(transfer.limit(), 21_000, "a transfer that runs no code is never padded");
        assert_eq!(transfer.expected(), 21_000);

        let token = GasLimit::estimated(46_109, true, &ETHEREUM).expect("a limit");
        assert_eq!(token.limit(), 46_109 + 97_920, "it can fill an emptied balance");
        assert_eq!(token.expected(), 46_109, "the fee to expect leaves the new slot out");
        let dear = GasLimit::estimated(1_000_000, true, &ETHEREUM).expect("a limit");
        assert_eq!(dear.limit(), 1_200_000, "a fifth covers it");

        GasLimit::new(MAX_TX_GAS, GasSource::UserOverride, &ETHEREUM).unwrap();
        assert!(matches!(
            GasLimit::new(MAX_TX_GAS + 1, GasSource::UserOverride, &ETHEREUM),
            Err(EvmError::GasAboveCap { cap_gas, .. }) if cap_gas == MAX_TX_GAS
        ));
        for estimate in [MAX_TX_GAS - 1, MAX_TX_GAS] {
            let capped = GasLimit::estimated(estimate, false, &ETHEREUM).expect("a valid estimate");
            assert_eq!(capped.limit(), MAX_TX_GAS, "only the padding is capped");
            assert_eq!(capped.expected(), estimate);
        }
        assert!(matches!(
            GasLimit::estimated(MAX_TX_GAS + 1, false, &ETHEREUM),
            Err(EvmError::GasAboveCap { cap_gas, .. }) if cap_gas == MAX_TX_GAS
        ));
        assert!(matches!(
            GasLimit::estimated(u64::MAX, false, &ETHEREUM),
            Err(EvmError::GasAboveCap { .. })
        ));
    }

    /// `MetaMask`'s recorded estimates before and after EIP-2780, with that EIP's final price for a
    /// new account.
    #[test]
    fn a_limit_covers_the_estimate_of_every_transfer_on_both_sides_of_eip_2780() {
        for (transfer, estimates) in [
            ("to oneself", [21_000, 12_000]),
            ("of nothing", [21_000, 15_000]),
            ("to an existing account", [21_000, 21_000]),
            ("to a delegated account", [26_000, 27_500]),
            ("from a delegated account", [27_000, 29_492]),
            ("to a new account", [21_000, 204_600]),
        ] {
            for estimate in estimates {
                let gas = GasLimit::estimated(estimate, false, &ETHEREUM).expect("a limit");
                assert!(gas.limit() >= estimate, "{transfer}: {} for {estimate}", gas.limit());
                assert_eq!(gas.expected(), estimate, "{transfer}");
            }
        }
        let to_new = GasLimit::estimated(204_600, false, &ETHEREUM).expect("a limit");
        assert_eq!(to_new.limit(), 245_520, "the estimate and a fifth again");
    }

    #[test]
    fn a_selection_from_another_chain_is_refused_rather_than_ignored() {
        assert_eq!(
            Overrides::price_of(&FeeSelection::NORMAL).expect("normal"),
            Overrides::AUTOMATIC
        );
        assert_eq!(
            Overrides::price_of(&FeeSelection::Level { level: FeeLevel::Fast }).expect("a level"),
            Overrides { level: FeeLevel::Fast, ..Overrides::AUTOMATIC }
        );
        assert!(matches!(
            Overrides::price_of(&FeeSelection::Rate { rate: String::from("5") }),
            Err(EvmError::ForeignFeeSelection)
        ));
        assert!(matches!(
            Overrides::price_of(&FeeSelection::Solana { priority_fee_lamports: String::from("5") }),
            Err(EvmError::ForeignFeeSelection)
        ));
    }

    fn manual(
        gas_limit: Option<&str>,
        max_fee_per_gas: Option<&str>,
        max_priority_fee_per_gas: Option<&str>,
    ) -> FeeSelection {
        FeeSelection::Evm {
            gas_limit: gas_limit.map(str::to_owned),
            max_fee_per_gas: max_fee_per_gas.map(str::to_owned),
            max_priority_fee_per_gas: max_priority_fee_per_gas.map(str::to_owned),
        }
    }

    fn request(fee: FeeSelection, data: Option<&str>) -> TxRequest {
        let builder =
            TxRequestBuilder::new(1, "0x0", AssetId::Native(ChainId::Ethereum), Amount::ZERO)
                .fee(fee)
                .nonce(7);
        match data {
            Some(data) => builder.data(data).build(),
            None => builder.build(),
        }
    }

    #[test]
    fn a_custom_fee_and_the_requests_overrides_are_read_into_values_once() {
        let read = Overrides::of(&request(
            manual(Some("21000"), Some("1"), Some("1")),
            Some("0xdeadbeef"),
        ))
        .expect("a custom fee");
        assert_eq!(
            read,
            Overrides {
                level: FeeLevel::Normal,
                gas_limit: Some(21_000),
                max_fee_per_gas: Some(1),
                max_priority_fee_per_gas: Some(1),
                nonce: Some(7),
                calldata: Some(Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef])),
            }
        );
    }

    #[test]
    fn a_malformed_custom_value_is_refused_as_it_is_read() {
        for (selection, field) in [
            (manual(None, Some("-1"), None), "max fee per gas"),
            (manual(None, None, Some("1.5")), "max priority fee per gas"),
            (manual(Some("21,000"), None, None), "gas limit"),
        ] {
            assert!(
                matches!(
                    Overrides::of(&request(selection, None)),
                    Err(EvmError::NotAnInteger { field: refused }) if refused == field
                ),
                "{field}"
            );
        }
        assert!(matches!(
            Overrides::of(&request(manual(Some("18446744073709551616"), None, None), None)),
            Err(EvmError::IntegerTooWide { field: "gas limit", bits: 64 })
        ));
        assert!(matches!(
            Overrides::of(&request(FeeSelection::NORMAL, Some("0xabc"))),
            Err(EvmError::NotHex { field: "calldata" })
        ));
    }

    #[test]
    fn an_override_replaces_only_the_half_it_names() {
        let default = FeePair::new(30 * GWEI, 2 * GWEI).expect("a pair");
        let cap_only = Overrides { max_fee_per_gas: Some(99 * GWEI), ..Overrides::AUTOMATIC };
        let pair = cap_only.pair(default, None).expect("a pair");
        assert_eq!(pair.max_fee_per_gas(), 99 * GWEI);
        assert_eq!(pair.max_priority_fee_per_gas(), 2 * GWEI);
        assert!(!cap_only.pins_the_fee());

        let both = Overrides {
            max_fee_per_gas: Some(1),
            max_priority_fee_per_gas: Some(1),
            ..Overrides::AUTOMATIC
        };
        assert!(both.pins_the_fee());
        assert_eq!(
            both.pair(FeePair::ZERO, None).expect("a pair").max_fee_per_gas(),
            1,
            "a pinned pair reads nothing from the default"
        );
    }

    #[test]
    fn only_the_automatic_halves_are_raised_to_a_slot_floor() {
        let automatic = FeePair::new(30 * GWEI, 2 * GWEI).expect("a pair");
        let floor = FeePair::new(40 * GWEI, GWEI).expect("a pair");
        let raised = Overrides::AUTOMATIC.pair(automatic, Some(floor)).expect("a pair");
        assert_eq!(raised.max_fee_per_gas(), 40 * GWEI, "the cap is raised to the floor");
        assert_eq!(raised.max_priority_fee_per_gas(), 2 * GWEI, "the tip already clears it");

        let pinned = Overrides {
            max_fee_per_gas: Some(GWEI),
            max_priority_fee_per_gas: Some(1),
            ..Overrides::AUTOMATIC
        };
        let kept = pinned.pair(automatic, Some(floor)).expect("a pair");
        assert_eq!(kept.max_fee_per_gas(), GWEI, "a pinned half is never raised");
        assert!(!kept.clears(floor));
    }

    #[test]
    fn a_raised_pair_clears_the_floor_on_both_halves() {
        let floor = FeePair::new(50 * GWEI, 5 * GWEI).expect("a pair");
        let raised = FeePair::new(60 * GWEI, GWEI).expect("a pair").raised_to(floor);
        assert!(raised.clears(floor));
        assert_eq!(raised.max_fee_per_gas(), 60 * GWEI, "a half above the floor is kept");
        assert_eq!(raised.max_priority_fee_per_gas(), 5 * GWEI);
    }
}
