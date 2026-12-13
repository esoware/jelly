use std::sync::Arc;

use jelly_core::{Clock, FeeLevel, FeeRate, FeeSelection};
use jelly_electrum::EstimationMode;
use tokio::sync::Mutex;

use crate::adapter::client::UtxoClient;
use crate::error::UtxoError;
use crate::fee::rate_from_histogram;
use crate::fee_api::FeeApi;
use crate::params::{Auction, BumpMethod, FeeMarket, UtxoParams};

const TARGET: &str = "jelly::utxo::fee";

const FEE_CACHE_TTL_MILLIS: u64 = 30_000;

#[derive(Debug, Clone, Copy)]
pub(super) struct FeeContext {
    levels: [FeeRate; 3],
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
    ) -> Self {
        let [slow_market, normal_market, fast_market] = market.map(|rate| rate.max(relay_floor));
        let slow = slow_market.max(params.min_tx_fee);
        let normal = normal_market.max(slow);
        let fast = fast_market.max(normal);
        Self { levels: [slow, normal, fast], slow_market, relay_floor, incremental_relay_fee }
    }

    pub(super) const fn level(&self, level: FeeLevel) -> FeeRate {
        let [slow, normal, fast] = self.levels;
        match level {
            FeeLevel::Slow => slow,
            FeeLevel::Normal => normal,
            FeeLevel::Fast => fast,
        }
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

/// The table's rate is the market too, so a custom rate is judged slow against what
/// the reference wallet pays.
fn flat(params: &UtxoParams) -> FeeContext {
    FeeContext::settle(
        params,
        [params.min_tx_fee; 3],
        params.min_relay_fee,
        params.incremental_relay_fee,
    )
}

async fn bid(
    params: &UtxoParams,
    auction: &Auction,
    client: &UtxoClient,
    fee_api: Option<&dyn FeeApi>,
) -> FeeContext {
    let chain = params.chain.as_str();
    let observed = match client.mempool_info().await {
        Ok(info) => Some(info),
        Err(error) => {
            tracing::debug!(target: TARGET, chain, %error, "no relay floor from the server");
            None
        }
    };
    let recommended = match fee_api {
        None => None,
        Some(api) => match api.recommended().await {
            Ok(fees) => Some(fees),
            Err(error) => {
                tracing::debug!(target: TARGET, chain, %error, "the fee service didn't answer");
                None
            }
        },
    };

    // A send goes to this server, so when it answers without a floor, the compiled
    // minimum beats the fee service's view of another node.
    let floor = observed
        .map(|info| info.relay_floor().unwrap_or(FeeRate::ZERO))
        .or_else(|| recommended?.minimum);
    let relay_floor = params.relay_floor(floor);
    let incremental_relay_fee =
        params.incremental_relay_floor(observed.and_then(|info| info.incremental_relay_fee));
    let settle = |market: [FeeRate; 3]| {
        FeeContext::settle(params, market, relay_floor, incremental_relay_fee)
    };

    if let Some(fees) = recommended {
        return settle([fees.hour, fees.half_hour, fees.fastest]);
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
        return settle([slow, normal, fast]);
    }

    match client.fee_histogram().await {
        Ok(buckets) => {
            let read = auction
                .target_blocks
                .map(|target_blocks| rate_from_histogram(auction, target_blocks, &buckets));
            if let [Some(slow), Some(normal), Some(fast)] = read {
                return settle([slow, normal, fast]);
            }
            tracing::debug!(target: TARGET, chain, "the mempool histogram is empty");
        }
        Err(error) => {
            tracing::debug!(target: TARGET, chain, %error, "no histogram from the server");
        }
    }

    settle([relay_floor; 3])
}

#[derive(Debug)]
pub(super) struct FeeCache {
    fee_api: Option<Arc<dyn FeeApi>>,
    held: Mutex<Option<Reading>>,
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    at_elapsed_millis: u64,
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
        let now_millis = clock.elapsed_millis();
        let mut held = self.held.lock().await;
        if let Some(reading) = *held
            && now_millis.saturating_sub(reading.at_elapsed_millis) < FEE_CACHE_TTL_MILLIS
        {
            return reading.context;
        }
        let fresh = match params.fee_market {
            FeeMarket::Auction(auction) => {
                bid(params, &auction, client, self.fee_api.as_deref()).await
            }
            FeeMarket::Flat => flat(params),
        };
        *held = Some(Reading { at_elapsed_millis: now_millis, context: fresh });
        fresh
    }
}
