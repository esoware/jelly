use std::sync::Arc;

use jelly_core::{Clock, FeeLevel, FeeRate, FeeSelection};
use jelly_electrum::{EstimationMode, MempoolInfo};
use tokio::join;
use tokio::sync::Mutex;

use crate::adapter::client::UtxoClient;
use crate::error::UtxoError;
use crate::fee::rate_from_histogram;
use crate::fee_api::FeeApi;
use crate::params::{Auction, BumpMethod, FeeMarket, UtxoParams};

const TARGET: &str = "jelly::utxo::fee";

const FEE_CACHE_TTL_MILLIS: u64 = 30_000;

/// Shorter, so a send built once the network is back isn't priced without it.
const RETRY_MILLIS: u64 = 5_000;

/// How long the last good reading stands in when no fee source answers. A block's time on Bitcoin.
const OUTAGE_MILLIS: u64 = 600_000;

/// Times the chain's own minimum. A server or fee service can state any rate, and on Bitcoin this is
/// where Electrum stops, at 1500 sat/vB.
const MAX_RATE_FACTOR: u64 = 1_500;

/// For the least a server says its node takes, when no fee service answers.
const MAX_FLOOR_FACTOR: u64 = 50;

/// mempool.space recommends the medians of its next three projected blocks.
const FEE_API_BLOCKS: [u16; 3] = [3, 2, 1];

#[derive(Debug, Clone, Copy)]
pub(super) struct FeeContext {
    levels: [FeeRate; 3],
    /// How soon each level aims to confirm, where the source of the rates says so.
    target_blocks: Option<[u16; 3]>,
    /// False when no fee source answered. The levels are then only the floor.
    pub(super) is_market_read: bool,
    /// Floored only at the relay floor, so a custom rate is judged slow against what
    /// the network takes, not what this wallet pays.
    pub(super) slow_market: FeeRate,
    pub(super) relay_floor: FeeRate,
    /// Includes any higher incremental relay fee the node reported, since a replacement
    /// has to clear what the node charges.
    pub(super) incremental_relay_fee: FeeRate,
}

impl FeeContext {
    fn settle(
        params: &UtxoParams,
        market: [FeeRate; 3],
        relay_floor: FeeRate,
        incremental_relay_fee: FeeRate,
        dearest: Option<FeeRate>,
    ) -> Self {
        let minimum = params.min_tx_fee;
        let times_minimum = |factor| FeeRate::from_sat_per_kwu(minimum.sat_per_kwu() * factor);
        let most = times_minimum(MAX_RATE_FACTOR);
        let most_stated =
            dearest.unwrap_or_else(|| times_minimum(MAX_FLOOR_FACTOR)).max(minimum).min(most);
        let [relay_floor, incremental_relay_fee] =
            [relay_floor, incremental_relay_fee].map(|rate| rate.min(most_stated));
        let [slow_market, normal_market, fast_market] =
            market.map(|rate| rate.max(relay_floor).min(most));
        let slow = slow_market.max(minimum);
        let normal = normal_market.max(slow);
        let fast = fast_market.max(normal);
        Self {
            levels: [slow, normal, fast],
            target_blocks: None,
            is_market_read: true,
            slow_market,
            relay_floor,
            incremental_relay_fee,
        }
    }

    const fn aiming_at(mut self, target_blocks: [u16; 3]) -> Self {
        self.target_blocks = Some(target_blocks);
        self
    }

    pub(super) fn target_blocks(&self, level: FeeLevel) -> Option<u16> {
        self.target_blocks.map(|targets| level.pick(targets))
    }

    pub(super) const fn level(&self, level: FeeLevel) -> FeeRate {
        level.pick(self.levels)
    }

    pub(super) fn rate_of(
        &self,
        params: &UtxoParams,
        selection: &FeeSelection,
    ) -> Result<FeeRate, UtxoError> {
        match *selection {
            FeeSelection::Level { level } => Ok(self.level(level)),
            FeeSelection::Rate { ref rate } => FeeRate::parse_sat_per_vb(rate)
                .map_err(|source| UtxoError::FeeRate { unit: params.fee_rate_unit, source }),
            FeeSelection::Evm { .. } | FeeSelection::Solana { .. } | FeeSelection::Total { .. } => {
                Err(UtxoError::ForeignFeeSelection { chain: params.chain })
            }
        }
    }

    pub(super) fn bump_rate_of(
        &self,
        params: &UtxoParams,
        selection: &FeeSelection,
        floor: FeeRate,
    ) -> Result<FeeRate, UtxoError> {
        match *selection {
            FeeSelection::Level { level } => Ok(self.level(level).max(floor)),
            FeeSelection::Rate { .. }
            | FeeSelection::Evm { .. }
            | FeeSelection::Solana { .. }
            | FeeSelection::Total { .. } => self.rate_of(params, selection),
        }
    }
}

async fn stated_floors(params: &UtxoParams, client: &UtxoClient) -> Option<MempoolInfo> {
    let chain = params.chain.as_str();
    client
        .mempool_info()
        .await
        .inspect_err(|error| {
            tracing::debug!(target: TARGET, chain, %error, "no relay floor from the server");
        })
        .ok()
}

/// The table's rate is the market too, so a custom rate is judged slow against what
/// the reference wallet pays.
async fn flat(params: &UtxoParams, client: &UtxoClient) -> FeeContext {
    let stated = stated_floors(params, client).await;
    FeeContext::settle(
        params,
        [params.min_tx_fee; 3],
        params.relay_floor(stated.and_then(MempoolInfo::relay_floor)),
        // Dogecoin's is a tenth of its relay fee, so the relay fee never stands in for it.
        params.incremental_relay_floor(stated.and_then(|info| info.incremental_relay_fee)),
        None,
    )
}

async fn bid(
    params: &UtxoParams,
    auction: &Auction,
    client: &UtxoClient,
    fee_api: Option<&dyn FeeApi>,
) -> FeeContext {
    let chain = params.chain.as_str();
    let recommendation = async {
        let answer = fee_api?.recommended().await;
        answer
            .inspect_err(|error| {
                tracing::debug!(target: TARGET, chain, %error, "the fee service didn't answer");
            })
            .ok()
    };
    let (observed, recommended) = join!(stated_floors(params, client), recommendation);

    let mut floor = observed.and_then(MempoolInfo::relay_floor);
    // An old server doesn't say what a full mempool charges, so the fee service's node does.
    if observed.is_none_or(|info| info.mempool_min_fee.is_none()) {
        floor = floor.max(recommended.and_then(|fees| fees.minimum));
    }
    let relay_floor = params.relay_floor(floor);
    // Core has always used one default for both, and an old server states only the first.
    let increment = observed.and_then(|info| info.incremental_relay_fee.or(info.min_relay_tx_fee));
    let incremental_relay_fee = params.incremental_relay_floor(increment);
    let dearest = recommended.and_then(|fees| fees.minimum.max(Some(fees.fastest)));
    let settle = |market: [FeeRate; 3]| {
        FeeContext::settle(params, market, relay_floor, incremental_relay_fee, dearest)
    };

    if let Some(fees) = recommended {
        return settle([fees.hour, fees.half_hour, fees.fastest]).aiming_at(FEE_API_BLOCKS);
    }

    // Only a replaceable send recovers from a low economical estimate. Bitcoin Core's
    // wallet picks the mode the same way.
    let mode = if params.bump_method == Some(BumpMethod::Replace) {
        EstimationMode::Economical
    } else {
        EstimationMode::Conservative
    };
    let mut estimates = [None; 3];
    for (slot, target_blocks) in estimates.iter_mut().zip(auction.target_blocks) {
        match client.estimate_fee(target_blocks, mode).await {
            Ok(Some(rate)) => *slot = Some(rate),
            Ok(None) => {
                tracing::debug!(target: TARGET, chain, target_blocks, "the server has no estimate");
                break;
            }
            Err(error) => {
                tracing::debug!(target: TARGET, chain, %error, "no estimate from the server");
                break;
            }
        }
    }
    if let [Some(slow), Some(normal), Some(fast)] = estimates {
        return settle([slow, normal, fast]).aiming_at(auction.target_blocks);
    }

    match client.fee_histogram().await {
        Ok(buckets) => {
            let read = auction
                .target_blocks
                .map(|target_blocks| rate_from_histogram(target_blocks, &buckets));
            if let [Some(slow), Some(normal), Some(fast)] = read {
                return settle([slow, normal, fast]).aiming_at(auction.target_blocks);
            }
            return settle([relay_floor; 3]);
        }
        Err(error) => {
            tracing::debug!(target: TARGET, chain, %error, "no histogram from the server");
        }
    }

    FeeContext { is_market_read: false, ..settle([relay_floor; 3]) }
}

#[derive(Debug)]
pub(super) struct FeeCache {
    fee_api: Option<Arc<dyn FeeApi>>,
    held: Mutex<Option<Reading>>,
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    expires_millis: u64,
    kept_until_millis: u64,
    context: FeeContext,
}

impl FeeCache {
    pub(super) fn new(fee_api: Option<Arc<dyn FeeApi>>) -> Self {
        Self { fee_api, held: Mutex::new(None) }
    }

    /// Holds the lock across the fetch so a burst of quotes makes one round trip.
    pub(super) async fn get(
        &self,
        params: &UtxoParams,
        client: &UtxoClient,
        clock: &dyn Clock,
    ) -> FeeContext {
        let mut held = self.held.lock().await;
        if let Some(reading) = *held
            && clock.elapsed_millis() < reading.expires_millis
        {
            return reading.context;
        }
        let fresh = match params.fee_market {
            FeeMarket::Auction(auction) => {
                bid(params, &auction, client, self.fee_api.as_deref()).await
            }
            FeeMarket::Flat => flat(params, client).await,
        };
        let now_millis = clock.elapsed_millis();
        let lasts_millis = if fresh.is_market_read { FEE_CACHE_TTL_MILLIS } else { RETRY_MILLIS };
        let expires_millis = now_millis + lasts_millis;
        let kept_until_millis = now_millis + OUTAGE_MILLIS;
        let reading = match *held {
            Some(last) if !fresh.is_market_read && now_millis < last.kept_until_millis => {
                Reading { expires_millis, ..last }
            }
            _ => Reading { expires_millis, kept_until_millis, context: fresh },
        };
        *held = Some(reading);
        reading.context
    }
}
