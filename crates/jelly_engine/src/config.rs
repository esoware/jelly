use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use jelly_vault::Argon2Params;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub pass_budget: Duration,
    /// For the request in flight at the deadline and the writes that save progress. Less would cut
    /// off slow Monero passes.
    pub pass_grace: Duration,
    /// Bounds both the event sink and the broadcast the interface subscribes to. Neither
    /// channel takes a bound of zero. An EVM pass emits every balance of the wallet without a pause.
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
            event_capacity: NonZeroUsize::new(8192).expect("the capacity is not zero"),
            event_flush: Duration::from_millis(100),
            write_attempts: NonZeroU32::new(5).expect("the attempts are not zero"),
            retry_delay: Duration::from_secs(2),
            vault_kdf: Argon2Params::RECOMMENDED,
        }
    }
}
