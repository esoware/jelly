use std::sync::Arc;
use std::time::Duration;

use jelly_core::{Clock, Deadline, FeeLevel, FeeRate, FeeSelection};
use jelly_electrum::{EstimationMode, MempoolInfo};
use tokio::sync::Mutex;

use crate::adapter::client::UtxoClient;
use crate::error::UtxoError;
use crate::fee::rate_from_histogram;
use crate::fee_api::FeeApi;
use crate::params::{Auction, BumpMethod, FeeMarket, UtxoParams};

const TARGET: &str = "jelly::utxo::fee";

const FEE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Shorter, so a send built once the network is back isn't priced without it.
const RETRY_AFTER: Duration = Duration::from_secs(5);

/// A block's time on Bitcoin, which is about as long as a rate stays useful.
const OUTAGE_LIMIT: Duration = Duration::from_secs(600);

/// Electrum's `FEERATE_MAX_DYNAMIC` of 1500 per virtual byte.
pub(super) const MAX_MARKET_RATE: FeeRate = FeeRate::from_sat_per_kwu(375_000);

/// mempool.space recommends the medians of its next three projected blocks.
const FEE_API_BLOCKS: [u16; 3] = [3, 2, 1];

/// Core's `estimatesmartfee` answers a one-block target with its two-block estimate.
const MIN_ESTIMATED_BLOCKS: u16 = 2;

#[derive(Debug, Clone, Copy)]
pub(super) struct FeeContext {
    levels: [FeeRate; 3],
    target_blocks: Option<[u16; 3]>,
    /// Floored only at the relay floor, so a custom rate is judged slow against what
    /// the network takes, not what this wallet pays.
    pub(super) slow_market: FeeRate,
    pub(super) relay_floor: FeeRate,
    /// Includes any higher incremental relay fee the node reported, since a replacement
    /// has to clear what the node charges.
    pub(super) incremental_relay_fee: FeeRate,
    /// False when no fee source answered. The levels are then only the floor.
    pub(super) is_market_read: bool,
}

impl FeeContext {
    fn settle(
        params: &UtxoParams,
        market: [FeeRate; 3],
        target_blocks: Option<[u16; 3]>,
        relay_floor: FeeRate,
        incremental_relay_fee: FeeRate,
    ) -> Self {
        let [slow_market, normal_market, fast_market] = market.map(|rate| rate.max(relay_floor));
        let slow = slow_market.max(params.min_tx_fee);
        let normal = normal_market.max(slow);
        let fast = fast_market.max(normal);
        Self {
            levels: [slow, normal, fast],
            target_blocks,
            slow_market,
            relay_floor,
            incremental_relay_fee,
            is_market_read: true,
        }
    }

    pub(super) const fn level(&self, level: FeeLevel) -> FeeRate {
        level.pick(self.levels)
    }

    pub(super) fn target_blocks(&self, level: FeeLevel) -> Option<u16> {
        self.target_blocks.map(|targets| level.pick(targets))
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
    let limit = params.max_stated_floor;
    // Dogecoin's increment is a tenth of its relay fee, so the relay fee never stands in for it.
    let increment = stated.and_then(|info| info.incremental_relay_fee);
    FeeContext::settle(
        params,
        [params.min_tx_fee; 3],
        None,
        params.relay_floor(stated.and_then(MempoolInfo::relay_floor), limit),
        params.incremental_relay_floor(increment, limit),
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
        fee_api?
            .recommended()
            .await
            .inspect_err(|error| {
                tracing::debug!(target: TARGET, chain, %error, "the fee service didn't answer");
            })
            .ok()
    };
    let (observed, recommended) = tokio::join!(stated_floors(params, client), recommendation);

    // No real floor is above what the market pays.
    let limit = recommended.map_or(params.max_stated_floor, |fees| {
        let highest = fees.minimum.map_or(fees.fastest, |minimum| minimum.max(fees.fastest));
        highest.min(MAX_MARKET_RATE).max(params.min_tx_fee)
    });
    let mut floor = observed.and_then(MempoolInfo::relay_floor);
    // An old server doesn't say what a full mempool charges, so the fee service's node does.
    if observed.is_none_or(|info| info.mempool_min_fee.is_none()) {
        floor = floor.max(recommended.and_then(|fees| fees.minimum));
    }
    let relay_floor = params.relay_floor(floor, limit);
    // Core has always used one default for both, and an old server states only the first.
    let increment = observed.and_then(|info| info.incremental_relay_fee.or(info.min_relay_tx_fee));
    let incremental_relay_fee = params.incremental_relay_floor(increment, limit);
    let settle = |market: [FeeRate; 3], target_blocks| {
        let market = market.map(|rate| rate.min(MAX_MARKET_RATE));
        FeeContext::settle(params, market, target_blocks, relay_floor, incremental_relay_fee)
    };

    if let Some(fees) = recommended {
        return settle([fees.hour, fees.half_hour, fees.fastest], Some(FEE_API_BLOCKS));
    }

    // Only a replaceable send recovers from a low economical estimate. Bitcoin Core's
    // wallet picks the mode the same way.
    let mode = if matches!(params.bump_method, Some(BumpMethod::Replace { .. })) {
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
        let targets = auction.target_blocks.map(|blocks| blocks.max(MIN_ESTIMATED_BLOCKS));
        return settle([slow, normal, fast], Some(targets));
    }

    match client.fee_histogram().await {
        Ok(buckets) if buckets.is_empty() => return settle([relay_floor; 3], None),
        Ok(buckets) => {
            let read = auction
                .target_blocks
                .map(|target_blocks| rate_from_histogram(target_blocks, &buckets));
            if let [Some(slow), Some(normal), Some(fast)] = read {
                return settle([slow, normal, fast], Some(auction.target_blocks));
            }
            tracing::debug!(target: TARGET, chain, "the mempool histogram is out of order");
        }
        Err(error) => {
            tracing::debug!(target: TARGET, chain, %error, "no histogram from the server");
        }
    }

    FeeContext { is_market_read: false, ..settle([relay_floor; 3], None) }
}

#[derive(Debug)]
pub(super) struct FeeCache {
    fee_api: Option<Arc<dyn FeeApi>>,
    held: Mutex<Option<Reading>>,
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    expires: Deadline,
    kept_until: Deadline,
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
            && !reading.expires.is_expired(clock)
        {
            return reading.context;
        }
        let fresh = match params.fee_market {
            FeeMarket::Auction(auction) => {
                bid(params, &auction, client, self.fee_api.as_deref()).await
            }
            FeeMarket::Flat => flat(params, client).await,
        };
        let reading = match *held {
            _ if fresh.is_market_read => Reading {
                expires: clock.deadline_in(FEE_CACHE_TTL),
                kept_until: clock.deadline_in(OUTAGE_LIMIT),
                context: fresh,
            },
            Some(last) if last.context.is_market_read && !last.kept_until.is_expired(clock) => {
                Reading { expires: clock.deadline_in(RETRY_AFTER), ..last }
            }
            _ => {
                let retry = clock.deadline_in(RETRY_AFTER);
                Reading { expires: retry, kept_until: retry, context: fresh }
            }
        };
        *held = Some(reading);
        reading.context
    }
}
