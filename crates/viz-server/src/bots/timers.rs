use std::time::Duration;

use croner::{
    Cron, CronError,
    parser::{CronParser, Seconds, Year},
};
use jiff::{Timestamp, tz::TimeZone};

/// How often the timer loop checks the store for due timers.
pub const TIMER_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum lateness still treated as the current occurrence (one poll plus
/// slack).
pub(super) const STALE_AFTER_MS: i64 = 40_000;

/// # Errors
/// Returns [`CronError`] unless `expression` is a valid five-field cron.
pub fn parse_recurrence(expression: &str) -> Result<Cron, CronError> {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(expression)
}

pub(super) fn next_due(cron: &Cron, now_ms: i64) -> Option<i64> {
    let now = Timestamp::from_millisecond(now_ms).ok()?;
    let zoned = now.to_zoned_datetime(TimeZone::system());
    let next = cron.find_next_occurrence(&zoned, false).ok()?;
    Some(next.timestamp().as_millisecond())
}
