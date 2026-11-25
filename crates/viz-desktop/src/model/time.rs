//! Wall-clock reads and compact relative-time labels shared by sidebar cards,
//! hover cards, completion rows, and the timeline status line.

/// One minute in milliseconds.
pub const MINUTE_MS: i64 = 60_000;
/// One hour in milliseconds.
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
/// One day in milliseconds.
pub const DAY_MS: i64 = 24 * HOUR_MS;
/// One week in milliseconds.
pub const WEEK_MS: i64 = 7 * DAY_MS;

/// Current wall-clock timestamp in milliseconds since Unix epoch.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_millis()).ok())
        .unwrap_or_default()
}

/// Compact elapsed age (`now`, `2m`, `3h`, `4d`, `2w`), or `None` when `at_ms`
/// is unset.
#[must_use]
pub fn relative_age(at_ms: i64, now_ms: i64) -> Option<String> {
    if at_ms <= 0 {
        return None;
    }
    let elapsed = now_ms.saturating_sub(at_ms).max(0);
    Some(match elapsed {
        0..MINUTE_MS => "now".to_owned(),
        MINUTE_MS..HOUR_MS => format!("{}m", elapsed / MINUTE_MS),
        HOUR_MS..DAY_MS => format!("{}h", elapsed / HOUR_MS),
        DAY_MS..WEEK_MS => format!("{}d", elapsed / DAY_MS),
        _ => format!("{}w", elapsed / WEEK_MS),
    })
}

/// Sentence-form elapsed age (`just now`, `2m ago`, `3h ago`).
#[must_use]
pub fn relative_ago(at_ms: i64, now_ms: i64) -> String {
    match relative_age(at_ms, now_ms).as_deref() {
        None | Some("now") => "just now".to_owned(),
        Some(age) => format!("{age} ago"),
    }
}

/// Upper bound of the "tomorrow" window for [`remaining_span`].
const TWO_DAYS_MS: i64 = 2 * DAY_MS;

/// Compact time left until `until_ms` (`45m`, `2h`, `3d`), or `None` when it
/// lands tomorrow (between one and two days out).
#[must_use]
pub fn remaining_span(until_ms: i64, now_ms: i64) -> Option<String> {
    let remaining = until_ms.saturating_sub(now_ms).max(0);
    match remaining {
        0..HOUR_MS => Some(format!("{}m", (remaining / MINUTE_MS).max(1))),
        HOUR_MS..DAY_MS => Some(format!("{}h", (remaining + HOUR_MS / 2) / HOUR_MS)),
        DAY_MS..TWO_DAYS_MS => None,
        _ => Some(format!("{}d", (remaining + DAY_MS / 2) / DAY_MS)),
    }
}
