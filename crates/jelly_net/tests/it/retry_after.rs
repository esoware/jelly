use std::time::Duration;

use jelly_net::RetryAfter;

#[test]
fn a_delta_and_a_date_parse() {
    assert_eq!(RetryAfter::parse("120"), Some(RetryAfter::After(Duration::from_secs(120))));
    assert_eq!(
        RetryAfter::parse("Thu, 01 Jan 2026 00:01:00 GMT"),
        Some(RetryAfter::AtUnixSecs(1_767_225_660))
    );
    assert_eq!(
        RetryAfter::parse("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(RetryAfter::AtUnixSecs(784_111_777))
    );
}

#[test]
fn a_malformed_header_is_no_header() {
    for header in [
        "",
        "   ",
        "soon",
        "Mon, 32 Xxx 2026 00:00:00 GMT",
        "Thu, 01 Jan 2026 00:00:00 UTC",
        "Thu, 01 Jan 2026 25:00:00 GMT",
        "Thu 01 Jan 2026 00:00:00 GMT",
    ] {
        assert_eq!(RetryAfter::parse(header), None, "{header}");
    }
}

#[test]
fn bug_a_server_cannot_ask_for_more_than_fifteen_minutes() {
    let longest = Duration::from_mins(15);
    let short = Duration::from_mins(2);
    assert_eq!(RetryAfter::After(short).resolve(0), short);
    assert_eq!(RetryAfter::After(Duration::from_hours(24)).resolve(0), longest);
    assert_eq!(RetryAfter::AtUnixSecs(86_400).resolve(0), longest);
    assert_eq!(RetryAfter::AtUnixSecs(0).resolve(86_400), Duration::ZERO, "it has passed");
}
