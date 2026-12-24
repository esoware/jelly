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
    Quarantined,
}

const FULL_PERMILLE: u16 = 1000;

const ALPHA_PERMILLE: u16 = 300;
const HEALTHY_MIN_PERMILLE: u16 = 600;
const QUARANTINE_AFTER_FAILURES: u32 = 3;
const QUARANTINE_FOR: Duration = Duration::from_secs(20);
const DECAY_HALF_LIFE_SECS: i64 = 3600;
const MAX_HALVINGS: i64 = 16;

const fn latency_tier(health: &EndpointHealth) -> u8 {
    match health.latency_ms {
        None => 1,
        Some(millis) if millis < 250 => 0,
        Some(millis) if millis < 750 => 1,
        Some(millis) if millis < 2000 => 2,
        Some(_) => 3,
    }
}

const fn last_seen_unix_secs(health: &EndpointHealth) -> Option<i64> {
    match (health.last_success_unix_secs, health.last_failure_unix_secs) {
        (Some(success), Some(failure)) if failure > success => Some(failure),
        (Some(success), _) => Some(success),
        (None, failure) => failure,
    }
}

/// Drifts toward the baseline while nothing is heard from the endpoint. The record keeps the score
/// as of its last outcome, so the age is counted once.
fn decayed_score(health: &EndpointHealth, now_unix_secs: i64) -> u16 {
    let age_secs =
        last_seen_unix_secs(health).map_or(0, |seen| now_unix_secs.saturating_sub(seen).max(0));
    let halvings = (age_secs / DECAY_HALF_LIFE_SECS).min(MAX_HALVINGS);
    let baseline = i64::from(EndpointHealth::BASELINE_PERMILLE);
    let distance = (i64::from(health.score_permille) - baseline) / (1 << halvings);
    let score =
        u64::try_from(baseline + distance).expect("lies between the score and the baseline");
    clamp_permille(score)
}

#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthEntry {
    pub url: String,
    pub class: HealthClass,
    pub health: EndpointHealth,
}

#[derive(Debug, Default)]
struct Record {
    health: EndpointHealth,
    quarantine_until_millis: Option<u64>,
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
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        let observed_millis = duration_millis(latency);
        self.update(endpoint, |record| {
            let score = u64::from(decayed_score(&record.health, now_unix_secs));
            record.health.score_permille = clamp_permille(ewma(score, u64::from(FULL_PERMILLE)));
            record.health.successes += 1;
            record.health.consecutive_failures = 0;
            record.health.last_success_unix_secs = Some(now_unix_secs);
            record.health.last_error = None;
            record.health.latency_ms = Some(
                record
                    .health
                    .latency_ms
                    .map_or(observed_millis, |previous| ewma(previous, observed_millis)),
            );
            record.quarantine_until_millis = None;
        });
    }

    pub fn record_failure(&self, endpoint: &Endpoint, error: &NetError) {
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        let now_millis = self.clock.elapsed_millis();
        let message = error.to_string();
        tracing::debug!(
            target: TARGET,
            chain = endpoint.chain().as_str(),
            endpoint = %endpoint.label(),
            kind = error.kind().as_str(),
            "endpoint failure"
        );
        self.update(endpoint, |record| {
            let score = u64::from(decayed_score(&record.health, now_unix_secs));
            record.health.score_permille = clamp_permille(ewma(score, 0));
            record.health.failures += 1;
            // A restored count can already be at the maximum.
            record.health.consecutive_failures =
                record.health.consecutive_failures.saturating_add(1);
            record.health.last_failure_unix_secs = Some(now_unix_secs);
            record.health.last_error = Some(message);
            if record.health.consecutive_failures >= QUARANTINE_AFTER_FAILURES {
                record.quarantine_until_millis = Some(now_millis + duration_millis(QUARANTINE_FOR));
            }
        });
    }

    fn update(&self, endpoint: &Endpoint, change: impl FnOnce(&mut Record)) {
        let (before, after) = {
            let mut records = self.records.lock();
            let record = records
                .entry(endpoint.chain())
                .or_default()
                .entry(endpoint.url().to_owned())
                .or_default();
            let before = self.class_of(record);
            change(record);
            record.is_touched = true;
            (before, self.class_of(record))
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

    pub fn restore(&self, chain: ChainId, url: impl Into<String>, health: EndpointHealth) {
        self.records.lock().entry(chain).or_default().insert(
            url.into(),
            Record { health, quarantine_until_millis: None, is_touched: false },
        );
    }

    /// Leaves out a record that was only restored, since the store already holds it.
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
        records.get(&chain).and_then(|urls| urls.get(url)).map_or_else(
            || (HealthClass::Unknown, latency_tier(&EndpointHealth::default())),
            |record| (self.class_of(record), latency_tier(&record.health)),
        )
    }

    fn class_of(&self, record: &Record) -> HealthClass {
        if record.quarantine_until_millis.is_some_and(|until| self.clock.elapsed_millis() < until) {
            return HealthClass::Quarantined;
        }
        if record.health.successes == 0 && record.health.failures == 0 {
            return HealthClass::Unknown;
        }
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        if decayed_score(&record.health, now_unix_secs) >= HEALTHY_MIN_PERMILLE {
            HealthClass::Healthy
        } else {
            HealthClass::Degraded
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn entry(&self, chain: ChainId, url: &str) -> HealthEntry {
        let records = self.records.lock();
        self.entry_of(url, records.get(&chain).and_then(|urls| urls.get(url)))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn snapshot(&self, chain: ChainId) -> Vec<HealthEntry> {
        let mut rows: Vec<HealthEntry> = self
            .records
            .lock()
            .get(&chain)
            .into_iter()
            .flatten()
            .map(|(url, record)| self.entry_of(url, Some(record)))
            .collect();
        rows.sort_by(|a, b| a.url.cmp(&b.url));
        rows
    }

    #[cfg(any(test, feature = "test-util"))]
    fn entry_of(&self, url: &str, record: Option<&Record>) -> HealthEntry {
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        HealthEntry {
            url: url.to_owned(),
            class: record.map_or(HealthClass::Unknown, |record| self.class_of(record)),
            health: record.map_or_default(|record| EndpointHealth {
                score_permille: decayed_score(&record.health, now_unix_secs),
                ..record.health.clone()
            }),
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
        let tier = |ms: u64| {
            latency_tier(&EndpointHealth { latency_ms: Some(ms), ..EndpointHealth::default() })
        };
        assert_eq!(tier(10), tier(240));
        assert_eq!(tier(300), tier(700));
        assert!(tier(200) < tier(300));
        assert!(tier(1000) < tier(5000));
        assert_eq!(latency_tier(&EndpointHealth::default()), 1);
    }

    #[test]
    fn an_untried_endpoint_ranks_as_unknown_in_the_middle_latency_tier() {
        let tracker = HealthTracker::new(Arc::new(FakeClock::default()));
        assert_eq!(tracker.rank(ChainId::Ethereum, "https://a.example"), (HealthClass::Unknown, 1));
    }
}
