//! Pure unified triage sidebar state types, snooze presets, and optimistic
//! lifecycle transitions.

use std::collections::HashSet;

use viz_client::protocol::{
    Attention, Lifecycle, SettledBy, Shelf, Standing, ThreadId, ThreadStatus, ThreadSummary,
    TriageAction,
};

use super::time::{DAY_MS, HOUR_MS};

/// Shelf key for the collapsible Snoozed section.
pub const SHELF_SNOOZED: &str = "snoozed";
/// Shelf key for the bottom-anchored Settled drawer.
pub const SHELF_SETTLED: &str = "settled";
/// Number of settled threads revealed per page in the Settled drawer.
pub const SETTLED_PAGE_SIZE: usize = 15;

/// Active project filter restricting visible triage shelves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProjectFilter {
    /// Show threads from every project and projectless threads.
    #[default]
    All,
    /// Show only threads belonging to this project path.
    Project(String),
    /// Show only projectless (scratch) threads.
    NoProject,
}

impl ProjectFilter {
    /// Whether `project` passes this filter given `known_projects`.
    #[must_use]
    pub fn accepts(&self, project: Option<&str>, known_projects: &HashSet<&str>) -> bool {
        let resolved = project.filter(|path| known_projects.contains(path));
        match self {
            Self::All => true,
            Self::Project(path) => resolved == Some(path.as_str()),
            Self::NoProject => resolved.is_none(),
        }
    }
}

/// Submenu expanded inside a thread card's context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSubmenu {
    /// Snooze duration presets (`In 1 hour`, `In 3 hours`, etc.).
    Snooze,
    /// Auto-settle override (`Default` vs `Never auto-settle`).
    AutoSettle,
    /// Reassign project submenu.
    MoveToProject,
    /// Copy thread ID / branch / worktree path submenu.
    Copy,
}

/// Active inline thread title editor state inside Row 2 of a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineRename {
    /// Thread being renamed.
    pub thread: ThreadId,
    /// Current draft title string.
    pub value: String,
}

/// Snooze duration preset offered in the hover popover and context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnoozePreset {
    /// Wake 1 hour from now.
    OneHour,
    /// Wake 3 hours from now.
    ThreeHours,
    /// Wake tomorrow at 09:00 UTC.
    TomorrowMorning,
    /// Wake next Monday at 09:00 UTC.
    NextMonday,
}

impl SnoozePreset {
    /// All presets in menu display order.
    pub const ALL: [Self; 4] = [
        Self::OneHour,
        Self::ThreeHours,
        Self::TomorrowMorning,
        Self::NextMonday,
    ];

    /// Display label in menus and popovers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OneHour => "In 1 hour",
            Self::ThreeHours => "In 3 hours",
            Self::TomorrowMorning => "Tomorrow 9:00 AM",
            Self::NextMonday => "Next Monday",
        }
    }

    /// Resolves the wake timestamp in Unix milliseconds from `now_ms`, using
    /// the user's local timezone for calendar-aligned presets.
    #[must_use]
    pub fn until_ms(self, now_ms: i64) -> i64 {
        let now = now_ms.max(0);
        match self {
            Self::OneHour => now.saturating_add(HOUR_MS),
            Self::ThreeHours => now.saturating_add(3 * HOUR_MS),
            Self::TomorrowMorning => local_morning_ms(now, |zoned| zoned.date().tomorrow().ok())
                .unwrap_or_else(|| (now.div_euclid(DAY_MS) + 1) * DAY_MS + 9 * HOUR_MS),
            Self::NextMonday => local_morning_ms(now, |zoned| {
                let days_ahead = 7 - i64::from(zoned.weekday().to_monday_zero_offset());
                zoned
                    .date()
                    .checked_add(jiff::ToSpan::days(days_ahead))
                    .ok()
            })
            .unwrap_or_else(|| {
                let day = now.div_euclid(DAY_MS);
                let weekday = (day + 3).rem_euclid(7);
                let ahead = 7 - weekday;
                (day + ahead) * DAY_MS + 9 * HOUR_MS
            }),
        }
    }
}

fn local_morning_ms(
    now_ms: i64,
    target_date: impl FnOnce(&jiff::ZonedDateTime) -> Option<jiff::civil::Date>,
) -> Option<i64> {
    let tz = jiff::tz::TimeZone::system();
    let zoned = jiff::Timestamp::from_millisecond(now_ms)
        .ok()?
        .to_zoned_datetime(tz.clone());
    let date = target_date(&zoned)?;
    let morning = date.at(9, 0, 0, 0).to_zoned_datetime(tz).ok()?;
    Some(morning.timestamp().as_millisecond())
}

/// Undo payload attached to a 5-second triage undo toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoTriage {
    /// Thread whose lifecycle can be restored.
    pub thread: ThreadId,
    /// Lifecycle snapshot before the triage mutation.
    pub prior: Lifecycle,
}

/// Whether `thread` has a pending permission or question that blocks it.
#[must_use]
pub const fn awaits_answer(thread: &ThreadSummary) -> bool {
    matches!(
        thread.attention,
        Some(Attention::Approval | Attention::Question)
    )
}

/// Computes the shelf for `thread` at `now`.
///
/// A pending approval or question outranks a snooze: a snoozed thread that
/// asked for permission sat collapsed on the Snoozed shelf, blocked, until
/// the snooze ran out.
#[must_use]
pub const fn effective_shelf(thread: &ThreadSummary, now: i64) -> Shelf {
    if thread.lifecycle.archived {
        return Shelf::Archived;
    }
    if matches!(thread.lifecycle.standing, Standing::Settled { .. }) {
        return Shelf::Settled;
    }
    if awaits_answer(thread) {
        return Shelf::Working;
    }
    if let Some(until) = thread.lifecycle.snoozed_until
        && (now == 0 || until > now)
    {
        return Shelf::Snoozed;
    }
    let working = matches!(thread.status, ThreadStatus::Working) || thread.waiting_on > 0;
    if working {
        return Shelf::Working;
    }
    Shelf::Active
}

/// Recomputes `summary.shelf` and `summary.attention` after a lifecycle change.
pub const fn sync_summary_derived(summary: &mut ThreadSummary, now: i64) {
    summary.shelf = effective_shelf(summary, now);
    if !awaits_answer(summary) {
        summary.attention = if !summary.lifecycle.unread {
            None
        } else if matches!(summary.status, ThreadStatus::Failed) {
            Some(Attention::Failure)
        } else {
            Some(Attention::Unread)
        };
    }
}

/// Applies `action` optimistically to `summary` so shelves update immediately.
pub fn apply_optimistic_triage(summary: &mut ThreadSummary, action: &TriageAction, now: i64) {
    let lc = &mut summary.lifecycle;
    match action {
        TriageAction::Settle => {
            lc.standing = Standing::Settled {
                at: now,
                by: SettledBy::User,
            };
            lc.snoozed_until = None;
            lc.unread = false;
        }
        TriageAction::Reopen => {
            if matches!(lc.standing, Standing::Settled { .. }) {
                lc.standing = Standing::Kept;
            }
        }
        TriageAction::Snooze { until } => {
            if matches!(lc.standing, Standing::Settled { .. }) {
                lc.standing = Standing::Kept;
            }
            lc.snoozed_until = Some(*until);
        }
        TriageAction::Wake => {
            if lc.snoozed_until.is_some() {
                lc.snoozed_until = None;
                lc.standing = Standing::Kept;
            }
        }
        TriageAction::Archive => {
            lc.archived = true;
        }
        TriageAction::Unarchive => {
            if lc.archived && lc.standing == Standing::Open {
                lc.standing = Standing::Kept;
            }
            lc.archived = false;
        }
        TriageAction::MarkUnread => lc.unread = true,
        TriageAction::MarkRead => lc.unread = false,
        TriageAction::AutoSettle { mode } => lc.auto_settle = *mode,
        TriageAction::Restore { lifecycle } => *lc = lifecycle.clone(),
    }
    sync_summary_derived(summary, now);
}

/// Formats a compact wake time label (`in 45m`, `in 2h`, `Tomorrow`, `in 3d`)
/// for snoozed cards.
#[must_use]
pub fn format_wake_label(until_ms: i64, now_ms: i64) -> String {
    super::time::remaining_span(until_ms, now_ms)
        .map_or_else(|| "Tomorrow".to_owned(), |span| format!("in {span}"))
}
