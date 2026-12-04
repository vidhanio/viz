//! Pure timeline formatting helpers.

use viz_client::protocol::UsageCost;

/// Formats elapsed or completed turn duration as `"5s"`, `"22m"`, or `"1m
/// 12s"`.
#[must_use]
pub fn format_turn_duration(ms: i64) -> String {
    viz_transcript::present::format_duration(ms)
}

/// Formats a Unix millisecond timestamp as `HH:MM` (UTC, deterministic).
#[must_use]
pub fn format_clock_hm(unix_ms: i64) -> Option<String> {
    if unix_ms <= 0 {
        return None;
    }
    let day_secs = (unix_ms / 1_000).rem_euclid(86_400);
    let hours = day_secs / 3_600;
    let mins = (day_secs % 3_600) / 60;
    Some(format!("{hours:02}:{mins:02}"))
}

/// Formats wire [`UsageCost`] cleanly (e.g. `"$0.04"`).
#[must_use]
pub fn format_cost(cost: &UsageCost) -> Option<String> {
    let amount = cost.amount.as_f64()?;
    if amount <= 0.0 {
        return None;
    }
    if cost.currency.eq_ignore_ascii_case("USD") {
        if amount < 0.01 {
            Some(format!("${amount:.4}"))
        } else {
            Some(format!("${amount:.2}"))
        }
    } else {
        Some(format!("{amount:.2} {}", cost.currency))
    }
}
