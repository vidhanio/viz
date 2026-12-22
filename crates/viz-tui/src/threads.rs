//! Threads ordered for switching: what needs attention first, then recency.

use viz_app::{
    FleetState, ThreadKey,
    protocol::{ThreadStatus, ThreadSummary},
    short_thread_id,
};

use crate::dialog::Item;

/// Why a thread is listed where it is, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    NeedsYou,
    Running,
    Recent,
    Bots,
}

impl Section {
    const fn of(summary: &ThreadSummary) -> Self {
        match summary.status {
            ThreadStatus::WaitingQuestion | ThreadStatus::Error => Self::NeedsYou,
            ThreadStatus::Working | ThreadStatus::Steering => Self::Running,
            ThreadStatus::Idle if summary.bot.is_some() => Self::Bots,
            ThreadStatus::Idle if summary.unread => Self::NeedsYou,
            ThreadStatus::Idle => Self::Recent,
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs you",
            Self::Running => "Running",
            Self::Recent => "Recent",
            Self::Bots => "Bots",
        }
    }
}

/// Title of `summary`, or its short ID while it is still untitled.
#[must_use]
pub fn title(summary: &ThreadSummary) -> String {
    match summary.title.trim() {
        "" => short_thread_id(&summary.id),
        title => title.to_owned(),
    }
}

/// Last component of a repository or worktree path.
#[must_use]
pub fn basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

/// Every top-level, unarchived thread as switcher rows.
#[must_use]
pub fn items(fleet: &FleetState, active: Option<&ThreadKey>) -> Vec<Item<ThreadKey>> {
    let multi_env = fleet.envs().len() > 1;
    let mut threads: Vec<_> = fleet
        .envs()
        .iter()
        .flat_map(|env| {
            env.workspace
                .threads()
                .iter()
                .map(move |summary| (&env.id, summary))
        })
        .filter(|(_, summary)| !summary.archived && summary.parent.is_none())
        .map(|(env, summary)| (Section::of(summary), env, summary))
        .collect();
    threads.sort_by_key(|(section, _, summary)| (*section, std::cmp::Reverse(summary.updated_at)));
    threads
        .into_iter()
        .map(|(section, env, summary)| {
            let key = ThreadKey::new(env.clone(), summary.id.clone());
            let repo = basename(&summary.repo);
            let place = if multi_env {
                format!("{repo} @{env}")
            } else {
                repo.to_owned()
            };
            let current = active == Some(&key);
            Item::new(section.title(), title(summary), key)
                .hint(place)
                .current_if(current)
        })
        .collect()
}
