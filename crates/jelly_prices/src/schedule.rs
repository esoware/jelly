use std::time::Duration;

use jelly_core::full_jitter;

use crate::feed::PassReport;

/// A timer stands still while Linux or macOS is suspended, so a wait for a wall-clock time
/// rereads the clock this often.
pub(crate) const CLOCK_CHECK_INTERVAL: Duration = Duration::from_mins(1);

const POLL_INTERVAL: Duration = Duration::from_secs(60);

const BACKOFF_FLOOR: Duration = Duration::from_secs(30);

const BACKOFF_CEILING: Duration = Duration::from_mins(15);

/// The user can be back online any moment.
const UNREACHABLE_CEILING: Duration = Duration::from_mins(2);

const MAX_SHIFT: u32 = 16;

#[derive(Debug, Default)]
pub(crate) struct Schedule {
    failures: u32,
}

impl Schedule {
    pub(crate) fn next_delay(&mut self, report: PassReport) -> Duration {
        if report.is_failure() {
            return self.backoff(report.retry_after, report.is_unreachable);
        }
        self.failures = 0;
        POLL_INTERVAL + full_jitter(POLL_INTERVAL / 4)
    }

    pub(crate) fn backoff(
        &mut self,
        retry_after: Option<Duration>,
        is_unreachable: bool,
    ) -> Duration {
        self.failures += 1;
        let ceiling = if is_unreachable { UNREACHABLE_CEILING } else { BACKOFF_CEILING };
        let span = self.backoff_span(ceiling);
        let jittered = BACKOFF_FLOOR + full_jitter(span);
        retry_after.map_or(jittered, |asked| asked.max(jittered))
    }

    fn backoff_span(&self, ceiling: Duration) -> Duration {
        let top = BACKOFF_FLOOR * (1 << self.failures.min(MAX_SHIFT));
        top.min(ceiling).saturating_sub(BACKOFF_FLOOR)
    }
}

#[cfg(test)]
mod tests {
    use std::iter::repeat_with;

    use super::*;
    use crate::feed::PassOutcome;

    fn answered() -> PassReport {
        PassReport { outcome: PassOutcome::Answered, quoted: 9, moved: 15, ..PassReport::default() }
    }

    fn nothing_answered(retry_after: Option<Duration>) -> PassReport {
        PassReport { outcome: PassOutcome::Failed, retry_after, ..PassReport::default() }
    }

    #[test]
    fn a_pass_that_answered_keeps_the_cadence() {
        let mut schedule = Schedule::default();
        for _ in 0..64u16 {
            let delay = schedule.next_delay(answered());
            assert!(delay >= POLL_INTERVAL, "{delay:?}");
            assert!(delay <= Duration::from_secs(75), "{delay:?}");
        }
        assert_eq!(schedule.failures, 0);
    }

    #[test]
    fn a_pass_that_got_nothing_backs_off_and_stops_at_the_ceiling() {
        let mut schedule = Schedule::default();
        let mut longest = Duration::ZERO;
        for round in 1..=84u32 {
            let delay = schedule.next_delay(nothing_answered(None));
            assert_eq!(schedule.failures, round);
            assert!(delay >= BACKOFF_FLOOR, "{delay:?}");
            assert!(delay <= BACKOFF_CEILING, "{delay:?}");
            longest = longest.max(delay);
        }
        assert!(longest > Duration::from_secs(450), "the window never neared the ceiling");
    }

    #[test]
    fn a_provider_out_of_reach_is_asked_again_within_two_minutes() {
        let mut schedule = Schedule::default();
        let offline = PassReport { is_unreachable: true, ..PassReport::default() };
        let longest = repeat_with(|| schedule.next_delay(offline)).take(84).max();
        assert!(longest <= Some(Duration::from_mins(2)), "{longest:?}");
    }

    #[test]
    fn a_pass_whose_every_answer_was_unusable_backs_off() {
        let mut schedule = Schedule::default();
        let unusable =
            PassReport { outcome: PassOutcome::Answered, rejected: 9, ..PassReport::default() };
        assert!(unusable.is_failure());
        assert!(schedule.next_delay(unusable) >= BACKOFF_FLOOR);
        assert_eq!(schedule.failures, 1);
    }

    #[test]
    fn one_pass_that_answered_resets_the_backoff() {
        let mut schedule = Schedule::default();
        for _ in 0..8u8 {
            schedule.next_delay(nothing_answered(None));
        }
        assert_eq!(schedule.failures, 8);
        let delay = schedule.next_delay(answered());
        assert_eq!(schedule.failures, 0);
        assert!(delay >= POLL_INTERVAL, "{delay:?}");
    }

    #[test]
    fn the_longer_of_the_retry_after_and_the_backoff_wins() {
        let mut schedule = Schedule::default();
        let asked = Duration::from_mins(20);
        assert_eq!(schedule.next_delay(nothing_answered(Some(asked))), asked);

        let brief = Duration::from_secs(1);
        let longest =
            repeat_with(|| schedule.next_delay(nothing_answered(Some(brief)))).take(84).max();
        assert!(longest > Some(Duration::from_secs(450)), "a brief wait replaced the backoff");
    }

    #[test]
    fn the_jitter_actually_moves() {
        let mut schedule = Schedule::default();
        let walk: Vec<Duration> =
            repeat_with(|| schedule.next_delay(answered())).take(16).collect();
        assert!(walk.iter().any(|delay| *delay != walk[0]), "every pass was scheduled identically");
    }
}
