use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};

/// The most a server can ask for.
const LONGEST_WAIT: Duration = Duration::from_mins(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAfter {
    After(Duration),
    AtUnixSecs(i64),
}

impl RetryAfter {
    pub fn parse(header: &str) -> Option<Self> {
        let value = header.trim();
        if value.bytes().all(|byte| byte.is_ascii_digit()) {
            return value.parse::<u64>().ok().map(|secs| Self::After(Duration::from_secs(secs)));
        }
        imf_fixdate_unix_secs(value).map(Self::AtUnixSecs)
    }

    pub(crate) fn of(headers: &HeaderMap) -> Option<Self> {
        headers.get(RETRY_AFTER)?.to_str().ok().and_then(Self::parse)
    }

    pub fn resolve(self, now_unix_secs: i64) -> Duration {
        let asked = match self {
            Self::After(delay) => delay,
            Self::AtUnixSecs(at_unix_secs) => {
                u64::try_from(at_unix_secs.saturating_sub(now_unix_secs))
                    .map_or(Duration::ZERO, Duration::from_secs)
            }
        };
        asked.min(LONGEST_WAIT)
    }
}

const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Such as `Sun, 06 Nov 1994 08:49:37 GMT`, read leniently.
fn imf_fixdate_unix_secs(value: &str) -> Option<i64> {
    let (_, rest) = value.split_once(", ")?;
    let mut fields = rest.split(' ');
    let day: i64 = fields.next()?.parse().ok()?;
    let month_name = fields.next()?;
    let year: i64 = fields.next()?.parse().ok()?;
    let time = fields.next()?;
    if fields.next() != Some("GMT") {
        return None;
    }
    let month =
        (1..).zip(MONTHS).find_map(|(number, name)| (name == month_name).then_some(number))?;
    let mut time_fields = time.split(':');
    let hour: i64 = time_fields.next()?.parse().ok()?;
    let minute: i64 = time_fields.next()?.parse().ok()?;
    let second: i64 = time_fields.next()?.parse().ok()?;
    if time_fields.next().is_some() || !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400)?.checked_add(hour * 3_600 + minute * 60)?.checked_add(second)
}

/// Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = if month <= 2 { year.checked_sub(1)? } else { year };
    let era = (if year >= 0 { year } else { year.checked_sub(399)? }) / 400;
    let year_of_era = year - era * 400;
    let month_shift = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_shift + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era.checked_mul(146_097)?.checked_add(day_of_era)?.checked_sub(719_468)
}
