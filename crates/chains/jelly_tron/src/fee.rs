use crate::error::TronError;
use crate::params::ChainParams;
use crate::raw;
use crate::shape::Resources;

/// The dynamic-energy surcharge can rise before execution.
const ENERGY_MARGIN_PERCENT: u64 = 20;

/// The limit only caps the burn, so a generous floor costs nothing on a call that succeeds.
const MIN_FEE_LIMIT_SUN: u64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BandwidthSource {
    Staked,
    Free,
    Burned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BandwidthCost {
    pub(crate) points: u64,
    pub(crate) source: BandwidthSource,
    pub(crate) burn_sun: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Charge {
    pub(crate) is_activation: bool,
    pub(crate) energy: Option<(EnergyReading, OriginShare)>,
    pub(crate) params: ChainParams,
    pub(crate) resources: Resources,
}

impl Charge {
    pub(crate) fn of(&self, raw_data: &[u8]) -> Result<TxCost, TronError> {
        let points = raw::bandwidth_points(raw_data)?;
        let bandwidth = if self.is_activation {
            activation_cost(points, &self.resources, &self.params)?
        } else {
            bandwidth_cost(points, &self.resources, &self.params)?
        };
        let energy = self
            .energy
            .map(|(reading, origin)| energy_cost(reading, origin, &self.resources, &self.params))
            .transpose()?;
        TxCost::new(bandwidth, energy, self.is_activation, &self.params)
    }
}

/// Bandwidth must fit entirely in one pool, or the whole cost burns TRX.
fn bandwidth_cost(
    points: u64,
    resources: &Resources,
    params: &ChainParams,
) -> Result<BandwidthCost, TronError> {
    let staked = resources.staked_bandwidth();
    let free = resources.free_bandwidth();
    let source = if staked >= points {
        BandwidthSource::Staked
    } else if free >= points {
        BandwidthSource::Free
    } else {
        BandwidthSource::Burned
    };
    let burn_sun = match source {
        BandwidthSource::Burned => points
            .checked_mul(params.bandwidth_price_sun)
            .ok_or(TronError::Overflow { what: "a bandwidth fee" })?,
        BandwidthSource::Staked | BandwidthSource::Free => 0,
    };
    Ok(BandwidthCost { points, source, burn_sun })
}

/// Free bandwidth can't pay for an activation.
///
/// [`TxCost::new`] adds `getCreateNewAccountFeeInSystemContract`, which is charged either way.
fn activation_cost(
    points: u64,
    resources: &Resources,
    params: &ChainParams,
) -> Result<BandwidthCost, TronError> {
    let rate = params.create_account_bandwidth_rate.max(1);
    let needed =
        points.checked_mul(rate).ok_or(TronError::Overflow { what: "a bandwidth cost" })?;
    let staked = resources.staked_bandwidth();
    let source = if staked >= needed { BandwidthSource::Staked } else { BandwidthSource::Burned };
    let burn_sun = match source {
        BandwidthSource::Burned => params.create_account_fee_sun,
        BandwidthSource::Staked | BandwidthSource::Free => 0,
    };
    Ok(BandwidthCost { points: needed, source, burn_sun })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EnergyReading {
    pub(crate) needed: u64,
    /// Already counted in `needed`.
    pub(crate) penalty: u64,
}

/// Split as java-tron's `ReceiptCapsule.payEnergyBill` splits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OriginShare {
    pub(crate) percent: u64,
    pub(crate) limit: u64,
    pub(crate) available: u64,
}

impl OriginShare {
    pub(crate) const NONE: Self = Self { percent: 0, limit: 0, available: 0 };

    fn of(self, needed: u64) -> u64 {
        let share = u128::from(needed) * u128::from(self.percent.min(100)) / 100;
        u64::try_from(share)
            .expect("at most 100 percent of a u64")
            .min(self.limit)
            .min(self.available)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EnergyCost {
    pub(crate) needed: u64,
    pub(crate) penalty: u64,
    pub(crate) from_origin: u64,
    pub(crate) available: u64,
    pub(crate) shortfall: u64,
    pub(crate) burn_sun: u64,
}

/// Unlike bandwidth, energy covers what it can of the caller's part and TRX pays the rest.
fn energy_cost(
    reading: EnergyReading,
    origin: OriginShare,
    resources: &Resources,
    params: &ChainParams,
) -> Result<EnergyCost, TronError> {
    let from_origin = origin.of(reading.needed);
    let available = resources.energy();
    let shortfall = (reading.needed - from_origin).saturating_sub(available);
    Ok(EnergyCost {
        needed: reading.needed,
        penalty: reading.penalty,
        from_origin,
        available,
        shortfall,
        burn_sun: shortfall
            .checked_mul(params.energy_price_sun)
            .ok_or(TronError::Overflow { what: "an energy fee" })?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TxCost {
    pub(crate) bandwidth: BandwidthCost,
    pub(crate) energy: Option<EnergyCost>,
    pub(crate) is_activation: bool,
    pub(crate) activation_fee_sun: u64,
    pub(crate) burn_sun: u64,
}

impl TxCost {
    fn new(
        bandwidth: BandwidthCost,
        energy: Option<EnergyCost>,
        is_activation: bool,
        params: &ChainParams,
    ) -> Result<Self, TronError> {
        let activation_fee_sun =
            if is_activation { params.create_account_contract_fee_sun } else { 0 };
        let burn_sun = bandwidth
            .burn_sun
            .checked_add(activation_fee_sun)
            .and_then(|sun| sun.checked_add(energy.map_or(0, |cost| cost.burn_sun)))
            .ok_or(TronError::Overflow { what: "a total fee" })?;
        Ok(Self { bandwidth, energy, is_activation, activation_fee_sun, burn_sun })
    }

    /// The balance must hold this so only the fee limit can stop the call.
    ///
    /// Leaves out the deployer's share, since other callers may drain its energy first.
    pub(crate) fn padded_burn_sun(&self, params: &ChainParams) -> Result<u64, TronError> {
        let energy_sun = match self.energy {
            None => 0,
            Some(energy) => {
                let padded = u64::try_from(with_margin(u128::from(energy.needed))?)
                    .map_err(|_| TronError::Overflow { what: "a padded energy requirement" })?;
                padded
                    .saturating_sub(energy.available)
                    .checked_mul(params.energy_price_sun)
                    .ok_or(TronError::Overflow { what: "a padded energy fee" })?
            }
        };
        self.bandwidth
            .burn_sun
            .checked_add(self.activation_fee_sun)
            .and_then(|sun| sun.checked_add(energy_sun))
            .ok_or(TronError::Overflow { what: "a padded total fee" })
    }
}

/// Covers the full requirement, not just the shortfall.
///
/// A call can't use more energy than `fee_limit` divided by the price, even when staked energy
/// pays. The floor keeps a surcharge jump at a maintenance period from running the call out of
/// energy.
pub(crate) fn suggested_fee_limit(
    energy_needed: u64,
    params: &ChainParams,
) -> Result<u64, TronError> {
    let scaled = with_margin(u128::from(energy_needed) * u128::from(params.energy_price_sun))?;
    let floored = scaled.max(u128::from(MIN_FEE_LIMIT_SUN));
    let capped = floored.min(u128::from(params.max_fee_limit_sun));
    Ok(u64::try_from(capped).expect("capped at a u64"))
}

fn with_margin(value: u128) -> Result<u128, TronError> {
    value
        .checked_mul(u128::from(100 + ENERGY_MARGIN_PERCENT))
        .map(|scaled| scaled.div_ceil(100))
        .ok_or(TronError::Overflow { what: "an energy margin" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{priced_params, resources};

    #[test]
    fn bandwidth_is_all_or_nothing_per_pool() {
        let params = priced_params();
        let cost = bandwidth_cost(265, &resources(0, 300, 0), &params).expect("a cost");
        assert_eq!(cost.source, BandwidthSource::Staked);
        assert_eq!(cost.burn_sun, 0);

        let cost = bandwidth_cost(265, &resources(0, 200, 0), &params).expect("a cost");
        assert_eq!(cost.source, BandwidthSource::Free);
        assert_eq!(cost.burn_sun, 0);

        // Each pool holds 200 of the 265 points.
        let cost = bandwidth_cost(265, &resources(400, 200, 0), &params).expect("a cost");
        assert_eq!(cost.source, BandwidthSource::Burned);
        assert_eq!(cost.burn_sun, 265_000);
    }

    #[test]
    fn activation_charges_the_creation_fee_and_never_the_free_allowance() {
        let params = priced_params();
        let cost = activation_cost(266, &resources(0, 300, 0), &params).expect("a cost");
        assert_eq!(cost.source, BandwidthSource::Staked);
        assert_eq!(cost.burn_sun, 0, "staked bandwidth covers the bandwidth");
        let total = TxCost::new(cost, None, true, &params).expect("a total");
        assert_eq!(total.activation_fee_sun, 1_000_000);
        assert_eq!(total.burn_sun, 1_000_000);

        let cost = activation_cost(266, &resources(0, 0, 0), &params).expect("a cost");
        assert_eq!(cost.source, BandwidthSource::Burned);
        assert_eq!(cost.burn_sun, 100_000);
        assert_eq!(cost.points, 266, "the rate is one on mainnet today");
        let total = TxCost::new(cost, None, true, &params).expect("a total");
        assert_eq!(total.burn_sun, 1_100_000);

        let dear = ChainParams { create_account_bandwidth_rate: 10, ..params };
        let cost = activation_cost(266, &resources(0, 300, 0), &dear).expect("a cost");
        assert_eq!(cost.points, 2_660);
        assert_eq!(cost.source, BandwidthSource::Burned);
    }

    #[test]
    fn energy_is_charged_proportionally_unlike_bandwidth() {
        let params = priced_params();
        let reading = EnergyReading { needed: 130_285, penalty: 100_635 };
        let cost =
            energy_cost(reading, OriginShare::NONE, &resources(0, 0, 19), &params).expect("a cost");
        assert_eq!(cost.available, 19);
        assert_eq!(cost.shortfall, 130_266);
        assert_eq!(cost.burn_sun, 13_026_600);

        let covered = energy_cost(reading, OriginShare::NONE, &resources(0, 0, 130_285), &params)
            .expect("a cost");
        assert_eq!(covered.shortfall, 0);
        assert_eq!(covered.burn_sun, 0);
    }

    #[test]
    fn the_deployer_pays_its_share_of_a_call_before_the_caller_burns_for_the_rest() {
        let params = priced_params();
        let reading = EnergyReading { needed: 29_650, penalty: 0 };
        let nile = OriginShare { percent: 100, limit: 1_000_000_000, available: 18_257 };
        let cost = energy_cost(reading, nile, &resources(0, 0, 0), &params).expect("a cost");
        assert_eq!(cost.from_origin, 18_257);
        assert_eq!(cost.shortfall, 11_393);
        assert_eq!(cost.burn_sun, 1_139_300, "what the chain charged");

        let usdt = OriginShare { percent: 70, limit: 10_000_000, available: 0 };
        let cost = energy_cost(reading, usdt, &resources(0, 0, 0), &params).expect("a cost");
        assert_eq!((cost.from_origin, cost.burn_sun), (0, 2_965_000));

        let capped = OriginShare { percent: 70, limit: 1_000, available: 1_000_000 };
        let cost = energy_cost(reading, capped, &resources(0, 0, 650), &params).expect("a cost");
        assert_eq!(cost.from_origin, 1_000, "the deployer's limit per call");
        assert_eq!(cost.shortfall, 28_000, "the caller's energy covers its part first");

        let shared = OriginShare { percent: 70, limit: 10_000_000, available: 1_000_000 };
        let cost = energy_cost(reading, shared, &resources(0, 0, 0), &params).expect("a cost");
        assert_eq!(cost.from_origin, 20_755, "seventy percent, rounded down");
        let bandwidth = bandwidth_cost(345, &resources(0, 600, 0), &params).expect("a cost");
        let total = TxCost::new(bandwidth, Some(cost), false, &params).expect("a total");
        assert_eq!(total.burn_sun, 889_500);
        assert_eq!(
            total.padded_burn_sun(&params).expect("a padded burn"),
            35_580 * 100,
            "the padded burn can't count on the deployer's energy"
        );
    }

    #[test]
    fn a_total_is_the_two_burns_added() {
        let params = priced_params();
        let bandwidth = bandwidth_cost(265, &resources(600, 0, 0), &params).expect("a cost");
        let energy = energy_cost(
            EnergyReading { needed: 100, penalty: 0 },
            OriginShare::NONE,
            &resources(0, 0, 0),
            &params,
        )
        .expect("a cost");
        let total = TxCost::new(bandwidth, Some(energy), false, &params).expect("a total");
        assert_eq!(total.burn_sun, 275_000);
        assert!(!total.is_activation);
        assert_eq!(total.activation_fee_sun, 0);
    }

    #[test]
    fn the_suggested_fee_limit_buys_the_whole_requirement_and_is_floored_and_capped() {
        let params = priced_params();
        assert_eq!(suggested_fee_limit(1_302_850, &params).expect("a limit"), 156_342_000);
        assert_eq!(
            suggested_fee_limit(130_285, &params).expect("a limit"),
            MIN_FEE_LIMIT_SUN,
            "an ordinary transfer gets the floor rather than its tight measurement"
        );
        assert_eq!(suggested_fee_limit(0, &params).expect("a limit"), MIN_FEE_LIMIT_SUN);
        assert_eq!(
            suggested_fee_limit(u64::MAX, &params).expect("a limit"),
            params.max_fee_limit_sun,
            "the protocol ceiling wins"
        );
    }

    #[test]
    fn the_padded_burn_pays_for_the_margin_the_fee_limit_allows_beyond_the_staked_energy() {
        let params = priced_params();
        let bandwidth = bandwidth_cost(345, &resources(600, 0, 0), &params).expect("a cost");
        let reading = EnergyReading { needed: 130_285, penalty: 100_635 };
        let energy =
            energy_cost(reading, OriginShare::NONE, &resources(0, 0, 19), &params).expect("a cost");
        let total = TxCost::new(bandwidth, Some(energy), false, &params).expect("a total");
        assert_eq!(total.burn_sun, 345_000 + 13_026_600, "the point burn");
        assert_eq!(
            total.padded_burn_sun(&params).expect("a padded burn"),
            345_000 + (156_342 - 19) * 100,
            "a fifth more energy than measured, less what the account holds"
        );

        let staked = energy_cost(reading, OriginShare::NONE, &resources(0, 0, 200_000), &params)
            .expect("a cost");
        let covered = TxCost::new(bandwidth, Some(staked), false, &params).expect("a total");
        assert_eq!(covered.padded_burn_sun(&params).expect("a padded burn"), 345_000);

        let plain = TxCost::new(bandwidth, None, false, &params).expect("a total");
        assert_eq!(plain.padded_burn_sun(&params).expect("a padded burn"), plain.burn_sun);
    }
}
