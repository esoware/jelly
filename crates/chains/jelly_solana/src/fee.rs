//! The priority fee is the price times the requested compute-unit limit, not the units
//! consumed, so the limit is measured rather than guessed generously.

use jelly_core::FeeLevel;
use parking_lot::Mutex;

use crate::error::SolanaError;
use crate::route::{Shape, TransferKind};
use crate::rpc::PrioritizationFee;

/// Fixed by the fee rate governor. `getFeeForMessage` would cost a round trip and answers
/// `null` once the blockhash ages out.
pub(crate) const LAMPORTS_PER_SIGNATURE: u64 = 5_000;

const MAX_COMPUTE_UNIT_LIMIT: u32 = 1_400_000;
const COMPUTE_UNIT_MARGIN_PERMILLE: u64 = 200;
const MICRO_LAMPORTS_PER_LAMPORT: u128 = 1_000_000;

/// Rounds up, as the runtime does.
pub(crate) fn priority_fee(micro_lamports_per_unit: u64, compute_unit_limit: u32) -> Option<u64> {
    let total = u128::from(micro_lamports_per_unit) * u128::from(compute_unit_limit);
    u64::try_from(total.div_ceil(MICRO_LAMPORTS_PER_LAMPORT)).ok()
}

fn total_fee(micro_lamports_per_unit: u64, compute_unit_limit: u32) -> Option<u64> {
    LAMPORTS_PER_SIGNATURE.checked_add(priority_fee(micro_lamports_per_unit, compute_unit_limit)?)
}

fn price_within(ceiling_lamports: u64, compute_unit_limit: u32) -> Option<u64> {
    let room =
        u128::from(ceiling_lamports) * MICRO_LAMPORTS_PER_LAMPORT / u128::from(compute_unit_limit);
    u64::try_from(room).ok()
}

fn percentile(sorted_ascending: &[u64], percent: u8) -> u64 {
    if sorted_ascending.is_empty() {
        return 0;
    }
    let rank = (sorted_ascending.len() * usize::from(percent.min(100))).div_ceil(100).max(1);
    sorted_ascending[rank - 1]
}

/// Normal matches Trezor Suite.
const fn level_percentile(level: FeeLevel) -> u8 {
    match level {
        FeeLevel::Slow => 50,
        FeeLevel::Normal => 75,
        FeeLevel::Fast => 90,
    }
}

/// Each sample is its slot's cheapest landed price, so samples read low. Trezor Suite uses
/// the same floor.
const MIN_LEVEL_MICRO_LAMPORTS_PER_UNIT: u64 = 300_000;

/// Phantom's limit on a manual priority fee.
pub(crate) const MAX_CHOSEN_PRIORITY_FEE_LAMPORTS: u64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pricing {
    pub(crate) micro_lamports_per_unit: u64,
    pub(crate) is_capped: bool,
}

impl Pricing {
    /// Charges exactly `lamports` whenever the limit is at most a million units, since the
    /// runtime rounds the fee up.
    pub(crate) fn chosen(lamports: u64, compute_unit_limit: u32) -> Self {
        Self {
            micro_lamports_per_unit: price_within(lamports, compute_unit_limit)
                .expect("a chosen fee of at most one SOL prices within a u64"),
            is_capped: false,
        }
    }

    /// The same fee over another limit.
    #[must_use]
    pub(crate) fn spread(self, priority_fee_lamports: u64, compute_unit_limit: u32) -> Self {
        let micro_lamports_per_unit = price_within(priority_fee_lamports, compute_unit_limit)
            .unwrap_or(self.micro_lamports_per_unit);
        Self { micro_lamports_per_unit, ..self }
    }

    /// The ceiling exists because the samples are the one fee input a remote host chooses.
    pub(crate) fn sampled(
        samples: &[PrioritizationFee],
        level: FeeLevel,
        compute_unit_limit: u32,
        ceiling_lamports: u64,
    ) -> Self {
        let mut values: Vec<u64> = samples.iter().map(|entry| entry.prioritization_fee).collect();
        values.sort_unstable();
        let wanted =
            percentile(&values, level_percentile(level)).max(MIN_LEVEL_MICRO_LAMPORTS_PER_UNIT);
        let highest = price_within(ceiling_lamports, compute_unit_limit).unwrap_or(wanted);
        Self { micro_lamports_per_unit: wanted.min(highest), is_capped: wanted > highest }
    }

    pub(crate) fn fee(self, units: ComputeUnits) -> Result<u64, SolanaError> {
        total_fee(self.micro_lamports_per_unit, units.limit())
            .ok_or(SolanaError::Overflow { what: "the fee" })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitSource {
    Simulated,
    Cached,
    Compiled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ComputeUnits {
    limit: u32,
    source: UnitSource,
}

impl ComputeUnits {
    pub(crate) const fn new(limit: u32, source: UnitSource) -> Self {
        assert!(limit > 0, "no transaction runs under a compute unit limit of zero");
        Self { limit, source }
    }

    /// `consumed` must be above zero. The margin covers state that changes before inclusion,
    /// since running out of compute units still charges the fee.
    pub(crate) fn measured(consumed: u64) -> Result<Self, SolanaError> {
        let widened = consumed
            .checked_mul(1_000 + COMPUTE_UNIT_MARGIN_PERMILLE)
            .ok_or(SolanaError::Overflow { what: "a compute unit measurement" })?
            .div_ceil(1_000);
        let limit = u32::try_from(widened.min(u64::from(MAX_COMPUTE_UNIT_LIMIT)))
            .expect("the cap is a u32");
        Ok(Self::new(limit, UnitSource::Simulated))
    }

    /// Each is a ceiling over what the shape consumes on mainnet.
    pub(crate) const fn compiled(shape: Shape) -> Self {
        let limit = match (shape.kind, shape.is_account_creation) {
            (TransferKind::Native, _) => 1_000,
            (TransferKind::Token, false) => 20_000,
            (TransferKind::Token, true) => 45_000,
            (TransferKind::Token2022 { .. }, false) => 30_000,
            (TransferKind::Token2022 { .. }, true) => 80_000,
        };
        Self { limit, source: UnitSource::Compiled }
    }

    #[must_use]
    const fn cached(self) -> Self {
        Self { source: UnitSource::Cached, ..self }
    }

    #[must_use]
    pub(crate) const fn one_more(self) -> Self {
        Self { limit: self.limit + 1, ..self }
    }

    pub(crate) const fn limit(self) -> u32 {
        self.limit
    }

    pub(crate) const fn source(self) -> UnitSource {
        self.source
    }

    pub(crate) const fn is_fallback(self) -> bool {
        matches!(self.source, UnitSource::Compiled)
    }
}

/// Consumption depends on which instructions run, not on the amount or counterparty, so
/// one measurement serves the shape.
///
/// Opening a token account is the exception, since the runtime charges 1,500 units for each bump
/// seed it tries, so that is measured for every recipient.
#[derive(Debug, Default)]
pub(crate) struct UnitCache {
    entries: Mutex<Vec<(Shape, ComputeUnits)>>,
}

impl UnitCache {
    pub(crate) fn get(&self, shape: Shape) -> Option<ComputeUnits> {
        self.entries.lock().iter().find(|(seen, _)| *seen == shape).map(|(_, units)| units.cached())
    }

    pub(crate) fn put(&self, shape: Shape, units: ComputeUnits) {
        if shape.is_account_creation {
            return;
        }
        let mut entries = self.entries.lock();
        if entries.iter().any(|(seen, _)| *seen == shape) {
            return;
        }
        entries.push((shape, units));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(values: &[u64]) -> Vec<PrioritizationFee> {
        values.iter().map(|value| PrioritizationFee { prioritization_fee: *value }).collect()
    }

    #[test]
    fn nearest_rank_percentiles_are_exact_in_integers() {
        let values = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        assert_eq!(percentile(&values, 0), 1);
        assert_eq!(percentile(&values, 10), 1);
        assert_eq!(percentile(&values, 50), 5);
        assert_eq!(percentile(&values, 75), 8);
        assert_eq!(percentile(&values, 95), 10);
        assert_eq!(percentile(&values, 100), 10);
        assert_eq!(percentile(&values, u8::MAX), 10);
        assert_eq!(percentile(&[], 50), 0);
        assert_eq!(percentile(&[42], 50), 42);
    }

    #[test]
    fn each_level_prices_at_its_percentile_above_the_floor() {
        let busy = samples(&[
            0, 0, 0, 0, 0, 350_000, 5_000_000, 400_000, 1_000_000, 900_000, 600_000, 700_000,
        ]);
        let price = |level| Pricing::sampled(&busy, level, 1_000, u64::MAX).micro_lamports_per_unit;
        assert_eq!(price(FeeLevel::Slow), 350_000, "the median");
        assert_eq!(price(FeeLevel::Normal), 700_000, "the seventy-fifth percentile");
        assert_eq!(price(FeeLevel::Fast), 1_000_000, "the ninetieth percentile");

        for level in FeeLevel::ALL {
            let quiet = Pricing::sampled(&samples(&[0; 20]), level, 1_000, u64::MAX);
            assert_eq!(quiet.micro_lamports_per_unit, MIN_LEVEL_MICRO_LAMPORTS_PER_UNIT, "{level}");
            assert!(!quiet.is_capped);
            assert_eq!(
                Pricing::sampled(&[], level, 1_000, u64::MAX).micro_lamports_per_unit,
                MIN_LEVEL_MICRO_LAMPORTS_PER_UNIT,
                "an empty sample is not an error"
            );
        }
    }

    #[test]
    fn a_price_above_the_ceiling_is_lowered_and_says_so() {
        let one = samples(&[1_000_000]);
        let capped = Pricing::sampled(&one, FeeLevel::Normal, 1_000, 50);
        assert_eq!(capped.micro_lamports_per_unit, 50_000);
        assert!(capped.is_capped);
        assert!(!Pricing::sampled(&one, FeeLevel::Normal, 1_000, 1_000).is_capped);
    }

    #[test]
    fn a_chosen_fee_is_spread_over_the_limit_and_charges_exactly_what_was_chosen() {
        for (lamports, limit) in [(45, 45_000), (162, 540), (1, 540), (999_999, 1_000_000)] {
            let pricing = Pricing::chosen(lamports, limit);
            assert!(!pricing.is_capped);
            assert_eq!(
                priority_fee(pricing.micro_lamports_per_unit, limit),
                Some(lamports),
                "{lamports}"
            );
        }
        assert_eq!(Pricing::chosen(45, 45_000).micro_lamports_per_unit, 1_000);
        assert_eq!(Pricing::chosen(0, 540).micro_lamports_per_unit, 0);
    }

    #[test]
    fn the_priority_fee_rounds_up_exactly_as_the_runtime_does() {
        assert_eq!(priority_fee(1, 500), Some(1));
        assert_eq!(priority_fee(0, 200_000), Some(0));
        assert_eq!(priority_fee(0, MAX_COMPUTE_UNIT_LIMIT), Some(0));
        assert_eq!(priority_fee(1_000_000, 1), Some(1));
        assert_eq!(priority_fee(10_000, 200_000), Some(2_000));
        assert_eq!(total_fee(10_000, 200_000), Some(7_000));
        assert_eq!(priority_fee(u64::MAX, u32::MAX), None, "overflow is not a wrap");
        assert_eq!(total_fee(u64::MAX, 1_000_000), None, "nor is the base fee on top");
    }

    #[test]
    fn a_measurement_gains_the_margin_and_stops_at_the_per_transaction_cap() {
        let units = ComputeUnits::measured(1_000).expect("a measurement");
        assert_eq!(units.limit(), 1_200);
        assert_eq!(
            ComputeUnits::measured(451).expect("a measurement").limit(),
            542,
            "the margin rounds up"
        );
        assert_eq!(units.source(), UnitSource::Simulated);
        assert!(!units.is_fallback());

        let capped = ComputeUnits::measured(u64::from(u32::MAX)).expect("a capped measurement");
        assert_eq!(capped.limit(), MAX_COMPUTE_UNIT_LIMIT);
    }

    #[test]
    #[should_panic(expected = "a compute unit limit of zero")]
    fn zero_compute_units_are_never_a_usable_limit() {
        ComputeUnits::new(0, UnitSource::Simulated);
    }

    #[test]
    fn a_cached_measurement_keeps_its_limit_and_says_where_it_came_from() {
        let measured = ComputeUnits::new(1_150, UnitSource::Simulated);
        let cached = measured.cached();
        assert_eq!(cached.limit(), measured.limit());
        assert_eq!(cached.source(), UnitSource::Cached);
        assert!(!cached.is_fallback(), "a cached measurement is still a measurement");
    }

    #[test]
    fn the_cache_answers_the_second_time_and_keeps_the_first_measurement_per_shape() {
        let cache = UnitCache::default();
        let native = Shape { kind: TransferKind::Native, is_account_creation: false };
        let token = Shape { kind: TransferKind::Token, is_account_creation: false };
        assert_eq!(cache.get(native), None);

        cache.put(native, ComputeUnits::new(500, UnitSource::Simulated));
        cache.put(native, ComputeUnits::new(900, UnitSource::Simulated));
        let cached = cache.get(native).expect("a measurement");
        assert_eq!(cached.limit(), 500, "the first measurement stands");
        assert_eq!(cached.source(), UnitSource::Cached);
        assert_eq!(cache.get(token), None);
    }

    #[test]
    fn only_the_compiled_ceiling_is_a_fallback() {
        let native = Shape { kind: TransferKind::Native, is_account_creation: false };
        assert!(ComputeUnits::compiled(native).is_fallback());
        let limit = |source| ComputeUnits::new(1_000, source);
        assert!(limit(UnitSource::Compiled).is_fallback());
        assert!(!limit(UnitSource::Simulated).is_fallback());
        assert!(!limit(UnitSource::Cached).is_fallback());
    }
}
