use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use jelly_vault::Argon2Params;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub pass_budget: Duration,
    /// Guards against an adapter that ignores its deadline. Keep it above
    /// [`jelly_core::Deadline::GRACE`], so an adapter that cuts its own pass off reports
    /// that failure itself.
    pub pass_grace: Duration,
    /// Bounds both the event sink and the broadcast the interface subscribes to. Neither
    /// channel takes a bound of zero.
    pub event_capacity: NonZeroUsize,
    pub event_flush: Duration,
    pub write_attempts: NonZeroU32,
    pub retry_delay: Duration,
    pub vault_kdf: Argon2Params,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            pass_budget: Duration::from_secs(120),
            pass_grace: Duration::from_secs(30),
            event_capacity: NonZeroUsize::new(1024).expect("the capacity is not zero"),
            event_flush: Duration::from_millis(100),
            write_attempts: NonZeroU32::new(5).expect("the attempts are not zero"),
            retry_delay: Duration::from_secs(2),
            vault_kdf: Argon2Params::RECOMMENDED,
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::Deadline;

    use super::*;

    #[test]
    fn the_watchdog_waits_longer_than_an_adapter_waits_on_itself() {
        let config = EngineConfig::default();
        assert!(config.pass_grace > Deadline::GRACE);
    }
}
