//! The wall clock as the server's timestamps measure it.

/// Milliseconds since the Unix epoch, or 0 when the clock is before it.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_millis()).ok())
        .unwrap_or_default()
}
