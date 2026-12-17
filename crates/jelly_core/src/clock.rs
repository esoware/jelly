use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub trait Clock: Send + Sync + fmt::Debug {
    fn now_secs(&self) -> Result<i64, ClockError> {
        let secs = self.now_millis()? / 1000;
        Ok(i64::try_from(secs).expect("u64 milliseconds in seconds fit in i64"))
    }

    fn now_millis(&self) -> Result<u64, ClockError>;

    /// Monotonic, from an origin the implementation picks.
    fn elapsed_millis(&self) -> u64;

    fn deadline_in(&self, budget: Duration) -> Deadline {
        let millis = duration_millis(budget);
        Deadline { at_elapsed_millis: self.elapsed_millis().saturating_add(millis) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum ClockError {
    #[error("the system clock is before the Unix epoch")]
    BeforeEpoch,
    #[error("the system clock is outside the representable range")]
    OutOfRange,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[expect(clippy::disallowed_methods, reason = "the only wall clock")]
    fn now_millis(&self) -> Result<u64, ClockError> {
        let since_epoch =
            SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| ClockError::BeforeEpoch)?;
        u64::try_from(since_epoch.as_millis()).map_err(|_| ClockError::OutOfRange)
    }

    #[expect(clippy::disallowed_methods, reason = "the only monotonic clock")]
    fn elapsed_millis(&self) -> u64 {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let origin = ORIGIN.get_or_init(Instant::now);
        duration_millis(origin.elapsed())
    }
}

/// Every endpoint attempt shares one, so retries can't multiply the request budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Deadline {
    at_elapsed_millis: u64,
}

impl Deadline {
    #[cfg(feature = "test-util")]
    pub const NEVER: Self = Self { at_elapsed_millis: u64::MAX };

    pub const EXPIRED: Self = Self { at_elapsed_millis: 0 };

    /// Covers the request in flight and the writes that save progress. Shorter than the
    /// engine's watchdog grace, so a pass cut off here still reports its own failure.
    pub const GRACE: Duration = Duration::from_secs(15);

    pub fn remaining(self, clock: &dyn Clock) -> Duration {
        Duration::from_millis(self.at_elapsed_millis.saturating_sub(clock.elapsed_millis()))
    }

    pub fn cutoff(self, clock: &dyn Clock) -> Duration {
        self.remaining(clock).saturating_add(Self::GRACE)
    }

    pub fn is_expired(self, clock: &dyn Clock) -> bool {
        clock.elapsed_millis() >= self.at_elapsed_millis
    }
}

/// Doubles the wait between reads of a source while it stays quiet.
#[derive(Debug, Clone, Copy, Default)]
pub struct Backoff {
    due: Option<Deadline>,
    wait: Duration,
}

impl Backoff {
    /// Due until the first wait is set.
    pub fn is_due(self, clock: &dyn Clock) -> bool {
        self.due.is_none_or(|due| due.is_expired(clock))
    }

    /// Due now, and the next wait still doubles the last one.
    pub const fn hurry(&mut self) {
        self.due = None;
    }

    /// The next wait is the first one again.
    pub const fn restart(&mut self) {
        self.wait = Duration::ZERO;
    }

    /// Waits twice as long as last time, but at least `first` and at most `ceiling`.
    pub fn back_off(&mut self, first: Duration, ceiling: Duration, clock: &dyn Clock) {
        self.wait = self.wait.saturating_mul(2).max(first).min(ceiling);
        self.due = Some(clock.deadline_in(self.wait));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::FakeClock;

    const FIRST: Duration = Duration::from_secs(60);
    const CEILING: Duration = Duration::from_secs(600);

    fn waits_out(backoff: Backoff, clock: &FakeClock, wait: Duration) {
        clock.advance(wait.saturating_sub(Duration::from_secs(1)));
        assert!(!backoff.is_due(clock), "not before {wait:?}");
        clock.advance(Duration::from_secs(1));
        assert!(backoff.is_due(clock), "after {wait:?}");
    }

    #[test]
    fn a_backoff_doubles_up_to_its_ceiling_and_starts_over_from_the_first_wait() {
        let clock = FakeClock::default();
        let mut backoff = Backoff::default();
        assert!(backoff.is_due(&clock), "nothing has been read yet");
        for secs in [60, 120, 240, 480, 600, 600] {
            backoff.back_off(FIRST, CEILING, &clock);
            waits_out(backoff, &clock, Duration::from_secs(secs));
        }

        backoff.restart();
        assert!(backoff.is_due(&clock), "a restart leaves the deadline alone");
        backoff.back_off(FIRST, CEILING, &clock);
        waits_out(backoff, &clock, FIRST);
    }

    #[test]
    fn a_hurried_backoff_is_due_at_once_and_keeps_its_wait() {
        let clock = FakeClock::default();
        let mut backoff = Backoff::default();
        backoff.back_off(FIRST, CEILING, &clock);
        backoff.hurry();
        assert!(backoff.is_due(&clock));
        backoff.back_off(FIRST, CEILING, &clock);
        waits_out(backoff, &clock, 2 * FIRST);
    }

    #[test]
    fn a_ceiling_below_the_first_wait_caps_every_wait() {
        let clock = FakeClock::default();
        let mut backoff = Backoff::default();
        backoff.back_off(FIRST, Duration::from_secs(10), &clock);
        waits_out(backoff, &clock, Duration::from_secs(10));
    }
}
