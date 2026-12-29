use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{Clock, duration_millis, full_jitter};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::retry_after::RetryAfter;

/// The most a server's `Retry-After` can ask for.
const LONGEST_COOLDOWN: Duration = Duration::from_mins(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacerPolicy {
    pub min_interval: Duration,
    pub burst: u32,
    pub max_concurrent: usize,
    pub backoff_floor: Duration,
    pub backoff_ceiling: Duration,
}

impl PacerPolicy {
    pub(crate) const DEFAULT: Self = Self {
        min_interval: Duration::from_millis(200),
        burst: 4,
        max_concurrent: 4,
        backoff_floor: Duration::from_millis(500),
        backoff_ceiling: Duration::from_secs(60),
    };

    #[cfg(any(test, feature = "test-util"))]
    pub const UNTHROTTLED: Self = Self {
        min_interval: Duration::from_millis(1),
        burst: u32::MAX,
        max_concurrent: usize::MAX,
        backoff_floor: Duration::from_millis(1),
        backoff_ceiling: Duration::from_millis(1),
    };
}

#[derive(Debug)]
struct Lane {
    tokens: u32,
    last_refill_millis: u64,
    cooldown_until_millis: u64,
    consecutive_failures: u32,
    slots: Arc<Semaphore>,
}

impl Lane {
    fn new(policy: &PacerPolicy, now_millis: u64) -> Self {
        Self {
            tokens: policy.burst,
            last_refill_millis: now_millis,
            cooldown_until_millis: 0,
            consecutive_failures: 0,
            slots: Arc::new(Semaphore::new(policy.max_concurrent.min(Semaphore::MAX_PERMITS))),
        }
    }

    fn refill(&mut self, policy: &PacerPolicy, now_millis: u64) {
        let interval_millis = duration_millis(policy.min_interval);
        // A caller that read the clock before another took the lock can be behind the lane.
        let elapsed_millis = now_millis.saturating_sub(self.last_refill_millis);
        let earned = elapsed_millis / interval_millis;
        if earned == 0 {
            return;
        }
        let gained = u32::try_from(earned).unwrap_or(u32::MAX);
        self.tokens = self.tokens.saturating_add(gained).min(policy.burst);
        self.last_refill_millis += earned * interval_millis;
    }

    fn wait(&self, policy: &PacerPolicy, now_millis: u64) -> Duration {
        let cooldown_millis = self.cooldown_until_millis.saturating_sub(now_millis);
        if cooldown_millis > 0 {
            return Duration::from_millis(cooldown_millis);
        }
        if self.tokens > 0 {
            return Duration::ZERO;
        }
        let interval_millis = duration_millis(policy.min_interval);
        let since_millis = now_millis.saturating_sub(self.last_refill_millis);
        Duration::from_millis(interval_millis - since_millis % interval_millis)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub wait: Duration,
    pub is_short_of_tokens: bool,
}

/// Lanes span chains, because a provider's rate limit doesn't know which chain asked.
#[derive(Debug)]
pub(crate) struct Pacer {
    policy: PacerPolicy,
    min_intervals: Mutex<HashMap<String, Duration>>,
    clock: Arc<dyn Clock>,
    lanes: Mutex<HashMap<String, Lane>>,
}

impl Pacer {
    pub(crate) fn new(policy: PacerPolicy, clock: Arc<dyn Clock>) -> Self {
        Self { policy, min_intervals: Mutex::default(), clock, lanes: Mutex::default() }
    }

    pub(crate) fn set_min_interval(&self, url: &str, min_interval: Option<Duration>) {
        let mut min_intervals = self.min_intervals.lock();
        match min_interval {
            Some(min_interval) => min_intervals.insert(url.to_owned(), min_interval),
            None => min_intervals.remove(url),
        };
    }

    pub(crate) fn min_interval(&self, url: &str) -> Option<Duration> {
        self.min_intervals.lock().get(url).copied()
    }

    fn policy_of(&self, url: &str) -> PacerPolicy {
        self.min_interval(url).map_or(self.policy, |min_interval| PacerPolicy {
            min_interval,
            burst: 1,
            ..self.policy
        })
    }

    #[cfg(test)]
    pub(crate) fn ready_in(&self, url: &str) -> Duration {
        let policy = self.policy_of(url);
        let now_millis = self.clock.elapsed_millis();
        let mut lanes = self.lanes.lock();
        let lane = Self::lane(&mut lanes, url, &policy, now_millis);
        lane.refill(&policy, now_millis);
        lane.wait(&policy, now_millis)
    }

    pub(crate) fn try_acquire(&self, url: &str) -> Result<OwnedSemaphorePermit, Refusal> {
        let policy = self.policy_of(url);
        let now_millis = self.clock.elapsed_millis();
        let mut lanes = self.lanes.lock();
        let lane = Self::lane(&mut lanes, url, &policy, now_millis);
        lane.refill(&policy, now_millis);
        let wait = lane.wait(&policy, now_millis);
        if wait > Duration::ZERO {
            let is_short_of_tokens =
                lane.cooldown_until_millis <= now_millis && lane.slots.available_permits() > 0;
            return Err(Refusal { wait, is_short_of_tokens });
        }
        let slot = Arc::clone(&lane.slots)
            .try_acquire_owned()
            .map_err(|_| Refusal { wait: policy.min_interval, is_short_of_tokens: false })?;
        if lane.tokens >= policy.burst {
            // The interval runs from the request that takes the first token, not from before it.
            lane.last_refill_millis = now_millis;
        }
        lane.tokens -= 1;
        Ok(slot)
    }

    /// Leaves a cooldown running, since the request went out before it began.
    pub(crate) fn record_success(&self, url: &str) {
        let now_millis = self.clock.elapsed_millis();
        let mut lanes = self.lanes.lock();
        let lane = Self::lane(&mut lanes, url, &self.policy, now_millis);
        lane.consecutive_failures = 0;
    }

    /// Whether the failure counts. A request that fails during a cooldown was sent before it began, so
    /// it is part of the same incident, and the longer wait holds.
    pub(crate) fn record_failure(&self, url: &str, retry_after: Option<RetryAfter>) -> bool {
        let now_unix_secs = self.clock.now_secs().unwrap_or_default();
        let now_millis = self.clock.elapsed_millis();
        let mut lanes = self.lanes.lock();
        let lane = Self::lane(&mut lanes, url, &self.policy, now_millis);
        let mut wait = retry_after.map_or_default(|value| value.resolve(now_unix_secs));
        let is_counted = lane.cooldown_until_millis <= now_millis;
        if is_counted {
            lane.consecutive_failures += 1;
            wait = wait.max(backoff(&self.policy, lane.consecutive_failures));
        }
        let wait_millis = duration_millis(wait.min(LONGEST_COOLDOWN));
        lane.cooldown_until_millis = lane.cooldown_until_millis.max(now_millis + wait_millis);
        is_counted
    }

    pub(crate) fn reset(&self) {
        self.lanes.lock().clear();
    }

    fn lane<'a>(
        lanes: &'a mut HashMap<String, Lane>,
        url: &str,
        policy: &PacerPolicy,
        now_millis: u64,
    ) -> &'a mut Lane {
        lanes.entry(url.to_owned()).or_insert_with(|| Lane::new(policy, now_millis))
    }
}

fn backoff(policy: &PacerPolicy, failures: u32) -> Duration {
    let floor_millis = duration_millis(policy.backoff_floor);
    let ceiling_millis = duration_millis(policy.backoff_ceiling);
    let window_millis = (floor_millis * (1 << (failures - 1).min(16))).min(ceiling_millis);
    full_jitter(Duration::from_millis(window_millis)).max(Duration::from_millis(floor_millis))
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::FakeClock;

    use super::*;

    const URL: &str = "https://a.example";

    const fn policy() -> PacerPolicy {
        PacerPolicy { burst: 2, max_concurrent: 1, ..PacerPolicy::DEFAULT }
    }

    fn pacer(clock: &Arc<FakeClock>) -> Pacer {
        Pacer::new(policy(), Arc::<FakeClock>::clone(clock))
    }

    #[test]
    fn the_bucket_lets_a_burst_through_then_refills_on_the_interval() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);

        drop(pacer.try_acquire(URL).expect("token one"));
        drop(pacer.try_acquire(URL).expect("token two"));

        let refusal = pacer.try_acquire(URL).expect_err("the burst is spent");
        assert_eq!(refusal, Refusal { wait: Duration::from_millis(200), is_short_of_tokens: true });
        assert_eq!(pacer.ready_in(URL), Duration::from_millis(200));

        clock.advance(Duration::from_millis(200));
        assert_eq!(pacer.ready_in(URL), Duration::ZERO);
        drop(pacer.try_acquire(URL).expect("the bucket refilled"));
    }

    #[test]
    fn the_concurrency_cap_holds_one_attempt_at_a_time() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);

        let held = pacer.try_acquire(URL).expect("the only slot");
        assert!(pacer.try_acquire(URL).is_err(), "the second attempt has no slot");
        drop(held);
        drop(pacer.try_acquire(URL).expect("the slot came back"));
    }

    #[test]
    fn retry_after_in_seconds_sets_a_hard_cooldown() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);

        pacer.record_failure(URL, RetryAfter::parse("120"));
        assert_eq!(pacer.ready_in(URL), Duration::from_secs(120));

        clock.advance(Duration::from_secs(119));
        assert_eq!(pacer.ready_in(URL), Duration::from_secs(1));
        clock.advance(Duration::from_secs(1));
        assert_eq!(pacer.ready_in(URL), Duration::ZERO);
    }

    #[test]
    fn retry_after_as_a_date_resolves_against_the_clock() {
        let clock = Arc::new(FakeClock::new(FakeClock::DEFAULT_UNIX_MILLIS));
        let pacer = pacer(&clock);
        pacer.record_failure(URL, Some(RetryAfter::AtUnixSecs(1_767_225_660)));
        assert_eq!(pacer.ready_in(URL), Duration::from_secs(60));
    }

    #[test]
    fn bug_a_retry_after_has_a_floor_and_a_ceiling() {
        let (floor, ceiling) = (policy().backoff_floor, Duration::from_mins(15));
        for (header, wait) in [
            ("0", floor),
            ("Sun, 06 Nov 1994 08:49:37 GMT", floor),
            ("86400", ceiling),
            ("Thu, 01 Jan 2099 00:00:00 GMT", ceiling),
        ] {
            let pacer = pacer(&Arc::new(FakeClock::default()));
            pacer.record_failure(URL, RetryAfter::parse(header));
            assert_eq!(pacer.ready_in(URL), wait, "{header}");
        }
    }

    #[test]
    fn an_endpoint_with_an_interval_is_never_asked_twice_within_it() {
        const INTERVAL: Duration = Duration::from_millis(1_100);
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);
        pacer.set_min_interval(URL, Some(INTERVAL));
        for idle_millis in [0, 1_099, 60_050] {
            clock.advance(INTERVAL + Duration::from_millis(idle_millis));
            drop(pacer.try_acquire(URL).expect("the lane is idle"));
            assert_eq!(pacer.ready_in(URL), INTERVAL, "after {idle_millis} idle milliseconds");
        }
    }

    #[test]
    fn a_first_failure_with_no_header_waits_out_the_floor() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);

        pacer.record_failure(URL, None);
        assert_eq!(pacer.ready_in(URL), policy().backoff_floor);

        clock.advance(policy().backoff_floor);
        pacer.record_success(URL);
        assert_eq!(pacer.ready_in(URL), Duration::ZERO);
    }

    #[test]
    fn a_run_of_failures_backs_off_past_the_floor_but_never_the_ceiling() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);

        for _ in 0..24u8 {
            clock.advance(pacer.ready_in(URL));
            assert!(pacer.record_failure(URL, None));
        }
        let wait = pacer.ready_in(URL);
        assert!(wait > policy().backoff_floor, "{wait:?}");
        assert!(wait <= policy().backoff_ceiling, "{wait:?}");
    }

    fn rate_limited_with_one_in_flight() -> Pacer {
        let pacer = Pacer::new(PacerPolicy::DEFAULT, Arc::new(FakeClock::default()));
        let in_flight = [pacer.try_acquire(URL), pacer.try_acquire(URL)];
        assert!(in_flight.iter().all(Result::is_ok), "{in_flight:?}");
        pacer.record_failure(URL, RetryAfter::parse("120"));
        pacer
    }

    #[test]
    fn bug_an_answer_that_was_already_in_flight_does_not_end_a_retry_after_cooldown() {
        let pacer = rate_limited_with_one_in_flight();
        pacer.record_success(URL);

        assert_eq!(
            pacer.ready_in(URL),
            Duration::from_secs(120),
            "the answered request went out before the server asked for 120 seconds of quiet"
        );
    }

    #[test]
    fn bug_a_failure_that_was_already_in_flight_does_not_shorten_a_retry_after_cooldown() {
        let pacer = rate_limited_with_one_in_flight();
        pacer.record_failure(URL, None);

        let wait = pacer.ready_in(URL);
        assert!(
            wait >= Duration::from_secs(120),
            "the server asked for 120 seconds, but a later timeout cut that to {wait:?}"
        );
    }

    #[test]
    fn bug_requests_that_fail_together_count_as_one_failure() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);
        assert!(pacer.record_failure(URL, None));
        for _ in 0..9u8 {
            assert!(!pacer.record_failure(URL, None));
        }
        assert_eq!(pacer.ready_in(URL), policy().backoff_floor);
        assert!(!pacer.record_failure(URL, RetryAfter::parse("60")));
        assert_eq!(pacer.ready_in(URL), Duration::from_mins(1), "a named wait still holds");
    }

    #[test]
    fn a_reset_forgets_every_endpoint() {
        let clock = Arc::new(FakeClock::default());
        let pacer = pacer(&clock);

        pacer.record_failure(URL, RetryAfter::parse("600"));
        assert_eq!(pacer.ready_in(URL), Duration::from_secs(600));
        pacer.try_acquire(URL).expect_err("the endpoint is cooling down");

        pacer.reset();
        assert_eq!(pacer.ready_in(URL), Duration::ZERO);
        drop(pacer.try_acquire(URL).expect("the cooldown is gone"));
    }
}
