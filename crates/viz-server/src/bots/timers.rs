use std::time::Duration;

use croner::{
    Cron, CronError,
    parser::{CronParser, Seconds, Year},
};
use jiff::{Timestamp, tz::TimeZone};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use viz_protocol::TimerId;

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

/// Deterministic id for a configured schedule, kept distinct from dynamic
/// reminders by its `UUIDv8` version.
pub(super) fn schedule_timer_id(bot: &str, name: &str) -> TimerId {
    let digest = Sha256::digest(format!("viz:bot-schedule:{bot}\0{name}"));
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    TimerId::from_uuid(Uuid::new_v8(bytes))
}

pub(super) fn is_schedule(id: &TimerId) -> bool {
    id.as_str()
        .strip_prefix(TimerId::PREFIX)
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .is_some_and(|uuid| uuid.get_version_num() == 8)
}

pub(super) fn next_due(cron: &Cron, now_ms: i64) -> Option<i64> {
    let now = Timestamp::from_millisecond(now_ms).ok()?;
    let zoned = now.to_zoned_datetime(TimeZone::system());
    let next = cron.find_next_occurrence(&zoned, false).ok()?;
    Some(next.timestamp().as_millisecond())
}
