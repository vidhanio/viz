//! Schedule grace-window boundaries across DST transitions and irregular
//! cron periods.

use viz_server::test_util::ScheduleDue;

fn at(text: &str) -> jiff::Timestamp {
    text.parse().expect("valid RFC 3339 timestamp")
}

fn verdict(cron: &str, tz: Option<&str>, since: &str, now: &str) -> ScheduleDue {
    ScheduleDue::evaluate(cron, tz, at(since), at(now)).expect("valid schedule")
}

/// The Hermes grace window uses the period between the missed occurrence and
/// its next occurrence, which DST shifts around local transitions.
#[test]
fn hermes_grace_uses_the_dst_shifted_period() {
    let cron = "0 0 0,4,8,12,16,20 * * *";
    let tz = Some("America/Toronto");
    let since = "2026-03-06T00:00:00Z";

    // Spring forward on 2026-03-08: 00:00 EST (05:00Z) to 04:00 EDT (08:00Z)
    // is three hours, so the grace window is 90 minutes.
    assert_eq!(
        verdict(cron, tz, since, "2026-03-08T06:30:00Z"),
        ScheduleDue::Fire(at("2026-03-08T05:00:00Z"))
    );
    assert_eq!(
        verdict(cron, tz, since, "2026-03-08T06:30:01Z"),
        ScheduleDue::Stale
    );

    // The same age fires on a regular EST day, whose 4-hour period gives a
    // 2-hour grace window.
    assert_eq!(
        verdict(cron, tz, since, "2026-03-07T06:30:00Z"),
        ScheduleDue::Fire(at("2026-03-07T05:00:00Z"))
    );

    // Fall back on 2026-11-01: 00:00 EDT (04:00Z) to 04:00 EST (09:00Z) is
    // five hours, so half its period (2.5 hours) clamps to the 2-hour cap.
    let fall_since = "2026-10-31T00:00:00Z";
    assert_eq!(
        verdict(cron, tz, fall_since, "2026-11-01T06:00:00Z"),
        ScheduleDue::Fire(at("2026-11-01T04:00:00Z"))
    );
    assert_eq!(
        verdict(cron, tz, fall_since, "2026-11-01T06:00:01Z"),
        ScheduleDue::Stale
    );
}

/// Each occurrence's grace window comes from its own adjacent gap, not one
/// fixed period for the whole schedule.
#[test]
fn hermes_grace_uses_the_adjacent_period_for_irregular_crons() {
    let cron = "0 0 0,1,5 * * *";
    let tz = Some("UTC");
    let since = "2026-05-31T00:00:00Z";

    // 00:00 to 01:00 is one hour, so grace is 30 minutes.
    assert_eq!(
        verdict(cron, tz, since, "2026-06-01T00:30:00Z"),
        ScheduleDue::Fire(at("2026-06-01T00:00:00Z"))
    );
    assert_eq!(
        verdict(cron, tz, since, "2026-06-01T00:30:01Z"),
        ScheduleDue::Stale
    );

    // 01:00 to 05:00 is four hours, so grace is two hours.
    assert_eq!(
        verdict(cron, tz, since, "2026-06-01T03:00:00Z"),
        ScheduleDue::Fire(at("2026-06-01T01:00:00Z"))
    );
    assert_eq!(
        verdict(cron, tz, since, "2026-06-01T03:00:01Z"),
        ScheduleDue::Stale
    );

    // 05:00 to the next midnight is 19 hours, clamped to the 2-hour cap.
    assert_eq!(
        verdict(cron, tz, since, "2026-06-01T07:00:00Z"),
        ScheduleDue::Fire(at("2026-06-01T05:00:00Z"))
    );
    assert_eq!(
        verdict(cron, tz, since, "2026-06-01T07:00:01Z"),
        ScheduleDue::Stale
    );
}
