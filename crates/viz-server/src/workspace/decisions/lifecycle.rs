//! Triage: which shelf a thread is on and what moves it there.

use std::cmp::Reverse;

use viz_protocol::{Attention, Lifecycle, RunStatus, Shelf, Standing, ThreadId, TriageAction};

/// What a thread is doing, as far as triage cares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    /// A run is queued or running.
    pub(crate) working: bool,
    /// The latest run, or preparing the harness, failed.
    pub(crate) failed: bool,
    /// The agent awaits an answer from the user.
    pub(crate) awaiting_question: bool,
    /// Delegated tasks still under way.
    pub(crate) waiting_on: u32,
    /// The latest input or turn end, in Unix milliseconds.
    pub(crate) updated_at: i64,
    /// The user's latest input.
    pub(crate) last_input_at: Option<i64>,
}

/// Why a thread cannot be triaged as asked.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Rejection {
    #[error("the thread is working; stop it first")]
    Working,
}

/// Apply an action by the user.
///
/// # Errors
/// See [`Rejection`].
pub(crate) fn triage(
    current: &Lifecycle,
    action: TriageAction,
    working: bool,
    now: i64,
) -> Result<Lifecycle, Rejection> {
    let mut next = current.clone();
    match action {
        TriageAction::Settle => {
            if working {
                return Err(Rejection::Working);
            }
            next.standing = Standing::Settled { at: now };
            next.unread = false;
        }
        TriageAction::Reopen => {
            next.standing = Standing::Open;
        }
        TriageAction::Archive => next.archived = true,
        TriageAction::Unarchive => next.archived = false,
        TriageAction::MarkUnread => next.unread = true,
        TriageAction::MarkRead => next.unread = false,
        TriageAction::Restore { lifecycle } => next = lifecycle,
    }
    Ok(next)
}

/// The user sent input.
#[must_use]
pub(crate) fn on_input(current: &Lifecycle) -> Lifecycle {
    Lifecycle {
        standing: Standing::Open,
        archived: false,
        ..current.clone()
    }
}

/// The agent started on something without the user.
#[must_use]
pub(crate) fn on_agent_activity(current: &Lifecycle) -> Lifecycle {
    Lifecycle {
        standing: Standing::Open,
        ..current.clone()
    }
}

/// The agent asked a question: the thread opens and is unread until someone
/// looks.
#[must_use]
pub(crate) fn on_request(current: &Lifecycle, watched: bool) -> Lifecycle {
    let mut next = on_agent_activity(current);
    next.unread |= !watched;
    next
}

/// A run ended.
#[must_use]
pub(crate) fn on_run_end(current: &Lifecycle, _status: RunStatus, watched: bool) -> Lifecycle {
    let mut next = current.clone();
    next.unread |= !watched;
    next
}

/// The shelf a thread is on.
#[must_use]
pub(crate) const fn shelf(lifecycle: &Lifecycle, activity: &Activity) -> Shelf {
    if lifecycle.archived {
        return Shelf::Archived;
    }
    if matches!(lifecycle.standing, Standing::Settled { .. }) {
        return Shelf::Settled;
    }
    if activity.awaiting_question || activity.working || activity.waiting_on > 0 {
        return Shelf::Working;
    }
    Shelf::Active
}

/// What a thread wants from the user, most pressing first.
#[must_use]
pub(crate) const fn attention(lifecycle: &Lifecycle, activity: &Activity) -> Option<Attention> {
    if activity.awaiting_question {
        return Some(Attention::Question);
    }
    if !lifecycle.unread {
        return None;
    }
    if activity.failed && !activity.working {
        Some(Attention::Failure)
    } else {
        Some(Attention::Unread)
    }
}

/// Sorts a thread list from top to bottom: by shelf, and within each by when
/// it settled or its most recent use.
#[must_use]
pub(crate) fn sort_key(
    shelf: Shelf,
    lifecycle: &Lifecycle,
    activity: &Activity,
    thread: ThreadId,
) -> impl Ord + use<> {
    let rank = match shelf {
        Shelf::Settled => match lifecycle.standing {
            Standing::Settled { at } => -at,
            Standing::Open => 0,
        },
        Shelf::Working | Shelf::Active | Shelf::Archived => -activity.updated_at,
    };
    (shelf, rank, Reverse(thread))
}
