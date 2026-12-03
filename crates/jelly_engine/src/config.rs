use std::time::Duration;

use jelly_vault::Argon2Params;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub pass_budget: Duration,
    /// Guards against an adapter that ignores its deadline. Keep it above
    /// [`jelly_core::Deadline::GRACE`], so an adapter that cuts its own pass off reports
    /// that failure itself.
    pub pass_grace: Duration,
    /// Bounds both the event sink and the broadcast the interface subscribes to.
    pub event_capacity: usize,
    pub event_flush: Duration,
    pub write_attempts: u32,
    pub retry_delay: Duration,
    pub vault_kdf: Argon2Params,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            pass_budget: Duration::from_secs(120),
            pass_grace: Duration::from_secs(30),
            event_capacity: 1024,
            event_flush: Duration::from_millis(100),
            write_attempts: 5,
            retry_delay: Duration::from_secs(2),
            vault_kdf: Argon2Params::RECOMMENDED,
        }
    }
}

impl EngineConfig {
    pub(crate) fn pass_watchdog(&self) -> Duration {
        self.pass_budget + self.pass_grace.max(Duration::from_millis(1))
    }

    /// A bounded channel of zero can't be built.
    pub(crate) const fn channel_capacity(&self) -> usize {
        if self.event_capacity == 0 { 1 } else { self.event_capacity }
    }

    pub(crate) const fn attempts(&self) -> u32 {
        if self.write_attempts == 0 { 1 } else { self.write_attempts }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::Deadline;

    use super::*;

    #[test]
    fn the_watchdog_always_outlasts_the_budget() {
        for grace in [Duration::ZERO, Duration::from_millis(1), Duration::from_secs(30)] {
            let config = EngineConfig { pass_grace: grace, ..EngineConfig::default() };
            assert!(config.pass_watchdog() > config.pass_budget, "grace {grace:?}");
        }
    }

    #[test]
    fn the_watchdog_waits_longer_than_an_adapter_waits_on_itself() {
        let config = EngineConfig::default();
        assert!(config.pass_grace > Deadline::GRACE);
    }

    #[test]
    fn zero_capacity_and_attempts_clamp_to_one() {
        let config = EngineConfig { event_capacity: 0, ..EngineConfig::default() };
        assert_eq!(config.channel_capacity(), 1);
        let config = EngineConfig { write_attempts: 0, ..EngineConfig::default() };
        assert_eq!(config.attempts(), 1);
    }
}
