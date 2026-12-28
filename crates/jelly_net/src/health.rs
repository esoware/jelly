use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{ChainId, Clock, EndpointHealth, EndpointHealthRecord, duration_millis};
use parking_lot::Mutex;

use crate::endpoint::Endpoint;
use crate::error::NetError;

const TARGET: &str = "jelly::net::health";

/// Declaration order is preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HealthClass {
    Healthy,
    Unknown,
    Degraded,
}

const FULL_PERMILLE: u16 = 1000;

const ALPHA_PERMILLE: u16 = 300;
const HEALTHY_MIN_PERMILLE: u16 = 600;
const DECAY_HALF_LIFE_SECS: i64 = 3600;
const MAX_HALVINGS: i64 = 16;

/// An endpoint nobody has tried starts here, and an old score decays back toward it.
const BASELINE_PERMILLE: u16 = 750;

const UNTRIED_LATENCY_TIER: u8 = 1;

const fn latency_tier(latency_ms: Option<u64>) -> u8 {
    match latency_ms {
        None => UNTRIED_LATENCY_TIER,
        Some(millis) if millis < 250 => 0,
        Some(millis) if millis < 750 => 1,
        Some(millis) if millis < 2000 => 2,
        Some(_) => 3,
    }
}

/// The record keeps the score as of its last outcome, so the age is counted once.
fn decayed_score(health: &EndpointHealth, now_unix_secs: i64) -> u16 {
    let age_secs = now_unix_secs.saturating_sub(health.last_seen_unix_secs).max(0);
    let halvings = (age_secs / DECAY_HALF_LIFE_SECS).min(MAX_HALVINGS);
    let baseline = i64::from(BASELINE_PERMILLE);
    let distance = (i64::from(health.score_permille) - baseline) / (1 << halvings);
    let score =
        u64::try_from(baseline + distance).expect("lies between the score and the baseline");
    clamp_permille(score)
}

/// The score `health` moves to by an outcome worth `target_permille`.
fn moved_score(health: Option<&EndpointHealth>, target_permille: u16, now_unix_secs: i64) -> u16 {
    let score = health.map_or(BASELINE_PERMILLE, |health| decayed_score(health, now_unix_secs));
    clamp_permille(ewma(u64::from(score), u64::from(target_permille)))
}

#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthEntry {
    pub class: HealthClass,
    pub score_permille: u16,
    pub latency_ms: Option<u64>,
}

#[derive(Debug)]
struct Record {
    health: EndpointHealth,
    is_touched: bool,
}

#[derive(Debug)]
pub struct HealthTracker {
    clock: Arc<dyn Clock>,
    records: Mutex<HashMap<ChainId, HashMap<String, Record>>>,
}

impl HealthTracker {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self { clock, records: Mutex::new(HashMap::new()) }
    }

    pub fn record_success(&self, endpoint: &Endpoint, latency: Duration) {
        let last_seen_unix_secs = self.clock.now_secs().unwrap_or_default();
        let observed_millis = duration_millis(latency);
        self.update(endpoint, |health| {
            let previous = health.and_then(|health| health.latency_ms);
            EndpointHealth {
                score_permille: moved_score(health, FULL_PERMILLE, last_seen_unix_secs),
                latency_ms: Some(previous.map_or(observed_millis, |ms| ewma(ms, observed_millis))),
                last_seen_unix_secs,
            }
        });
    }

    pub fn record_failure(&self, endpoint: &Endpoint, error: &NetError) {
        let last_seen_unix_secs = self.clock.now_secs().unwrap_or_default();
        tracing::debug!(
            target: TARGET,
            chain = endpoint.chain().as_str(),
            endpoint = %endpoint.label(),
            kind = error.kind().as_str(),
            "endpoint failure"
        );
        self.update(endpoint, |health| EndpointHealth {
            score_permille: moved_score(health, 0, last_seen_unix_secs),
            latency_ms: health.and_then(|health| health.latency_ms),
            last_seen_unix_secs,
        });
    }

    fn update(
        &self,
        endpoint: &Endpoint,
        change: impl FnOnce(Option<&EndpointHealth>) -> EndpointHealth,
    ) {
        let (before, after) = {
            let mut records = self.records.lock();
            let urls = records.entry(endpoint.chain()).or_default();
            let known = urls.get(endpoint.url()).map(|record| &record.health);
            let before = self.class_of(known);
            let health = change(known);
            let after = self.class_of(Some(&health));
            urls.insert(endpoint.url().to_owned(), Record { health, is_touched: true });
            (before, after)
        };
        if before != after {
            tracing::debug!(
                target: TARGET,
                chain = endpoint.chain().as_str(),
                endpoint = %endpoint.label(),
                class = ?after,
                "endpoint health changed"
            );
        }
    }

    /// A time ahead of the clock would never age, so it counts as now.
    pub fn restore(&self, chain: ChainId, url: impl Into<String>, mut health: EndpointHealth) {
        if let Ok(now_unix_secs) = self.clock.now_secs() {
            health.last_seen_unix_secs = health.last_seen_unix_secs.min(now_unix_secs);
        }
        let record = Record { health, is_touched: false };
        self.records.lock().entry(chain).or_default().insert(url.into(), record);
    }

    pub fn touched(&self) -> Vec<EndpointHealthRecord> {
        let records = self.records.lock();
        ChainId::ALL
            .into_iter()
            .flat_map(|chain| {
                let mut rows: Vec<EndpointHealthRecord> = records
                    .get(&chain)
                    .into_iter()
                    .flatten()
                    .filter(|(_, record)| record.is_touched)
                    .map(|(url, record)| EndpointHealthRecord {
                        chain,
                        url: url.clone(),
                        health: record.health.clone(),
                    })
                    .collect();
                rows.sort_by(|a, b| a.url.cmp(&b.url));
                rows
            })
            .collect()
    }

    pub(crate) fn rank(&self, chain: ChainId, url: &str) -> (HealthClass, u8) {
        let records = self.records.lock();
        let health = records.get(&chain).and_then(|urls| urls.get(url)).map(|known| &known.health);
        (self.class_of(health), latency_tier(health.and_then(|health| health.latency_ms)))
    }

    fn class_of(&self, health: Option<&EndpointHealth>) -> HealthClass {
        let Some(health) = health else { return HealthClass::Unknown };
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        if decayed_score(health, now_unix_secs) >= HEALTHY_MIN_PERMILLE {
            HealthClass::Healthy
        } else {
            HealthClass::Degraded
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn entry(&self, chain: ChainId, url: &str) -> HealthEntry {
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        let records = self.records.lock();
        let health = records.get(&chain).and_then(|urls| urls.get(url)).map(|known| &known.health);
        HealthEntry {
            class: self.class_of(health),
            score_permille: health
                .map_or(BASELINE_PERMILLE, |health| decayed_score(health, now_unix_secs)),
            latency_ms: health.and_then(|health| health.latency_ms),
        }
    }
}

fn ewma(current: u64, target: u64) -> u64 {
    let (current, target) = (i128::from(current), i128::from(target));
    let step = (target - current) * i128::from(ALPHA_PERMILLE) / i128::from(FULL_PERMILLE);
    u64::try_from(current + step).expect("lies between current and target")
}

fn clamp_permille(value: u64) -> u16 {
    u16::try_from(value.min(u64::from(FULL_PERMILLE))).expect("a full score fits")
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::FakeClock;

    use super::*;

    #[test]
    fn latency_tiers_are_coarse_enough_not_to_flap() {
        let tier = |ms: u64| latency_tier(Some(ms));
        assert_eq!(tier(10), tier(240));
        assert_eq!(tier(300), tier(700));
        assert!(tier(200) < tier(300));
        assert!(tier(1000) < tier(5000));
        assert_eq!(latency_tier(None), 1);
    }

    #[test]
    fn an_untried_endpoint_ranks_as_unknown_in_the_middle_latency_tier() {
        let tracker = HealthTracker::new(Arc::new(FakeClock::default()));
        assert_eq!(tracker.rank(ChainId::Ethereum, "https://a.example"), (HealthClass::Unknown, 1));
    }
}
